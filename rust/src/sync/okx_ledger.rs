//! OKX's ledger (PLAN-okx D10, A6) on the shared continuation kit. A Rust-only venue: OKX's v5 documentation is the
//! reference. From the walk's start (the watermark less 25 hours, or the whole history) to the moment the import began:
//! - deposits, then withdrawals: newest first, paged by `after` (rows older than a time). A page's oldest time is read
//!   again (`after` = that time + 1) and its rows deduped by id, so rows sharing a millisecond across a page edge are all
//!   read. A full page that brings no new id (more than a page in one millisecond) cannot be paged further: the source is
//!   marked incomplete (`Walk::failure`), the other sources are read, and the watermark stays.
//!   A deposit is booked at state 1 (credited) or 2 (successful), once per `depId`; a withdrawal at state 2 only, booked
//!   as what left the account: `amt` plus the fee OKX charges on top of it, the fee beside it (the tracker's withdrawal
//!   convention: `base_amount` is gross, a linked deposit makes the difference the transfer fee).
//!   A deposit carrying `xstockShareName`/`xstockShareAmount` (an xStock converted on arrival) is booked in that asset;
//!   one carrying either but not both readable is not booked and marks its source incomplete (the watermark waits), so a
//!   later readable answer is booked under its `dep:` id rather than skipped as a duplicate of a wrong row.
//! - then spot fills (`fills-history`, three months back from when they are read), newest first, paged by `billId`. A
//!   negative fee is the fee paid; a positive one is a maker rebate, booked as other income of its own. A nonzero fee
//!   with no `feeCcy` is not booked and marks the source incomplete (the watermark waits for a readable answer).
//! - every page must answer a `data` array: a missing or null one fails the run (the watermark stays).
//!
//! Ids are namespaced per account: `fill:{billId}`, `rebate:{billId}`, `dep:{depId}`, `wd:{wdId}` (never `tradeId`, which
//! is per instrument). A fill names its order as the adapter stores it ("{instId}-{ordId}", `raw.order_id`), so
//! `ledger::bot_order` links it. Each page asks from the reach as it stands then; once the fills are read, what was
//! read is recorded as covered and any time from the walk's start (or its first page's reach) to the last page's reach
//! that no read covered is a trade history gap (`pending_transfers::Watch::fills_read`), shown with the sync's result. OKX's throttle (50011) is asked again up to
//! `RETRIES` times, `wait` apart.
use super::activities::{Entry, Raw, BUY, DEPOSIT, OTHER_INCOME, SELL, WITHDRAWAL};
use super::binance_ledger::{amount, entry, objects, page_of, v2_time_at_ms, Fail};
use super::continuation;
use super::ledger::Outcome;
use super::wire::Node;
use super::{capture_bound_version, load_key_of, phase, Failure, SyncError};
use crate::crypto::Credentials;
use crate::engine::Clock;
use crate::jobs::Db;
use crate::v2::BigDec;
use crate::venue::http::Transport;
use crate::venue::okx::{api_error, OkxVenue, OKX};
use chrono::{DateTime, Duration, Months, Utc};
use serde_json::{json, Value};

pub const DEPOSITS_PATH: &str = "/api/v5/asset/deposit-history";
pub const WITHDRAWALS_PATH: &str = "/api/v5/asset/withdrawal-history";
pub const FILLS_PATH: &str = "/api/v5/trade/fills-history";
pub const PAGE: usize = 100;
pub const RETRIES: usize = 5;
pub const WAIT: std::time::Duration = std::time::Duration::from_secs(2);
const THROTTLE: &str = "OKX API error 50011";
const MAX_PAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_PAGE_NODES: usize = 400_000;
const DEPOSITS: &str = "deposits";
const WITHDRAWALS: &str = "withdrawals";
const FILLS: &str = "fills";
const DONE: &str = "done";

/// The oldest fill `fills-history` serves when asked at `now`: three months, five minutes inside them.
pub fn reach(now: DateTime<Utc>) -> DateTime<Utc> {
    now.checked_sub_months(Months::new(3)).unwrap_or(now) + Duration::minutes(5)
}

