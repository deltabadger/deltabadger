//! OKX v5 spot trading (PLAN-okx): prices, balances, placement, polls, cancel and recovery by client order id. A Rust-only
//! venue: 2.x never traded OKX, so OKX's v5 documentation is the reference (https://www.okx.com/docs-v5/en/).
//!
//! Signing (`sign::OKX`): OK-ACCESS-SIGN = base64(HMAC-SHA256(secret, ISO timestamp + METHOD + path + `?query` | JSON body)),
//! the passphrase sent as it is; public reads go unsigned. The transport (`http::ReqwestTransport::okx`) signs at send time
//! over exactly the bytes it sends, and gives an order `expTime` (its request's `not_after`), after which OKX drops it.
//!
//! Every answer is `{code, msg, data}` with `code` "0" on success; an order write's own result is its data row's
//! `sCode`/`sMsg`. Orders are spot `tdMode: cash` (accounts in Spot or Futures mode, which the key check requires). A market
//! order names its unit (`tgtCcy`) and is never shrunk to the balance (`banAmend`). The stored id is "<instId>-<ordId>".
//!
//! Placement is definitive only for a documented pre-trade refusal of this very order (its row echoes our `clOrdId`); anything
//! else that may have reached OKX keeps the intent. A lookup can only FIND an order (`absence_provable` false): OKX answers the
//! latest order of a reused client id, and nothing in its answers proves an order was never accepted.
use super::binance::Pairs;
use super::http::{self, HttpRequest, Transport};
use super::{NewOrder, OrderKind, OrderState, OrderStatus, PriceSide, VenueError};
use crate::engine::candles::{self, Candle, Timeframe};
use crate::engine::model::Ticker;
use crate::engine::venue_rules::{VenueRules, OKX as RULES};
use crate::v2::BigDec;
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};

/// OKX's global REST host (the recommended one since 2026-05; www.okx.com still answers). Keys of OKX's EEA (my.okx.com) and
/// US/AU (app.okx.com) entities answer 50101 or 50119 here.
pub const URL: &str = "https://openapi.okx.com";
/// OKX's EEA host (PLAN-okx-eea D1): keys made on my.okx.com authenticate only here. Same v5 API.
pub const EEA_URL: &str = "https://eea.okx.com";
pub const OKX: &str = "Exchanges::Okx";

/// Where an OKX key authenticated (PLAN-okx-eea): the global host, or the EEA one (a row in `okx_eea_keys`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OkxRegion { #[default] Global, Eea }
impl OkxRegion {
    /// The log label of the host.
    pub fn label(self) -> &'static str { match self { Self::Global => "global", Self::Eea => "eea" } }
}
/// The private host of a key of `region`.
pub fn base(region: OkxRegion) -> &'static str { match region { OkxRegion::Global => URL, OkxRegion::Eea => EEA_URL } }
/// The stored region of key `id` of exchanges.type `exchange_type`. Only an OKX key reads `okx_eea_keys`: every other key is
/// Global without touching it (an unmigrated 2.x or parity database has no such table). A read error is an error.
pub fn stored_region(c: &rusqlite::Connection, id: i64, exchange_type: Option<&str>) -> rusqlite::Result<OkxRegion> {
    if exchange_type != Some(OKX) { return Ok(OkxRegion::Global); }
    let eea: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM okx_eea_keys WHERE api_key_id = ?1)", [id], |r| r.get(0))?;
    Ok(if eea { OkxRegion::Eea } else { OkxRegion::Global })
}
/// `stored_region` of key `id`, its exchange read first.
pub fn key_region(c: &rusqlite::Connection, id: i64) -> rusqlite::Result<OkxRegion> {
    use rusqlite::OptionalExtension;
    let ty: Option<String> = c.query_row("SELECT e.type FROM api_keys k JOIN exchanges e ON e.id = k.exchange_id WHERE k.id = ?1", [id], |r| r.get(0)).optional()?;
    stored_region(c, id, ty.as_deref())
}
/// Records where OKX key `id` authenticated. A no-op for any other venue's key.
pub fn set_key_region(c: &rusqlite::Connection, id: i64, region: OkxRegion) -> rusqlite::Result<()> {
    use rusqlite::OptionalExtension;
    let ty: Option<String> = c.query_row("SELECT e.type FROM api_keys k JOIN exchanges e ON e.id = k.exchange_id WHERE k.id = ?1", [id], |r| r.get(0)).optional()?;
    if ty.as_deref() != Some(OKX) { return Ok(()); }
    match region {
        OkxRegion::Eea => c.execute("INSERT OR IGNORE INTO okx_eea_keys (api_key_id) VALUES (?1)", [id])?,
        OkxRegion::Global => c.execute("DELETE FROM okx_eea_keys WHERE api_key_id = ?1", [id])?,
    };
    Ok(())
}
pub const UNREADABLE: &str = "OKX: unreadable response";
pub const TICKER_PATH: &str = "/api/v5/market/ticker";
pub const TICKERS_PATH: &str = "/api/v5/market/tickers";
pub const CANDLES: &str = "/api/v5/market/history-candles";
pub const INSTRUMENTS_PATH: &str = "/api/v5/public/instruments";
pub const BALANCE_PATH: &str = "/api/v5/account/balance";
pub const FUNDING_BALANCE_PATH: &str = "/api/v5/asset/balances";
/// The funding account's bills, newest first: every transfer between the accounts is one.
pub const FUNDING_BILLS_PATH: &str = "/api/v5/asset/bills";
pub const CONFIG_PATH: &str = "/api/v5/account/config";
pub const ORDER_PATH: &str = "/api/v5/trade/order";
pub const CANCEL_PATH: &str = "/api/v5/trade/cancel-order";
/// The whole market's tickers in one body: its read stops at this many bytes, never a price from a cut body.
pub const TICKERS_LIMIT: usize = 4 * 1024 * 1024;
/// history-candles' largest page.
pub const CANDLE_PAGE: usize = 300;
/// "Order does not exist" and "Instrument ID does not exist" (a delisted pair): a lookup that finds nothing.
pub const NOT_FOUND: [&str; 2] = ["51603", "51001"];
/// The spot pre-trade refusals (OKX's error-code reference): the order was refused before it could trade, so it is not open.
/// 50036/50037 are `expTime` passed: OKX dropped the request unprocessed. 50033: the key or account may not trade this
/// instrument (a key whose Crypto list leaves it out).
pub const REFUSALS: [&str; 42] = ["51000", "51001", "51008", "51020", "51021", "51022", "51024", "51116", "51120", "51121", "51127", "51131",
    "51137", "51138", "51150", "51155", "51006", "51005", "51201", "51202", "51203", "51185", "51010", "50014", "50052", "50100", "50101",
    "50105", "50110", "50111", "50113", "50114", "50119", "50120", "50121", "50123", "50102", "50112", "50036", "50037", "50103", "50033"];