fn field(raw: &Raw, key: &str) -> String {
    match &raw.value[key] { Value::String(s) => s.trim().to_string(), Value::Number(n) => n.to_string(), _ => String::new() }
}
fn id(raw: &Raw, key: &str, what: &str) -> Result<String, Fail> {
    Some(field(raw, key)).filter(|s| !s.is_empty()).ok_or_else(|| (format!("unreadable OKX {what} {key}"), true))
}
fn time(raw: &Raw, key: &str, what: &str) -> Result<DateTime<Utc>, Fail> {
    let ms = field(raw, key);
    ms.parse::<i64>().ok().filter(|ms| *ms > 0).and_then(v2_time_at_ms).ok_or_else(|| (format!("unreadable OKX {what} {key}"), true))
}
/// A number OKX may send as "" (none).
fn optional(raw: &Raw, key: &str, what: &str) -> Result<BigDec, Fail> {
    if field(raw, key).is_empty() { return Ok(BigDec::zero()); }
    amount(raw, key, what)
}

/// A fill's entries; `Ok(Err(why))` when it cannot be booked as OKX answered it (a fee with no currency).
fn fill(raw: &Raw) -> Result<Result<Vec<Entry>, String>, Fail> {
    let inst = id(raw, "instId", "fill")?;
    let (base, listed_quote) = inst.split_once('-').ok_or_else(|| ("unreadable OKX fill instId".to_string(), true))?;
    let quote = Some(field(raw, "tradeQuoteCcy")).filter(|q| !q.is_empty()).unwrap_or_else(|| listed_quote.to_string());
    let bill = id(raw, "billId", "fill")?;
    let at = if field(raw, "fillTime").is_empty() { time(raw, "ts", "fill")? } else { time(raw, "fillTime", "fill")? };
    let kind = match field(raw, "side").as_str() { "buy" => BUY, "sell" => SELL, _ => return Err(("unreadable OKX fill side".into(), true)) };
    let size = amount(raw, "fillSz", "fill")?;
    let price = amount(raw, "fillPx", "fill")?;
    let mut raw = raw.clone();
    let order = field(&raw, "ordId");
    if !order.is_empty() { raw.set("order_id", json!(format!("{inst}-{order}"))); }
    let mut e = entry(kind, base, size.clone(), &raw, at);
    e.quote_currency = Some(quote.into());
    e.quote_amount = Some(&size * &price);
    e.tx_id = Some(format!("fill:{bill}"));
    let fee = optional(&raw, "fee", "fill")?;
    let fee_currency = field(&raw, "feeCcy");
    if !fee.is_zero() && fee_currency.is_empty() { return Ok(Err(format!("OKX fill {bill}: its fee names no currency; it is booked once OKX reports one"))); }
    if fee < BigDec::zero() {
        e.fee_currency = Some(fee_currency.as_str().into());
        e.fee_amount = Some(&BigDec::zero() - &fee);
    }
    let mut out = vec![e];
    // A maker rebate is income in its currency, never a negative fee.
    if fee.is_positive() {
        let mut rebate = entry(OTHER_INCOME, &fee_currency, fee, &raw, at);
        rebate.tx_id = Some(format!("rebate:{bill}"));
        out.push(rebate);
    }
    Ok(Ok(out))
}

/// A deposit OKX converted on arrival: None when it names no conversion, an error when it names one unreadably.
fn converted(raw: &Raw) -> Option<Result<(String, BigDec), ()>> {
    let (name, shares) = (field(raw, "xstockShareName"), field(raw, "xstockShareAmount"));
    if name.is_empty() && shares.is_empty() { return None; }
    Some(if name.is_empty() || shares.is_empty() { Err(()) } else { amount(raw, "xstockShareAmount", "deposit").map(|a| (name, a)).map_err(|_| ()) })
}

/// A deposit at state 1 or 2, a withdrawal at state 2; any other state books nothing.
fn transfer(raw: &Raw, deposit: bool) -> Result<Option<Entry>, Fail> {
    let state = field(raw, "state");
    if !(if deposit { state == "1" || state == "2" } else { state == "2" }) { return Ok(None); }
    let what = if deposit { "deposit" } else { "withdrawal" };
    let ccy = id(raw, "ccy", what)?;
    let at = time(raw, "ts", what)?;
    let amt = amount(raw, "amt", what)?;
    if deposit {
        // A deposit OKX converted on arrival (AAPLx credited as xAAPL) is booked in what was credited.
        let (ccy, amt) = match converted(raw) { None => (ccy, amt), Some(Ok(shares)) => shares, Some(Err(())) => return Ok(None) };
        let mut e = entry(DEPOSIT, &ccy, amt, raw, at);
        e.tx_id = Some(format!("dep:{}", id(raw, "depId", what)?));
        return Ok(Some(e));
    }
    let fee = optional(raw, "fee", what)?;
    let fee_currency = Some(field(raw, "feeCcy")).filter(|c| !c.is_empty()).unwrap_or_else(|| ccy.clone());
    // `amt` excludes the fee, which OKX takes on top: what left the account is their sum when the fee is in the coin.
    let gross = if fee_currency == ccy { &amt + &fee } else { amt };
    let mut e = entry(WITHDRAWAL, &ccy, gross, raw, at);
    e.fee_currency = Some(fee_currency.as_str().into());
    e.fee_amount = Some(fee);
    e.tx_id = Some(format!("wd:{}", id(raw, "wdId", what)?));
    Ok(Some(e))
}