/// A cancel OKX has already finished or is finishing (51400 cancel failed: filled or cancelled; 51410 already cancelling or
/// settling; 51503 / 51603 the order is over or gone): the order is read for its final state.
const CANCEL_DONE: [&str; 4] = ["51400", "51410", "51503", "51603"];
pub const NO_ORDER_ID: &str = "OKX answered the order with no order id";
pub const NOT_OURS: &str = "OKX answered the order with another order's result";

pub(crate) fn unreadable() -> VenueError { VenueError::Ambiguous(UNREADABLE.into()) }
fn required(v: &Value) -> Result<BigDec, VenueError> { super::json::required(v, unreadable) }
/// OKX sends every number as a string; an empty one ("" avgPx before a fill) is none.
fn optional(v: &Value) -> Result<Option<BigDec>, VenueError> {
    match v { Value::Null => Ok(None), Value::String(s) if s.is_empty() => Ok(None), _ => required(v).map(Some) }
}
fn text(v: &Value) -> String { match v { Value::String(s) => s.clone(), Value::Null => String::new(), other => other.to_string() } }

/// The top-level code and message of an envelope.
fn top(body: &Value) -> (String, String) { (text(&body["code"]), text(&body["msg"])) }
/// The one error every OKX failure is named by: the data row's sCode/sMsg when it carries a non-zero one, else the top
/// code/msg: "OKX API error <code>: <msg>". VenueRules match on "OKX API error <code>:".
pub fn api_error(body: &Value) -> String {
    let row = body["data"].as_array().and_then(|rows| rows.first());
    let (code, msg) = match row.map(|r| (text(&r["sCode"]), text(&r["sMsg"]))) {
        Some((code, msg)) if !code.is_empty() && code != "0" => (code, msg),
        _ => top(body),
    };
    if code.is_empty() { return "OKX API error".into(); }
    format!("OKX API error {code}: {msg}")
}
/// The code `api_error` names.
fn error_code(body: &Value) -> String {
    let row = body["data"].as_array().and_then(|rows| rows.first());
    match row.map(|r| text(&r["sCode"])) { Some(code) if !code.is_empty() && code != "0" => code, _ => top(body).0 }
}

/// "BTC-USDT-123" → ("BTC-USDT", "123"): the id is after the last dash (instIds are BASE-QUOTE, ordIds digits).
pub fn split_order_id(order_id: &str) -> Option<(&str, &str)> {
    order_id.rsplit_once('-').filter(|(inst, id)| !inst.is_empty() && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
}

/// OKX's `clOrdId`: 1–32 letters and digits. The intent's UUID in its 32-hex form (`client_order_id_32`).
pub fn client_order_id(id: &str) -> Result<String, VenueError> {
    let id = super::client_order_id_32(id, "OKX")?;
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(VenueError::Rejected(vec!["OKX: a client order id must be 1-32 letters and digits; not sent".into()]));
    }
    Ok(id)
}

/// One order as GET /api/v5/trade/order reports it. `accFillSz` is the base filled and `avgPx` its average price ("" until a
/// fill), so the quote filled is their product; `sz` is in `tgtCcy` on a market order (quote by default on a buy) and base on
/// a limit one. live / partially_filled are open, filled closed, canceled / mmp_canceled cancelled (a partly filled cancel
/// keeps what filled). Another state or order type is refused.
pub fn parse_order(order_id: &str, o: &Value) -> Result<OrderState, VenueError> {
    let dig = |k: &str| super::dig_or_raise(o, k);
    let inst = dig("instId")?.as_str().ok_or_else(unreadable)?;
    let limit = match dig("ordType")?.as_str() {
        Some("market") => false,
        Some("limit" | "post_only" | "fok" | "ioc") => true,
        other => return Err(VenueError::Rejected(vec![format!("Unknown OKX order type: {}", other.unwrap_or_default())])),
    };
    let sell = match dig("side")?.as_str() { Some("buy") => false, Some("sell") => true, _ => return Err(unreadable()) };
    let status = match dig("state")?.as_str() {
        Some("live" | "partially_filled") => OrderStatus::Open,
        Some("filled") => OrderStatus::Closed,
        Some("canceled" | "mmp_canceled") => OrderStatus::Cancelled,
        other => return Err(VenueError::Rejected(vec![format!("Unknown OKX order state: {}", other.unwrap_or_default())])),
    };
    let size = optional(&o["sz"])?;
    // A market order's unit is read, never assumed (`add_order` always names it): a size in an unknown unit is unreadable.
    let quote_sized = !limit && match o["tgtCcy"].as_str() { Some("quote_ccy") => true, Some("base_ccy") => false, _ => return Err(unreadable()) };
    let (amount, quote_amount) = if quote_sized { (None, size) } else { (size, None) };
    // A fill is read, never assumed: `accFillSz` must be a number ≥ 0, and > 0 on an order OKX calls (partially) filled.
    let amount_exec = required(dig("accFillSz")?)?;
    if (!amount_exec.is_positive() && !amount_exec.is_zero()) || (amount_exec.is_zero() && matches!(o["state"].as_str(), Some("filled" | "partially_filled"))) { return Err(unreadable()); }
    let average = optional(&o["avgPx"])?.filter(|p| p.is_positive());
    // A fill is never booked without its own price (else the ledger would value it at the placement's).
    if amount_exec.is_positive() && average.is_none() { return Err(unreadable()); }
    let quote_amount_exec = match &average { Some(p) => &amount_exec * p, None => BigDec::zero() };
    let price = average.or(if limit { optional(&o["px"])? } else { None });
    Ok(OrderState { own_id: super::own_id(&o["ordId"]), client_id: super::reference(&o["clOrdId"]), zero_fill_at: None, txid: order_id.into(), status, price, amount, quote_amount, amount_exec,
                    quote_amount_exec: Some(quote_amount_exec), limit, sell, pair: Some(inst.into()), asset_class: None })
}

/// The prices of a GET /api/v5/market/tickers answer's `data`: each row's `instId` and `last` (a later row for an instId
/// replacing an earlier one); a `last` that is no decimal is left out.
pub fn ticker_prices(body: &Value) -> Result<Vec<(String, BigDec)>, VenueError> {
    if top(body).0 != "0" { return Err(VenueError::Rejected(vec![api_error(body)])); }
    let mut out: Vec<(String, BigDec)> = vec![];
    for row in body["data"].as_array().ok_or_else(unreadable)? {
        let inst = super::dig_or_raise(row, "instId")?.as_str().ok_or_else(unreadable)?.to_string();
        if let Some(p) = crate::v2::json_to_d(super::dig_or_raise(row, "last")?).ok().flatten() {
            out.retain(|(s, _)| *s != inst);
            out.push((inst, p));
        }
    }
    Ok(out)
}

/// history-candles' bar for each timeframe: UTC-opened bars (OKX's plain 1D/1W/1M open at UTC+8).
pub fn bar(timeframe: Timeframe) -> &'static str {
    match timeframe {
        Timeframe::Minute => "1m", Timeframe::FiveMinutes => "5m", Timeframe::FifteenMinutes => "15m", Timeframe::ThirtyMinutes => "30m",
        Timeframe::Hour => "1H", Timeframe::FourHours => "4H", Timeframe::Day => "1Dutc", Timeframe::ThreeDays => "3Dutc",
        Timeframe::Week => "1Wutc", Timeframe::Month => "1Mutc",
    }
}

/// Free (`availBal`) amounts of a GET /api/v5/account/balance answer, by `ccy`: the trading account's one row of `details`.
/// `frozenBal` must read too. A failure envelope is the venue's refusal.
pub fn trading_balances(body: &Value) -> Result<Vec<(String, BigDec, BigDec)>, VenueError> {
    if top(body).0 != "0" { return Err(VenueError::Rejected(vec![api_error(body)])); }
    let account = body["data"].as_array().and_then(|rows| rows.first()).ok_or_else(unreadable)?;
    let details = account["details"].as_array().ok_or_else(unreadable)?;
    details.iter().map(|d| {
        let ccy = super::dig_or_raise(d, "ccy")?.as_str().ok_or_else(unreadable)?.to_string();
        Ok((ccy, optional(super::dig_or_raise(d, "availBal")?)?.unwrap_or_else(BigDec::zero), optional(super::dig_or_raise(d, "frozenBal")?)?.unwrap_or_else(BigDec::zero)))
    }).collect()
}