struct Walk<'a, T: Transport> {
    transfers: super::pending_transfers::Watch,
    venue: &'a OkxVenue<T>,
    clock: &'a dyn Clock,
    wait: std::time::Duration,
    start: Option<i64>,
    end: i64,
    source: &'static str,
    /// Deposits and withdrawals: the next `after` (a time in ms); fills: the next `after` (a billId).
    after: Option<String>,
    /// The ids already read at the time `after` re-reads.
    seen: Vec<String>,
    /// Fills: the reach the first page asked from, and the one the last page asked from.
    first: Option<i64>,
    floor: Option<i64>,
    failure: Option<String>,
}

impl<'a, T: Transport> Walk<'a, T> {
    fn new(venue: &'a OkxVenue<T>, clock: &'a dyn Clock, wait: std::time::Duration, begin: continuation::Begin<'_>) -> Self {
        let mut walk = Self { transfers: begin.transfers, venue, clock, wait, start: begin.start.map(|s| s.timestamp_millis()), end: begin.end.timestamp_millis(),
                              source: DEPOSITS, after: None, seen: vec![], first: None, floor: None, failure: None };
        if let Some(c) = begin.cursor {
            walk.source = [DEPOSITS, WITHDRAWALS, FILLS, DONE].into_iter().find(|s| c["source"] == *s).unwrap_or(DEPOSITS);
            walk.after = c["after"].as_str().map(str::to_string);
            walk.seen = c["seen"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect();
            walk.failure = c["failure"].as_str().map(str::to_string);
            walk.first = c["first"].as_i64();
            walk.floor = c["floor"].as_i64();
        }
        walk
    }

    fn next_source(&mut self) {
        self.source = match self.source { DEPOSITS => WITHDRAWALS, WITHDRAWALS => FILLS, _ => DONE };
        self.after = None;
        self.seen.clear();
    }

    /// One signed GET's rows; the throttle asked again.
    async fn read(&self, path: &str, query: Vec<(&'static str, String)>) -> Result<Vec<Raw>, Fail> {
        let mut tries = 0;
        loop {
            let throttled = match self.venue.read_text(path, query.clone(), MAX_PAGE_BYTES).await {
                Err(text) if text.starts_with(THROTTLE) => text,
                Err(text) => return Err((text, false)),
                Ok(text) => {
                    let body = Raw::from_node(&page_of(&text, "OKX ledger", MAX_PAGE_NODES)?).map_err(|e| (e, true))?;
                    let code = field(&body, "code");
                    if code == "0" {
                        // Every page answers an array: anything else is no proof the history ends here.
                        return match body.member("data") {
                            Some(node @ Node::Array(_)) => objects(node, "OKX ledger row"),
                            _ => Err((format!("OKX ledger read failed: {path} answered no data array"), false)),
                        };
                    }
                    let text = api_error(&body.value);
                    if code != "50011" { return Err((text, false)); }
                    text
                }
            };
            if tries == RETRIES { return Err((throttled, false)); }
            tries += 1;
            if !self.wait.is_zero() { tokio::time::sleep(self.wait).await; }
        }
    }

    async fn transfers(&mut self) -> Result<Vec<Entry>, Fail> {
        let deposit = self.source == DEPOSITS;
        let (path, key) = if deposit { (DEPOSITS_PATH, "depId") } else { (WITHDRAWALS_PATH, "wdId") };
        let after = self.after.clone().unwrap_or_else(|| self.end.to_string());
        let boundary = after.parse::<i64>().unwrap_or(self.end) - 1;
        let rows = self.read(path, vec![("after", after), ("limit", PAGE.to_string())]).await?;
        let (mut entries, mut fresh, mut oldest) = (vec![], 0, None::<i64>);
        let mut stamped = vec![];
        for raw in &rows {
            let id = id(raw, key, self.source)?;
            let ts = time(raw, "ts", self.source)?.timestamp_millis();
            oldest = Some(oldest.map_or(ts, |o| o.min(ts)));
            stamped.push((id.clone(), ts));
            if self.seen.contains(&id) { continue; }
            fresh += 1;
            self.transfers.observe(self.source, &raw.value)?;
            if deposit && ["1", "2"].contains(&field(raw, "state").as_str()) && matches!(converted(raw), Some(Err(()))) {
                self.failure.get_or_insert(format!("OKX deposit {id}: its converted asset is unreadable; it is booked once OKX reports both"));
            }
            entries.extend(transfer(raw, deposit)?);
        }
        let Some(oldest) = oldest.filter(|o| rows.len() >= PAGE && self.start.is_none_or(|s| *o >= s)) else {
            self.next_source();
            return Ok(entries);
        };
        if fresh == 0 {
            // More than a page in one millisecond: `after` cannot page past it. What was read is kept; the watermark waits.
            let at = DateTime::from_timestamp_millis(oldest).map(super::sql_time).unwrap_or_default();
            self.failure.get_or_insert(format!("OKX {} history: more than {PAGE} rows at {at}; the older ones were not read", self.source));
            self.next_source();
            return Ok(entries);
        }
        if oldest != boundary { self.seen.clear(); }
        self.seen.extend(stamped.into_iter().filter(|(_, ts)| *ts == oldest).map(|(id, _)| id));
        self.after = Some((oldest + 1).to_string());
        Ok(entries)
    }

    async fn fills(&mut self) -> Result<Vec<Entry>, Fail> {
        // Taken when the fills are read: fills-history serves three months back from the moment it is asked.
        let reach = reach(self.clock.now()).timestamp_millis();
        let begin = self.start.map_or(reach, |s| s.max(reach));
        self.first.get_or_insert(begin);
        self.floor = Some(begin);
        if begin >= self.end { self.fills_done(); return Ok(vec![]); }
        let mut query = vec![("instType", "SPOT".to_string()), ("begin", begin.to_string()), ("end", self.end.to_string()), ("limit", PAGE.to_string())];
        query.extend(self.after.clone().map(|a| ("after", a)));
        let rows = self.read(FILLS_PATH, query).await?;
        let mut entries = vec![];
        for raw in &rows {
            match fill(raw)? {
                Ok(e) => entries.extend(e),
                Err(why) => { self.failure.get_or_insert(why); }
            }
        }
        match rows.last() {
            Some(last) if rows.len() >= PAGE => {
                let bill = id(last, "billId", "fill")?;
                // Newest first by billId: every fill from this page's last one to the end is read, whatever the reach does next.
                let at = if field(last, "fillTime").is_empty() { time(last, "ts", "fill")? } else { time(last, "fillTime", "fill")? };
                self.transfers.covered(FILLS, at.timestamp_millis(), self.end);
                if self.after.as_deref() == Some(bill.as_str()) { return Err((format!("OKX fills paging stuck at billId {bill}"), false)); }
                self.after = Some(bill);
            }
            _ => self.fills_done(),
        }
        Ok(entries)
    }

    /// [last page's reach, end] is read whole (newest first, each page from a reach no later than the last's). What lies
    /// before it from the walk's start, or from the first page's reach on a first import, and no read covers, is a gap.
    fn fills_done(&mut self) {
        if let (Some(first), Some(floor)) = (self.first, self.floor) {
            self.transfers.fills_read(self.start, first, floor, self.end);
        }
        self.next_source();
    }
}

impl<T: Transport> continuation::Walk for Walk<'_, T> {
    fn done(&self) -> bool { self.source == DONE }
    fn cursor(&self) -> Value { json!({ "source": self.source, "after": self.after, "seen": self.seen, "first": self.first, "floor": self.floor, "failure": self.failure }) }
    /// A fill is at most two rows (its rebate).
    fn page_rows(&self) -> usize { 2 * PAGE }
    fn request_reserve(&self) -> std::time::Duration {
        crate::venue::http::TOTAL_TIMEOUT * (1 + RETRIES as u32) + self.wait * RETRIES as u32
    }
    fn failure(&self) -> Option<String> { self.failure.clone() }
    async fn step(&mut self) -> Result<Vec<Entry>, Fail> {
        match self.source {
            DEPOSITS | WITHDRAWALS => self.transfers().await,
            FILLS => self.fills().await,
            _ => Ok(vec![]),
        }
    }
}

pub async fn sync<T: Transport>(db: &Db, transport: T, key_id: i64, credentials: &Credentials, clock: &dyn Clock) -> Result<Result<Outcome, Failure>, SyncError> {
    let stopwatch = continuation::Wall::start();
    let run = continuation::Run { deadline: super::jobs::LEDGER_DEADLINE, chain_runs: continuation::CHAIN_RUNS, stopwatch: &stopwatch };
    sync_within(db, transport, key_id, credentials, clock, &run, WAIT).await
}

/// `sync` within `run`; `wait` between a throttled request and its next try (tests pass zero).
pub async fn sync_within<T: Transport>(db: &Db, transport: T, key_id: i64, credentials: &Credentials, clock: &dyn Clock, run: &continuation::Run<'_>,
                                       wait: std::time::Duration) -> Result<Result<Outcome, Failure>, SyncError> {
    let version = capture_bound_version(db, key_id, credentials).await?;
    let captured = version.clone();
    let (key, produced) = phase(db, move |c| Ok((load_key_of(c, key_id, &[OKX])?, super::cache::ledger_produced_by(c, key_id, &captured)?))).await?;
    let watermark = if produced { key.last_synced_at } else { None };
    let venue = OkxVenue::new(transport, crate::venue::okx::base(credentials.okx_region));
    continuation::sync(db, &version, key, watermark, Duration::hours(25), credentials, clock.now(), run, |begin| Walk::new(&venue, clock, wait, begin)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(v: Value) -> Raw { Raw::from_value(v) }

    #[test]
    fn a_rebate_is_income_and_a_charged_fee_is_its_absolute_value() {
        let row = |fee: &str| raw(json!({"instId":"BTC-USDT","side":"sell","fillSz":"0.5","fillPx":"100","fee":fee,"feeCcy":"USDT","ordId":"77","billId":"9","fillTime":"1700000000000","tradeQuoteCcy":"USDC"}));
        let charged = fill(&row("-0.05")).unwrap().unwrap();
        assert_eq!(charged.len(), 1);
        assert_eq!((charged[0].fee_amount.as_ref().unwrap().to_s_f(), charged[0].quote_currency.as_deref()), ("0.05".into(), Some("USDC")));
        assert_eq!(charged[0].quote_amount.as_ref().unwrap().to_s_f(), "50.0");
        assert_eq!(charged[0].raw.value["order_id"], "BTC-USDT-77");
        let rebated = fill(&row("0.02")).unwrap().unwrap();
        assert_eq!(rebated[0].fee_amount, None, "a rebate is no negative fee");
        let mut nameless = row("0.02");
        nameless.set("feeCcy", json!(""));
        assert!(fill(&nameless).unwrap().is_err(), "a rebate in no currency is not booked");
        let mut free = row("0");
        free.set("feeCcy", json!(""));
        assert_eq!(fill(&free).unwrap().unwrap().len(), 1, "a zero fee needs no currency");
        assert_eq!((rebated[1].entry_type, rebated[1].tx_id.as_deref(), rebated[1].base_amount.to_s_f()), (OTHER_INCOME, Some("rebate:9"), "0.02".into()));
    }

    #[test]
    fn a_withdrawal_books_what_left_the_account() {
        let w = |state: &str, fee_ccy: &str| raw(json!({"wdId":"5","ccy":"BTC","amt":"1","fee":"0.0005","feeCcy":fee_ccy,"state":state,"ts":"1700000000000"}));
        let e = transfer(&w("2", "BTC"), false).unwrap().unwrap();
        assert_eq!((e.base_amount.to_s_f(), e.fee_amount.unwrap().to_s_f(), e.tx_id.as_deref()), ("1.0005".into(), "0.0005".into(), Some("wd:5")));
        assert_eq!(transfer(&w("2", "OKB"), false).unwrap().unwrap().base_amount.to_s_f(), "1.0", "a fee in another coin is not in the amount");
        let x = raw(json!({"depId":"8","ccy":"AAPLX","amt":"10","state":"2","ts":"1700000000000","xstockShareName":"xAAPL","xstockShareAmount":"10.0266"}));
        let d = transfer(&x, true).unwrap().unwrap();
        assert_eq!((d.base_currency.as_deref(), d.base_amount.to_s_f()), (Some("xAAPL"), "10.0266".into()), "booked as credited");
        for state in ["-1", "-2", "0", "1"] { assert!(transfer(&w(state, "BTC"), false).unwrap().is_none(), "{state}"); }
    }
}