/// The trading account's cash holdings for the tracker (PLAN-okx A5): per `details` row, free = `cashBal` − `ordFrozen` and
/// locked = `ordFrozen`. Never `eq`/`availBal`, which carry unrealized P&L and strategy equity in the margin modes.
pub fn trading_holdings(body: &Value) -> Result<Vec<(String, BigDec, BigDec)>, VenueError> {
    if top(body).0 != "0" { return Err(VenueError::Rejected(vec![api_error(body)])); }
    let account = body["data"].as_array().and_then(|rows| rows.first()).ok_or_else(unreadable)?;
    account["details"].as_array().ok_or_else(unreadable)?.iter().map(|d| {
        let ccy = super::dig_or_raise(d, "ccy")?.as_str().ok_or_else(unreadable)?.to_string();
        let cash = optional(super::dig_or_raise(d, "cashBal")?)?.unwrap_or_else(BigDec::zero);
        let frozen = optional(&d["ordFrozen"])?.unwrap_or_else(BigDec::zero);
        Ok((ccy, &cash - &frozen, frozen))
    }).collect()
}

/// GET /api/v5/asset/balances (the funding account): (ccy, availBal, frozenBal) per row.
pub fn funding_balances(body: &Value) -> Result<Vec<(String, BigDec, BigDec)>, VenueError> {
    if top(body).0 != "0" { return Err(VenueError::Rejected(vec![api_error(body)])); }
    body["data"].as_array().ok_or_else(unreadable)?.iter().map(|d| {
        let ccy = super::dig_or_raise(d, "ccy")?.as_str().ok_or_else(unreadable)?.to_string();
        Ok((ccy, optional(super::dig_or_raise(d, "availBal")?)?.unwrap_or_else(BigDec::zero), optional(super::dig_or_raise(d, "frozenBal")?)?.unwrap_or_else(BigDec::zero)))
    }).collect()
}

/// Whether an order OKX found by our client id is the one the intent sent (PLAN-okx A3): spot cash, the same side, type and
/// size, a market order's unit, a limit order's price. A reused id naming another order proves nothing.
pub fn matches_intent(row: &Value, state: &OrderState, intent: &Value) -> bool {
    let dec = |v: &Value| v.as_str().and_then(|s| BigDec::parse(s).ok());
    let same = |a: Option<BigDec>, b: Option<BigDec>| matches!((a, b), (Some(a), Some(b)) if a == b);
    let side_ok = intent["side"].as_str().is_none_or(|s| (s == "sell") == state.sell);
    // The order's own quote currency (the instId's, the only one `add_order` names).
    let quote = row["instId"].as_str().and_then(|i| i.split_once('-')).map(|(_, q)| q);
    let currency_ok = row["tradeQuoteCcy"].as_str().is_none_or(|c| c.is_empty() || Some(c) == quote);
    let limit = intent["limit"].as_bool() == Some(true);
    // Exactly what `add_order` sent: `limit` or `market` (never ioc/fok/post_only), and a market order's `tgtCcy`.
    let type_ok = row["ordType"].as_str() == Some(if limit { "limit" } else { "market" });
    let unit_ok = limit || row["tgtCcy"].as_str() == Some(if intent["quote_type"].as_bool() == Some(true) { "quote_ccy" } else { "base_ccy" });
    let price_ok = !limit || same(dec(&row["px"]), dec(&intent["wire_price"]).or_else(|| dec(&intent["price"])));
    row["tdMode"].as_str() == Some("cash") && type_ok && side_ok && currency_ok && state.limit == limit && unit_ok && price_ok && same(dec(&row["sz"]), dec(&intent["volume"]))
}

/// `matches_intent`, and created within the intent's send window [at − 60 s, deadline + 60 s] (OKX drops an order past its
/// `expTime`, the deadline): else `row` is another order, `Rejected` with NOT_OURS.
fn sent_by(row: &Value, state: &OrderState, intent: &Value, wire_id: &str) -> Result<(), VenueError> {
    let time = |k: &str| intent[k].as_str().and_then(|s| DateTime::parse_from_rfc3339(s).ok()).map(|t| t.with_timezone(&Utc));
    let (Some(at), Some(deadline)) = (time("at"), time("deadline")) else { return Err(unreadable()) };
    if !matches_intent(row, state, intent) { return Err(VenueError::Rejected(vec![format!("{NOT_OURS}: another order for {wire_id}")])); }
    let slack = Duration::seconds(60);
    let created = candles::to_i(&row["cTime"]).and_then(DateTime::from_timestamp_millis).ok_or_else(unreadable)?;
    if created < at - slack || created > deadline + slack { return Err(VenueError::Rejected(vec![format!("{NOT_OURS}: an order created at {created} for {wire_id}")])); }
    Ok(())
}

/// How a placement answer reads (`add_order`), apart from the transport.
pub fn placement_outcome(status: u16, body: &str, cl_ord_id: &str, inst: &str) -> Result<String, VenueError> {
    let Ok(value) = http::decode_json(body) else {
        return Err(VenueError::Ambiguous(if body.is_empty() { format!("OKX answered the order with status {status} and no body") } else { UNREADABLE.into() }));
    };
    let message = api_error(&value);
    // `data` must be an array: anything else proves nothing.
    let Some(rows) = value["data"].as_array() else { return Err(VenueError::Ambiguous(format!("{UNREADABLE}: {message}"))) };
    // Only one row, and one echoing our clOrdId, speaks for this order (OKX echoes the id it was sent); none is an envelope
    // verdict (auth, parameters); anything else is not ours.
    let ours = match rows.as_slice() {
        [] => None,
        [row] if row["clOrdId"].as_str() == Some(cl_ord_id) => Some(row),
        _ => return Err(VenueError::Ambiguous(format!("{NOT_OURS}: {message}"))),
    };
    let top_code = top(&value).0;
    if (200..300).contains(&status) && top_code == "0" {
        let row = ours.ok_or_else(|| VenueError::Ambiguous(NO_ORDER_ID.into()))?;
        if text(&row["sCode"]) != "0" { return Err(VenueError::Ambiguous(format!("{NOT_OURS}: {message}"))); }
        let id = text(&row["ordId"]);
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) { return Err(VenueError::Ambiguous(NO_ORDER_ID.into())); }
        return Ok(format!("{inst}-{id}"));
    }
    // A refusal: a row's own sCode, or the envelope's code when OKX answered with no row (auth and parameter errors).
    let code = match ours { Some(row) => text(&row["sCode"]), None => top_code };
    let definitive = status < 500 && status != 429 && REFUSALS.contains(&code.as_str());
    Err(if definitive { VenueError::Rejected(vec![message]) } else { VenueError::Ambiguous(message) })
}

#[derive(Clone)]
pub struct OkxVenue<T: Transport> { transport: T, base: String, pairs: Pairs, identity: Option<Value> }

impl<T: Transport> OkxVenue<T> {
    pub fn new(transport: T, base: &str) -> Self { Self { transport, base: base.into(), pairs: Pairs::default(), identity: None } }
    /// The key this venue sends with (`venue::key_identity`), recorded in each intent and compared before a recovery asks.
    pub fn with_identity(mut self, credentials: &crate::crypto::Credentials) -> Self { self.identity = Some(super::key_identity(&self.base, credentials)); self }
    /// The exchange's tickers (`Pairs::load`): venue codes to assets.
    pub fn with_pairs(mut self, pairs: Pairs) -> Self { self.pairs = pairs; self }

    pub fn request(&self, method: &'static str, path: &str, query: Vec<(&'static str, String)>, body: Option<Value>) -> HttpRequest {
        HttpRequest { method, base: self.base.clone(), path: path.into(), query, body, not_after: None }
    }

    /// One send: the 2xx body, else the failure. A transport failure is the shared read split; a 401 is `Unauthorized`, a 429
    /// OKX's throttle; anything else non-2xx is its body (OKX's envelope) as the venue's error.
    async fn answer(&self, r: &HttpRequest, limit: usize) -> Result<String, VenueError> {
        let resp = self.transport.send_limited(r, limit).await.map_err(|e| http::transport_failure(e, false, |m| self.transport.redact_diagnostic(&m)))?;
        if (200..300).contains(&resp.status) { return Ok(resp.body); }
        let message = match http::decode_json(&resp.body) {
            Ok(v) if v.get("code").is_some() => api_error(&v),
            _ if resp.body.is_empty() => format!("the server responded with status {} for {} {}", resp.status, r.method, r.url()),
            _ => resp.body,
        };
        Err(match resp.status {
            401 => VenueError::Unauthorized(vec![message]),
            429 => VenueError::Rejected(vec!["OKX API error 50011: Too Many Requests".into()]),
            _ => VenueError::Rejected(vec![message]),
        })
    }

    /// One signed GET's 2xx body of at most `limit` bytes, unparsed, else the failure's text (the answer's body, or the
    /// transport's message), for the balance and ledger reads.
    pub async fn read_text(&self, path: &str, query: Vec<(&'static str, String)>, limit: usize) -> Result<String, String> {
        let r = self.request("GET", path, query, None);
        match self.transport.send_limited(&r, limit).await {
            Err(http::TransportError::Permanent(m) | http::TransportError::NotSent(m) | http::TransportError::MaybeSent(m)) => Err(self.transport.redact_diagnostic(&m)),
            Ok(resp) if (200..300).contains(&resp.status) => Ok(resp.body),
            Ok(resp) if !resp.body.is_empty() => Err(match http::decode_json(&resp.body) { Ok(v) if v.get("code").is_some() => api_error(&v), _ => resp.body }),
            Ok(resp) => Err(format!("the server responded with status {} for GET {}", resp.status, r.url())),
        }
    }

    /// `answer`, decoded, its envelope's code "0" (else the venue's error).
    async fn call(&self, r: &HttpRequest) -> Result<Value, VenueError> {
        let body = http::decode_json(&self.answer(r, http::MAX_BODY).await?).map_err(|_| unreadable())?;
        if top(&body).0 != "0" { return Err(VenueError::Rejected(vec![api_error(&body)])); }
        Ok(body)
    }

    async fn get(&self, path: &str, query: Vec<(&'static str, String)>) -> Result<Value, VenueError> { self.call(&self.request("GET", path, query, None)).await }

    /// GET /api/v5/trade/order by `instId` and `ordId` or `clOrdId`: the order's row, or None for one OKX does not find
    /// (51603, or 51001 once its pair is delisted). Anything else fails.
    async fn order_row(&self, inst: &str, by: (&'static str, String)) -> Result<Option<Value>, VenueError> {
        let r = self.request("GET", ORDER_PATH, vec![("instId", inst.into()), by], None);
        let body = http::decode_json(&self.answer(&r, http::MAX_BODY).await?).map_err(|_| unreadable())?;
        if top(&body).0 != "0" {
            return if NOT_FOUND.contains(&error_code(&body).as_str()) { Ok(None) } else { Err(VenueError::Rejected(vec![api_error(&body)])) };
        }
        match body["data"].as_array().map(Vec::as_slice) {
            Some([]) => Ok(None),
            Some([row]) => Ok(Some(row.clone())),
            _ => Err(unreadable()),
        }
    }

    async fn get_order(&self, order_id: &str) -> Result<Option<OrderState>, VenueError> {
        let (inst, id) = split_order_id(order_id).ok_or_else(|| VenueError::Rejected(vec![format!("OKX: unreadable order id {order_id}")]))?;
        match self.order_row(inst, ("ordId", id.into())).await? {
            Some(row) if text(&row["ordId"]) == id && row["instId"].as_str() == Some(inst) => parse_order(order_id, &row).map(Some),
            Some(_) => Err(VenueError::Rejected(vec![format!("{NOT_OURS}: {order_id}")])),
            None => Ok(None),
        }
    }

    /// The trading account's free amount of `ccy` (absent is 0).
    async fn available(&self, ccy: &str) -> Result<BigDec, VenueError> {
        let body = self.get(BALANCE_PATH, vec![]).await?;
        Ok(trading_balances(&body)?.into_iter().find(|(c, _, _)| c == ccy).map(|(_, free, _)| free).unwrap_or_else(BigDec::zero))
    }

    /// Recovery's lookup by client order id, validated against what the intent sent: our clOrdId and pair, a numeric ordId,
    /// the order type, and a creation time within the send window (OKX answers the latest order of a reused id). A mismatch
    /// is `Rejected`: it proves nothing and the intent stays.
    async fn by_client_id(&self, cl_ord_id: &str, symbol: &str, intent: Option<&Value>) -> Result<Option<OrderState>, VenueError> {
        let wire_id = client_order_id(cl_ord_id)?;
        let Some(row) = self.order_row(symbol, ("clOrdId", wire_id.clone())).await? else { return Ok(None) };
        let id = text(&row["ordId"]);
        if row["clOrdId"].as_str() != Some(wire_id.as_str()) || row["instId"].as_str() != Some(symbol) || id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(VenueError::Rejected(vec![format!("{NOT_OURS}: client order id {wire_id}")]));
        }
        let state = parse_order(&format!("{symbol}-{id}"), &row)?;
        if let Some(intent) = intent { sent_by(&row, &state, intent, &wire_id)?; }
        Ok(Some(state))
    }
}

impl<T: Transport> super::Venue for OkxVenue<T> {
    fn rules(&self) -> &'static VenueRules { &RULES }
    fn placement_identity(&self) -> Option<Value> { self.identity.clone() }

    /// GET /api/v5/market/ticker?instId=: `askPx`, `bidPx` or `last`. A zero or missing price is "Wrong … price".
    async fn price(&self, ticker: &Ticker, side: PriceSide) -> Result<BigDec, VenueError> {
        let name = &ticker.ticker;
        let body = self.get(TICKER_PATH, vec![("instId", name.clone())]).await?;
        let row = body["data"].as_array().and_then(|rows| rows.first()).ok_or_else(|| VenueError::Rejected(vec![format!("Failed to get OKX ticker for {name}")]))?;
        let (key, label) = match side { PriceSide::Ask => ("askPx", "ask"), PriceSide::Bid => ("bidPx", "bid"), PriceSide::Last => ("last", "last") };
        let price = optional(super::dig_or_raise(row, key)?)?.unwrap_or_else(BigDec::zero);
        if price.is_zero() { return Err(VenueError::Rejected(vec![format!("Wrong {label} price for {name}: {}", price.to_s_f())])); }
        Ok(price)
    }

    /// POST /api/v5/trade/order: instId, tdMode cash, side, ordType, sz, px (limit), clOrdId; a market order's `tgtCcy` is the
    /// unit its volume is in and `banAmend` keeps OKX from shrinking it. Sent at most once, with `expTime` = the send's bound.
    async fn add_order(&self, o: &NewOrder) -> Result<String, VenueError> {
        let cl_ord_id = client_order_id(&o.cl_ord_id)?;
        let mut body = json!({ "instId": o.pair, "tdMode": "cash", "side": o.side.as_str() });
        match &o.kind {
            OrderKind::Market => {
                body["ordType"] = "market".into();
                body["sz"] = o.volume.clone().into();
                body["tgtCcy"] = if o.quote_volume { "quote_ccy" } else { "base_ccy" }.into();
                body["banAmend"] = true.into();
            }
            OrderKind::Limit { price } => {
                if o.quote_volume { return Err(VenueError::Transient("an OKX limit order sized in quote; not sent".into())); }
                if !BigDec::parse(price).is_ok_and(|p| p.is_positive()) { return Err(VenueError::Rejected(vec![format!("Invalid limit price for {}", o.pair)])); }
                body["ordType"] = "limit".into();
                body["sz"] = o.volume.clone().into();
                body["px"] = price.clone().into();
            }
            OrderKind::Crossed { .. } => return Err(super::not_crossing("OKX")),
        }
        // PLAN-okx-eea D8: the instId's own quote currency, named (OKX's default, which some regions refuse to infer).
        if let Some((_, quote)) = o.pair.split_once('-') { body["tradeQuoteCcy"] = quote.into(); }
        body["clOrdId"] = cl_ord_id.clone().into();
        // PLAN-okx A2: the send's bound is the intent's deadline itself, which the transport sends as `expTime`: OKX accepts
        // nothing of this request after it, so recovery's window ends there.
        let r = HttpRequest { not_after: Some(o.deadline), ..self.request("POST", ORDER_PATH, vec![], Some(body)) };
        let resp = self.transport.send(&r).await.map_err(|e| http::transport_failure(e, true, |m| self.transport.redact_diagnostic(&m)))?;
        placement_outcome(resp.status, &resp.body, &cl_ord_id, &o.pair).map_err(|e| match e {
            VenueError::Ambiguous(m) => VenueError::Ambiguous(self.transport.redact_diagnostic(&m)),
            VenueError::Rejected(m) => VenueError::Rejected(m.into_iter().map(|m| self.transport.redact_diagnostic(&m)).collect()),
            other => other,
        })
    }

    /// Each id's order; one OKX does not find is left out (`reports_missing` false: it waits, never abandoned).
    async fn orders(&self, txids: &[String]) -> Result<Vec<OrderState>, VenueError> {
        let mut out = vec![];
        for id in txids { if let Some(o) = self.get_order(id).await? { out.push(o); } }
        Ok(out)
    }

    async fn order_identified<F>(&self, txid: &str, _identify: F) -> Result<(Vec<OrderState>, Vec<String>), VenueError>
    where F: FnMut(&str, Option<&str>, Option<&str>) -> Result<bool, VenueError> {
        match self.get_order(txid).await? {
            Some(o) => Ok((vec![o], vec![])),
            None => Err(VenueError::Rejected(vec![format!("OKX does not find order {txid}")])),
        }
    }

    async fn order_by_client_id(&self, cl_ord_id: &str, symbol: &str, _since: DateTime<Utc>) -> Result<Option<OrderState>, VenueError> {
        self.by_client_id(cl_ord_id, symbol, None).await
    }

    /// `order_by_client_id` checked against the recorded intent (`sent_by`).
    async fn recovery_with(&self, intent: &Value, cl_ord_id: &str, symbol: &str, _since: DateTime<Utc>) -> Result<Option<OrderState>, VenueError> {
        self.by_client_id(cl_ord_id, symbol, Some(intent)).await
    }

    /// By its ordId, then held to what recovery checks: a client id can be used again, so it alone never names the order.
    async fn named_order(&self, intent: &Value, r: &super::OrderRef) -> Result<Option<OrderState>, VenueError> {
        let wire_id = client_order_id(intent["cl_ord_id"].as_str().ok_or_else(unreadable)?)?;
        let (inst, id) = split_order_id(&r.external_id).ok_or_else(unreadable)?;
        let Some(row) = self.order_row(inst, ("ordId", id.into())).await? else { return Ok(None) };
        if text(&row["ordId"]) != id || row["instId"].as_str() != Some(inst) || row["clOrdId"].as_str() != Some(wire_id.as_str()) {
            return Err(VenueError::Rejected(vec![format!("{NOT_OURS}: {}", r.external_id)]));
        }
        let state = parse_order(&r.external_id, &row)?;
        sent_by(&row, &state, intent, &wire_id)?;
        Ok(Some(state))
    }

    /// OKX's fill history is read by the ledger; polling has no fill fallback (an unfound order waits).
    async fn fills_from_trades(&self, _txids: &[String], _since: DateTime<Utc>) -> Result<Vec<OrderState>, VenueError> { Ok(vec![]) }

    /// The trading account's `availBal` of the asset's OKX code.
    async fn balance(&self, asset_symbol: &str, _all_crypto: bool) -> Result<BigDec, VenueError> {
        let code = self.pairs.assets.iter().find(|(_, symbol)| symbol.as_str() == asset_symbol).map(|(code, _)| code.clone()).unwrap_or_else(|| asset_symbol.to_string());
        self.available(&code).await
    }

    async fn free_base_balance(&self, ticker: &Ticker) -> Result<BigDec, VenueError> { self.available(&ticker.base_code).await }

    async fn settled_quote_balance<F>(&self, ticker: &Ticker, _catalog: F) -> Result<BigDec, VenueError>
    where F: FnOnce() -> Result<crate::sync::balances::Catalog, VenueError> { self.available(&ticker.quote_code).await }

    /// GET /api/v5/market/tickers?instType=SPOT (`ticker_prices`), each price its decimal's `to_s('F')`.
    async fn tickers_prices(&self, _symbols: &[String]) -> Result<Vec<(String, Value)>, VenueError> {
        let text = self.answer(&self.request("GET", TICKERS_PATH, vec![("instType", "SPOT".into())], None), TICKERS_LIMIT).await?;
        let body = match http::decode_json(&text) {
            Err(http::DecodeError::NotJson) => return Err(VenueError::Rejected(vec![self.transport.redact_diagnostic(&text)])),
            other => other.map_err(|_| unreadable())?,
        };
        Ok(ticker_prices(&body)?.into_iter().map(|(symbol, price)| (symbol, Value::String(price.to_s_f()))).collect())
    }

    /// POST /api/v5/trade/cancel-order, then the order itself: an accepted cancel only asks OKX to cancel. `Ok` once the
    /// order is over (cancelled or filled: the reversal's follow-up poll books it); still open, or unread, is `Transient`, so
    /// the reversal keeps its cancel entry and the reserve (D-KUCOIN-CANCEL-OBLIGATION, given to OKX).
    async fn cancel(&self, txid: &str) -> Result<(), VenueError> {
        let (inst, id) = split_order_id(txid).ok_or_else(|| VenueError::Rejected(vec![format!("OKX: unreadable order id {txid}")]))?;
        let r = self.request("POST", CANCEL_PATH, vec![], Some(json!({ "instId": inst, "ordId": id })));
        let body = http::decode_json(&self.answer(&r, http::MAX_BODY).await?).map_err(|_| unreadable())?;
        let accepted = top(&body).0 == "0" && body["data"].as_array().and_then(|rows| rows.first()).is_some_and(|row| text(&row["sCode"]) == "0");
        if !accepted && !CANCEL_DONE.contains(&error_code(&body).as_str()) { return Err(VenueError::Rejected(vec![api_error(&body)])); }
        match self.get_order(txid).await {
            Ok(Some(o)) if matches!(o.status, OrderStatus::Cancelled | OrderStatus::Closed) => Ok(()),
            Ok(Some(_)) => Err(VenueError::Transient(format!("OKX: order {txid} is still open after its cancel"))),
            Ok(None) => Err(VenueError::Transient(format!("OKX: order {txid} not found after its cancel"))),
            Err(e) => Err(VenueError::Transient(e.message())),
        }
    }

    /// GET history-candles, newest first, paged back with `after` (= the oldest row's time) from now until a page reaches
    /// `start_at` or comes back short; rows [ts, o, h, l, c, vol, …], sorted ascending, the forming one kept.
    async fn candles(&self, ticker: &Ticker, start_at: DateTime<Utc>, timeframe: Timeframe) -> Result<Vec<Candle>, VenueError> {
        let start_ms = start_at.timestamp_millis();
        let (mut after, mut out): (Option<i64>, Vec<Candle>) = (None, vec![]);
        for _ in 0..candles::MAX_CANDLE_PAGES {
            let mut q = vec![("instId", ticker.ticker.clone()), ("bar", bar(timeframe).to_string()), ("limit", CANDLE_PAGE.to_string())];
            q.extend(after.map(|a| ("after", a.to_string())));
            let body = candles::get(&self.transport, &self.request("GET", CANDLES, q, None), str::to_string, Some("OKX API error 50011: Too Many Requests"), unreadable).await?;
            if !body.is_object() { return Err(unreadable()); }
            if top(&body).0 != "0" { return Err(VenueError::Rejected(vec![api_error(&body)])); }
            let rows = body["data"].as_array().ok_or_else(unreadable)?;
            let mut oldest: Option<i64> = None;
            for row in rows {
                let ms = row.get(0).and_then(candles::to_i).ok_or_else(unreadable)?;
                oldest = Some(oldest.map_or(ms, |o: i64| o.min(ms)));
                if ms < start_ms { continue; }
                let at = candles::at_ms(ms).ok_or_else(unreadable)?;
                out.push(candles::fields(at, row, [1, 2, 3, 4, 5]).ok_or_else(unreadable)?);
            }
            match oldest {
                Some(o) if rows.len() >= CANDLE_PAGE && o > start_ms && after.is_none_or(|a| o < a) => after = Some(o),
                _ => {
                    out.sort_by_key(|c| c.at);
                    out.dedup_by_key(|c| c.at);
                    return Ok(out);
                }
            }
        }
        Err(candles::too_many_pages("OKX"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_split_at_the_last_dash_and_client_ids_are_32_alphanumerics() {
        assert_eq!(split_order_id("BTC-USDT-680800019749904384"), Some(("BTC-USDT", "680800019749904384")));
        assert_eq!(split_order_id("BTC-USDT"), None);
        assert_eq!(split_order_id("680800019749904384"), None);
        assert_eq!(client_order_id("9b1deb4d-3b7d-4bad-9bdd-2b0d7b3dcb6d").unwrap(), "9b1deb4d3b7d4bad9bdd2b0d7b3dcb6d");
        assert!(client_order_id("has_underscore").is_err());
        assert!(client_order_id(&"a".repeat(33)).is_err());
    }

    #[test]
    fn an_error_is_named_by_its_row_code_else_the_envelope_code() {
        assert_eq!(api_error(&json!({"code": "1", "msg": "", "data": [{"sCode": "51008", "sMsg": "Order failed. Insufficient USDT balance"}]})),
                   "OKX API error 51008: Order failed. Insufficient USDT balance");
        assert_eq!(api_error(&json!({"code": "50111", "msg": "Invalid OK-ACCESS-KEY", "data": []})), "OKX API error 50111: Invalid OK-ACCESS-KEY");
    }
}
