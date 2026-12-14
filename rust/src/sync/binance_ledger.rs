//! AccountTransaction::SyncJob for a Binance key: Exchanges::Binance#get_ledger (deposits, withdrawals, spot trades,
//! converts, fiat payments, dust, dividends, Simple Earn rewards, subscriptions and redemptions), its row mapping, then
//! AccountTransactionSync#store! and TransferMatcher.run! as ledger.rs ports them. Read only: signed GETs and the
//! public exchange information. A12 supersedes Q9 for identity collisions: retain legacy rows,
//! assign only missing siblings new IDs, and give every newly inserted dust pair a distinct group.
//!
//! Where it reads more than 2.x (D2b rulings; each a listed divergence in rust/tests/sync_parity.rs, 2.x's result
//! beside Rust's, and a 2.x defect to fix so the engines converge):
//! - every failed request, unreadable answer or number fails the whole sync and nothing is stored (2.x skips a failed
//!   symbol or source and stores a garbage amount as 0);
//! - trades are read per symbol by id (`fromId`: one past the largest trade id stored for it, else 0), every page of
//!   1000, so a symbol's history is whole whatever its length (2.x reads the 500 most recent, or 500 from a time);
//!   the watermark still counts what 2.x's read returns, stored trades included (`v2_trades_seen`), so it moves as
//!   2.x's does;
//! - the symbols are found again every run, from Binance's exchange information: on a wide run every pair whose base or
//!   quote the account ever held (this run's rows, today's balances, every stored row), between two of those the pairs that
//!   can have a new trade (`binance_pairs`); 2.x re-reads only fiat-quoted pairs
//!   it already stored, so a coin/coin pair or a new pair is never read again after the first sync;
//! - transfers are walked from the watermark less 25 hours to now, in 2.x's own 89-day windows, with no 80-day floor
//!   (2.x's floor drops what happened while an instance was off longer); deposits are stored at status 1 and 6
//!   (credited), and a transfer still pending holds the watermark at its time, so it is read again until it settles;
//! - every other source is walked in windows Binance accepts from that same start (or from the source's opening on a
//!   full sync: 2.x asks a full sync's fiat, dust, dividend and earn sources with no start, and Binance answers only
//!   its recent days), each window paged where the endpoint pages; a window that fills an unpageable answer fails the
//!   sync (2.x keeps the first page: 100 converts, 500 dividends, 100 dust sweeps);
//! - withdrawal history (18000 of the 180000-a-minute account weight), converts (3000 account weight) and Simple Earn
//!   (150 IP weight) are paced, as are the trade lists; 2.x sends everything back to back;
//! - flexible earn rewards are asked once per reward type, which Binance requires (2.x sends none, is refused, and
//!   stores no flexible reward);
//! - a Simple Earn row without 2.x's amount field (`rewards`, `purchaseAmount`) is read from the `amount` Binance
//!   documents for locked rewards, subscriptions and redemptions (2.x stores 0 for those);
//! - an applyTime is read as UTC (2.x reads it in the process's zone);
//! - margin and futures are not read (ruling Q11); the key carries no note of it: `last_sync_error` is the tracker's
//!   "Sync failed" banner, so a run that completes clears it, as 2.x's does;
//! - a Binance.US key's ledger is this same walk at api.binance.us, without the sources Exchanges::BinanceUs never asks
//!   (converts, fiat payments, dust and Simple Earn: its `import_*` overrides are no-ops; margin and futures are read for
//!   neither): deposits, withdrawals, spot trades and dividends (`others`' `us`).
use super::activities::{Entry, Raw};
use super::binance_pairs::{self, Scope, Snapshot};
use super::{binance_identity::{Context, Event, Source, Unread}, binance_writer::{self, Input}};
use super::ledger::{self, Outcome, Progress};
use super::wire::{self, Budget, Node};
use super::{capture_bound_version, load_key_of, phase, record_sync_error, sql_time, Failure, Key, SyncError};
use crate::crypto::Credentials;
use crate::engine::Clock;
use crate::jobs::Db;
use crate::v2::BigDec;
use crate::venue::binance::{self, BinanceVenue, BINANCE, BINANCE_US, READ_RECV_WINDOW};
use crate::venue::http::Transport;
use chrono::{DateTime, Duration, TimeZone, Utc};
use rusqlite::{params, Connection};
use serde_json::Value;
use sha2::Digest;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

pub const DEPOSITS_PATH: &str = "/sapi/v1/capital/deposit/hisrec";
pub const WITHDRAWALS_PATH: &str = "/sapi/v1/capital/withdraw/history";
pub const TRADES_PATH: &str = "/api/v3/myTrades";
pub const EXCHANGE_INFO_PATH: &str = "/api/v3/exchangeInfo";
pub const ACCOUNT_PATH: &str = "/api/v3/account";
/// Exchanges::Binance::TRANSFER_PAGE, and Binance's maximum for myTrades.
pub const PAGE: usize = 1000;
/// Exchanges::Binance#each_window's span for transfers (Binance refuses 90 days or more).
pub const WINDOW_DAYS: i64 = 89;
/// TRANSFER_HISTORY_FROM: Binance opened in July 2017.
pub const HISTORY_FROM_MS: i64 = 1_498_867_200_000; // 2017-07-01T00:00:00Z
pub const OVERLAP_HOURS: i64 = 25;
/// Exchanges::Binance#ledger_window: 2.x floors an incremental start to 80 days ago.
pub const LEDGER_WINDOW_DAYS: i64 = 80;
/// What one myTrades answer holds when 2.x sends no limit.
pub const V2_TRADES: usize = 500;
/// What one answer may hold. The exchange information lists every symbol Binance ever had (a few thousand).
pub const MAX_PAGE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_INFO_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_PAGE_NODES: usize = 400_000;
pub const MAX_INFO_NODES: usize = 8_000_000;
/// What one run may read in all; past it the sync fails, nothing stored.
pub const MAX_ENTRIES: usize = 500_000;
/// Ledger rows per write transaction (ledger::BATCH).
const BATCH: usize = 100;

/// Exchanges::Binance::FIAT_CURRENCIES: a trade quoted in one of these, or a dollar stablecoin, is a buy or a sell;
/// any other is a swap pair.
pub const FIAT_CURRENCIES: [&str; 21] = ["USD", "EUR", "GBP", "AUD", "CAD", "JPY", "CHF", "TRY", "BRL", "PLN", "UAH", "CZK", "SEK", "NOK", "DKK", "HUF", "RON", "BGN", "ZAR", "NGN", "KES"];
fn fiat_like(quote: &str) -> bool { FIAT_CURRENCIES.contains(&quote) || ["USD", "USDT", "USDC", "BUSD", "DAI", "FDUSD"].contains(&quote) }

const BUY: i64 = 0;
const SELL: i64 = 1;
const SWAP_IN: i64 = 2;
const SWAP_OUT: i64 = 3;
const DEPOSIT: i64 = 4;
const WITHDRAWAL: i64 = 5;
const STAKING_REWARD: i64 = 6;
const AIRDROP: i64 = 8;

pub const CONVERT_PATH: &str = "/sapi/v1/convert/tradeFlow";
pub const FIAT_PATH: &str = "/sapi/v1/fiat/payments";
pub const DUST_PATH: &str = "/sapi/v1/asset/dribblet";
pub const DIVIDEND_PATH: &str = "/sapi/v1/asset/assetDividend";
/// CONVERT_HISTORY_FROM: Convert opened in 2020.
pub const CONVERT_FROM_MS: i64 = 1_577_836_800_000; // 2020-01-01T00:00:00Z
/// DustLog keeps only records after 2020-12-01.
pub const DUST_FROM_MS: i64 = 1_606_780_800_000; // 2020-12-01T00:00:00Z
/// Simple Earn's history endpoints opened in 2023; nothing older is served by them.
pub const EARN_FROM_MS: i64 = 1_672_531_200_000; // 2023-01-01T00:00:00Z
/// The longest window each source accepts: converts and Simple Earn 30 days, dividends 180. Fiat payments and dust
/// document none; they are asked in the transfers' 89 days.
const CONVERT_DAYS: i64 = 30;
const EARN_DAYS: i64 = 30;
/// Flexible rewards are asked once per reward type: Binance refuses the call without one (-1102, "Mandatory parameter
/// 'type'"), though its docs say it defaults to ALL. 2.x sends none, so Binance refuses 2.x's every call, and 2.x
/// skips the source in silence.
const FLEXIBLE_REWARD_TYPES: [&str; 3] = ["BONUS", "REALTIME", "REWARDS"];
const DIVIDEND_DAYS: i64 = 179;
/// What one answer of an unpageable source holds at most: past it the window may be cut short.
const CONVERT_LIMIT: usize = 1000;
const DIVIDEND_LIMIT: usize = 500;
const DUST_LIMIT: usize = 100;
const FIAT_ROWS: usize = 500;
const EARN_SIZE: usize = 100;
/// #import_earn_rewards and #import_earn_subscriptions: path, entry type, tx_id prefix and the amount's field.
pub(super) const EARN: [(&str, i64, &str, &str); 6] = [
    ("/sapi/v1/simple-earn/flexible/history/rewardsRecord", STAKING_REWARD, "flex-reward", "rewards"),
    ("/sapi/v1/simple-earn/locked/history/rewardsRecord", STAKING_REWARD, "lock-reward", "rewards"),
    ("/sapi/v1/simple-earn/flexible/history/subscriptionRecord", WITHDRAWAL, "flex-sub", "purchaseAmount"),
    ("/sapi/v1/simple-earn/flexible/history/redemptionRecord", DEPOSIT, "flex-redeem", "amount"),
    ("/sapi/v1/simple-earn/locked/history/subscriptionRecord", WITHDRAWAL, "lock-sub", "purchaseAmount"),
    ("/sapi/v1/simple-earn/locked/history/redemptionRecord", DEPOSIT, "lock-redeem", "amount"),
];

/// How far apart the calls go. LIVE keeps withdrawal history under Binance's account weight (10 a minute) and the
/// trade lists at about a third of the IP weight the bots share.
#[derive(Clone, Copy, Debug)]
pub struct Pacing { pub withdrawals: std::time::Duration, pub trades: std::time::Duration, pub converts: std::time::Duration, pub earn: std::time::Duration }
impl Pacing {
    /// Withdrawals at 10 a minute (account weight 18000 of 180000), trades at 4000 of the 6000 IP weight a minute (20
    /// each; a full sync reads every pair of every coin held, a few thousand), converts at 40 a minute (3000 account
    /// weight each), Simple Earn at 30 a minute (150 IP weight each, 4500 of the 6000).
    pub const LIVE: Pacing = Pacing { withdrawals: std::time::Duration::from_secs(6), trades: std::time::Duration::from_millis(300),
                                      converts: std::time::Duration::from_millis(1500), earn: std::time::Duration::from_secs(2) };
    pub const NONE: Pacing = Pacing { withdrawals: std::time::Duration::ZERO, trades: std::time::Duration::ZERO, converts: std::time::Duration::ZERO, earn: std::time::Duration::ZERO };
}

/// `Time.at(ms / 1000.0)` as 2.x stores it: the Float quotient, its microseconds truncated (ActiveRecord keeps six
/// digits of the exact value of that double, so ...123 ms is stored as .122999).
pub fn v2_time_at_ms(ms: i64) -> Option<DateTime<Utc>> { v2_time_at_secs_f(ms as f64 / 1000.0) }

/// `Time.at(f)` of a Float of seconds as 2.x stores it: the double's exact value, its microseconds truncated.
pub fn v2_time_at_secs_f(f: f64) -> Option<DateTime<Utc>> {
    if !f.is_finite() { return None; }
    let bits = f.to_bits();
    let negative = bits >> 63 == 1;
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    let fraction = (bits & ((1u64 << 52) - 1)) as i128;
    let (mantissa, exp) = if exponent == 0 { (fraction, -1074) } else { (fraction | (1i128 << 52), exponent - 1075) };
    // value = ±mantissa × 2^exp; the microseconds are floor(value × 10^6).
    let scaled = mantissa.checked_mul(1_000_000)?;
    let micros = if exp >= 0 { scaled.checked_shl(exp as u32)? } else if exp > -127 { let q = scaled >> (-exp); if negative && (q << (-exp)) != scaled { q + 1 } else { q } } else { 0 };
    let micros = if negative { -micros } else { micros };
    DateTime::<Utc>::from_timestamp_micros(i64::try_from(micros).ok()?)
}

/// An applyTime ("YYYY-MM-DD HH:MM:SS"), as UTC (D2b ruling Q8).
pub fn apply_time(text: &str) -> Option<DateTime<Utc>> {
    chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").ok().map(|t| Utc.from_utc_datetime(&t))
}

fn ms(t: DateTime<Utc>) -> i64 { t.timestamp_millis() }

/// Each_window's [start, end] pairs: abutting, at most WINDOW_DAYS long, from `start` up to `end`, pinned once.
pub fn windows(start: i64, end: i64, days: i64) -> Vec<(i64, i64)> {
    let span = days * 24 * 60 * 60 * 1000;
    let mut out = vec![];
    let mut from = start;
    while from < end { let to = (from + span).min(end); out.push((from, to)); from = to; }
    out
}

/// A read that failed: the text the key records, and whether 2.x would have raised (a malformed answer) rather
/// than returned the venue's failure.
pub(crate) type Fail = (String, bool);

pub(super) fn page_of(text: &str, what: &str, nodes: usize) -> Result<Node, Fail> {
    match wire::read(text, &mut Budget(nodes), None) {
        Ok(node) => Ok(node),
        // Not JSON: 2.x's failure is the body itself.
        Err(wire::Refused::NotJson | wire::Refused::TooDeep) => Err((text.to_string(), false)),
        Err(refused) => Err((refused.text(what), true)),
    }
}

pub(super) fn objects(node: &Node, what: &str) -> Result<Vec<Raw>, Fail> {
    let Node::Array(items) = node else { return Err((format!("unreadable {what}"), true)) };
    items.iter().map(|item| Raw::from_node(item).map_err(|_| (format!("unreadable {what}"), true))).collect()
}

/// An integer field (a time in milliseconds, an id).
fn integer(raw: &Raw, key: &str, what: &str) -> Result<i64, Fail> {
    raw.value.get(key).and_then(Value::as_i64).ok_or_else(|| (format!("unreadable {what} {key}"), true))
}

/// `field.to_d`, strictly: a number the venue wrote, never a missing or garbage value read as 0 (D2b ruling Q10).
pub(super) fn amount(raw: &Raw, key: &str, what: &str) -> Result<BigDec, Fail> {
    match raw.number(key) {
        Ok(Some(n)) => Ok(n),
        Ok(None) => Err((format!("unreadable {what} {key}: missing"), true)),
        Err(why) => Err((format!("{what}: {why}"), true)),
    }
}

/// A JSON value as 2.x would store it in a string column (`tx_id`): a string as it is, a number as its digits.
pub(super) fn text(v: Option<&Value>) -> Option<String> {
    match v { Some(Value::String(s)) => Some(s.clone()), Some(Value::Number(n)) => Some(n.to_string()), _ => None }
}

pub(super) fn entry(entry_type: i64, base: &str, base_amount: BigDec, raw: &Raw, at: DateTime<Utc>) -> Entry {
    Entry { entry_type, base_currency: Some(base.into()), base_amount, quote_currency: None, quote_amount: None, fee_currency: None, fee_amount: None,
            tx_id: None, group_id: None, description: None, transacted_at: Some(at), raw: raw.clone() }
}

/// What the transfers held: entries, coins named, and the earliest time of a transfer still pending.
#[derive(Default)]
struct Transfers { entries: Vec<Entry>, coins: BTreeSet<String>, pending: Option<DateTime<Utc>> }

/// One deposit: #get_ledger's deposit entry at status 1, and at 6 (credited); pending at 0 and 8.
fn deposit(raw: &Raw, out: &mut Transfers) -> Result<(), Fail> {
    let status = raw.value.get("status").and_then(Value::as_i64).ok_or_else(|| ("unreadable deposit status".to_string(), true))?;
    let at = v2_time_at_ms(integer(raw, "insertTime", "deposit")?).ok_or_else(|| ("unreadable deposit insertTime".to_string(), true))?;
    match status {
        1 | 6 => {
            let coin = raw.value["coin"].as_str().ok_or_else(|| ("unreadable deposit coin".to_string(), true))?;
            let mut e = entry(DEPOSIT, coin, amount(raw, "amount", "deposit")?, raw, at);
            e.tx_id = text(raw.value.get("txId"));
            out.coins.insert(coin.to_string());
            out.entries.push(e);
        }
        0 | 8 => out.pending = Some(out.pending.map_or(at, |p| p.min(at))),
        _ => {}
    }
    Ok(())
}

/// One withdrawal: #get_ledger's withdrawal entry at status 6; pending at 0, 2 and 4.
fn withdrawal(raw: &Raw, out: &mut Transfers) -> Result<(), Fail> {
    let status = raw.value.get("status").and_then(Value::as_i64).ok_or_else(|| ("unreadable withdrawal status".to_string(), true))?;
    let at = raw.value["applyTime"].as_str().and_then(apply_time).ok_or_else(|| ("unreadable withdrawal applyTime".to_string(), true))?;
    match status {
        6 => {
            let coin = raw.value["coin"].as_str().ok_or_else(|| ("unreadable withdrawal coin".to_string(), true))?;
            let mut e = entry(WITHDRAWAL, coin, amount(raw, "amount", "withdrawal")?, raw, at);
            // `wd['transactionFee']&.to_d`: absent is no fee.
            e.fee_amount = raw.number("transactionFee").map_err(|why| (format!("withdrawal: {why}"), true))?;
            e.fee_currency = Some(coin.into());
            e.tx_id = text(raw.value.get("txId")).or_else(|| text(raw.value.get("id")));
            out.coins.insert(coin.to_string());
            out.entries.push(e);
        }
        0 | 2 | 4 => out.pending = Some(out.pending.map_or(at, |p| p.min(at))),
        _ => {}
    }
    Ok(())
}

/// #normalize_trade: a fiat-quoted trade is one buy or sell row; any other is a swap pair, the received leg carrying the
/// commission. Ids and group ids are 2.x's to the byte (D2b ruling Q9): "SYMBOL-orderId-id", "-in" the base leg.
pub fn normalize_trade(raw: &Raw, symbol: &str, base: &str, quote: &str) -> Result<Vec<Entry>, Fail> {
    let buyer = !matches!(raw.value.get("isBuyer"), None | Some(Value::Null) | Some(Value::Bool(false)));
    let id = text(raw.value.get("id")).ok_or_else(|| ("unreadable trade id".to_string(), true))?;
    let order = text(raw.value.get("orderId")).ok_or_else(|| ("unreadable trade orderId".to_string(), true))?;
    let trade_id = format!("{symbol}-{order}-{id}");
    let at = v2_time_at_ms(integer(raw, "time", "trade")?).ok_or_else(|| ("unreadable trade time".to_string(), true))?;
    let (qty, quote_qty, commission) = (amount(raw, "qty", "trade")?, amount(raw, "quoteQty", "trade")?, amount(raw, "commission", "trade")?);
    let commission_asset = raw.value.get("commissionAsset").and_then(Value::as_str).map(str::to_string);
    if fiat_like(quote) {
        let mut e = entry(if buyer { BUY } else { SELL }, base, qty, raw, at);
        e.quote_currency = Some(quote.into());
        e.quote_amount = Some(quote_qty);
        e.fee_currency = commission_asset.clone().map(Into::into);
        e.fee_amount = Some(commission);
        e.tx_id = Some(trade_id);
        return Ok(vec![e]);
    }
    let group: Option<crate::sync::activities::Text> = Some(format!("swap_{trade_id}").into());
    let mut base_leg = entry(if buyer { SWAP_IN } else { SWAP_OUT }, base, qty, raw, at);
    base_leg.tx_id = Some(format!("{trade_id}-in"));
    base_leg.group_id = group.clone();
    let mut quote_leg = entry(if buyer { SWAP_OUT } else { SWAP_IN }, quote, quote_qty, raw, at);
    quote_leg.tx_id = Some(format!("{trade_id}-out"));
    quote_leg.group_id = group;
    let fee_leg = if buyer { &mut base_leg } else { &mut quote_leg };
    fee_leg.fee_currency = commission_asset.map(Into::into);
    fee_leg.fee_amount = Some(commission);
    Ok(vec![base_leg, quote_leg])
}

/// The largest trade id stored per symbol, read from 2.x's own tx_ids ("SYMBOL-orderId-id", a swap leg with "-in" or
/// "-out" after it). A tx_id of any other shape (a file import's) is not one.
pub fn trade_cursor(tx_id: &str) -> Option<(String, i64)> {
    let mut parts = tx_id.split('-');
    let (symbol, order, id) = (parts.next()?, parts.next()?, parts.next()?);
    if !matches!(parts.next(), None | Some("in") | Some("out")) || parts.next().is_some() { return None; }
    if symbol.is_empty() || !symbol.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()) || order.parse::<i64>().is_err() { return None; }
    Some((symbol.to_string(), id.parse().ok()?))
}

/// What the run starts from, read in one phase.
/// `stored`: every stored trade per symbol (id, time); `pairs`: Exchanges::Binance#known_traded_symbols, the pairs 2.x
/// re-reads on an incremental sync (base and quote of a stored trade row with a quote); `orders`: the (base, quote) of this
/// account's bot orders, as this exchange's tickers spell them. `snapshot`: what the last complete run saw; `rows_to`: the
/// highest ledger row id now; `moved`: the coins named by rows stored since the snapshot; `listed`: the stored
/// rows an incremental run reads again (type, coin, time in ms).
struct Start { key: Key, watermark: Option<DateTime<Utc>>, raw_watermark: Option<i64>, coins: BTreeSet<String>, cursors: HashMap<String, i64>,
               stored: HashMap<String, Vec<(i64, DateTime<Utc>)>>, pairs: HashSet<String>, orders: HashSet<(String, String)>,
               snapshot: Option<Snapshot>, rows_to: i64, moved: BTreeSet<String>, listed: HashSet<(i64, String, i64)>, scope: Scope }

fn start(c: &Connection, key_id: i64, version: &crate::engine::model::CredentialVersion, narrow: bool, now: DateTime<Utc>) -> Result<Start, SyncError> {
    let key = load_key_of(c, key_id, &[BINANCE, BINANCE_US])?;
    let raw_watermark = key.last_synced_at.map(|t| t.timestamp_micros());
    // A watermark another credential produced is read as none: the history is read whole (#511).
    let watermark = if super::cache::ledger_produced_by(c, key_id, version)? { key.last_synced_at } else { None };
    let snapshot = binance_pairs::snapshot(c, key_id, version, key.scope.account)?;
    let last_wide = crate::jobs::state::read(c, super::jobs::LEDGER_SYNC_WIDE, Some(&key_id.to_string())).map_err(SyncError)?.last_success_at;
    let scope = if watermark.is_none() { Scope::Full } else if narrow { Scope::Narrow }
        else if snapshot.is_none() || binance_pairs::wanted(c, key_id)?.is_some() || binance_pairs::due(version, last_wide, now) { Scope::Wide } else { Scope::Selective };
    // Before the rows are read: one stored meanwhile counts as new to the next run.
    let rows_to: i64 = c.query_row("SELECT coalesce(max(id), 0) FROM account_transactions", [], |r| r.get(0))?;
    let since = snapshot.as_ref().map_or(i64::MAX, |s| s.rows_to);
    let (mut moved, mut listed) = (BTreeSet::new(), HashSet::new());
    let overlap = watermark.map(|w| w - Duration::hours(OVERLAP_HOURS + 1));
    let mut coins = BTreeSet::new();
    let mut cursors: HashMap<String, i64> = HashMap::new();
    let mut stored: HashMap<String, Vec<(i64, DateTime<Utc>)>> = HashMap::new();
    let mut pairs = HashSet::new();
    // #710: the key's account's rows only: another account's trade ids would move this one's cursors past its own trades.
    let mut s = c.prepare(&format!("SELECT base_currency, quote_currency, fee_currency, {}, entry_type, transacted_at, id FROM account_transactions WHERE user_id = ?1 AND exchange_id = ?2 AND {}",
                                   key.scope.row_id("account_transactions"), key.scope.rows("account_transactions")))?;
    let mut rows = s.query(params![key.user_id, key.exchange_id])?;
    while let Some(r) = rows.next()? {
        let new = r.get::<_, i64>(6)? > since;
        for i in 0..3 { if let Some(coin) = r.get::<_, Option<String>>(i)? { if new { moved.insert(coin.clone()); } coins.insert(coin); } }
        if let (Some(from), Some(coin), Some(at)) = (overlap, r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(5)?) {
            let at = crate::codec::parse_time(&at)?;
            if at >= from { listed.insert((r.get(4)?, coin, binance_writer::identity_ms(at))); }
        }
        if ![BUY, SELL, SWAP_IN, SWAP_OUT].contains(&r.get::<_, i64>(4)?) { continue; }
        if let (Some(base), Some(quote)) = (r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?) { pairs.insert(format!("{base}{quote}")); }
        if let Some((symbol, id)) = r.get::<_, Option<String>>(3)?.as_deref().and_then(trade_cursor) {
            let max = cursors.entry(symbol.clone()).or_insert(id);
            *max = (*max).max(id);
            if let Some(at) = r.get::<_, Option<String>>(5)? { stored.entry(symbol).or_default().push((id, crate::codec::parse_time(&at)?)); }
        }
    }
    drop(rows);
    let mut orders = HashSet::new();
    {
        let mut s = c.prepare(&format!("SELECT DISTINCT k.base, k.quote FROM transactions t JOIN bots b ON b.id = t.bot_id \
                                        JOIN tickers k ON k.exchange_id = t.exchange_id AND k.base_asset_id = t.base_asset_id AND k.quote_asset_id = t.quote_asset_id \
                                        WHERE b.user_id = ?1 AND t.exchange_id = ?2 AND {}", key.scope.orders("t")))?;
        for pair in s.query_map(params![key.user_id, key.exchange_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? { orders.insert(pair?); }
    }
    Ok(Start { key, watermark, raw_watermark, coins, cursors, stored, pairs, orders, snapshot, rows_to, moved, listed, scope })
}

struct Symbol { base: String, quote: String, trading: bool }

/// GET /api/v3/exchangeInfo: every symbol with its base, quote and whether it trades. Binance lists every symbol it ever
/// had (7 MB); reading it whole into one `Raw` held ~200 MB for a map under 1 MB. `lean_symbols` reads it a member and a
/// symbol at a time; `symbols_whole` answers whatever the lean read cannot, as it always has.
fn symbols(text: &str) -> Result<HashMap<String, Symbol>, Fail> {
    let node = page_of(text, "the exchange information", MAX_INFO_NODES)?;
    lean_symbols(&node).map_or_else(|| symbols_whole(&node), Ok)
}

/// `symbols_whole`'s map, or None where it would refuse. serde's `Value` read of the whole answer is its read of each
/// root member (wire took the syntax and caps nesting under serde's limit); serde_json's raw-value key is special only
/// as an object's first key, checked here at the root, and nested objects meet it as they would whole.
fn lean_symbols(node: &Node) -> Option<HashMap<String, Symbol>> {
    let Node::Object(members) = node else { return None };
    if members.first().is_some_and(|(k, _)| k == "$serde_json::private::RawValue") { return None; }
    let mut list = None;
    for (key, member) in members {
        if key == "symbols" { list = Some(member); continue; }
        serde_json::from_str::<Value>(&member.text()).ok()?;
    }
    let Some(Node::Array(items)) = list else { return None };
    let mut out = HashMap::new();
    for item in items {
        // `objects`: the wire shape is an object, and its Value is what `Raw::from_node` reads.
        if !matches!(item, Node::Object(_)) { return None; }
        let s: Value = serde_json::from_str(&item.text()).ok()?;
        let field = |k: &str| s.get(k).and_then(Value::as_str).map(str::to_string);
        out.insert(field("symbol")?, Symbol { base: field("baseAsset")?, quote: field("quoteAsset")?, trading: s["status"] == "TRADING" });
    }
    Some(out)
}

fn symbols_whole(node: &Node) -> Result<HashMap<String, Symbol>, Fail> {
    let info = Raw::from_node(node).map_err(|_| ("unreadable exchange information".to_string(), true))?;
    let list = info.member("symbols").ok_or_else(|| ("unreadable exchange information".to_string(), true))?;
    let mut out = HashMap::new();
    for s in objects(list, "exchange information symbol")? {
        let field = |k: &str| s.value.get(k).and_then(Value::as_str).map(str::to_string).ok_or_else(|| (format!("unreadable exchange information {k}"), true));
        out.insert(field("symbol")?, Symbol { base: field("baseAsset")?, quote: field("quoteAsset")?, trading: s.value["status"] == "TRADING" });
    }
    Ok(out)
}

/// GET /api/v3/account: the coins held now (free or locked above zero), each with its amount.
fn held(text: &str) -> Result<BTreeMap<String, String>, Fail> {
    let node = page_of(text, "an account", MAX_PAGE_NODES)?;
    let account = Raw::from_node(&node).map_err(|_| ("unreadable account".to_string(), true))?;
    let list = account.member("balances").ok_or_else(|| ("KeyError: Key path balances not found".to_string(), true))?;
    let mut out = BTreeMap::new();
    for b in objects(list, "balance")? {
        let Some(asset) = b.value.get("asset").and_then(Value::as_str) else { continue };
        let total = &amount(&b, "free", "balance")? + &amount(&b, "locked", "balance")?;
        if total.is_positive() { out.insert(asset.to_string(), total.to_s_f()); }
    }
    Ok(out)
}

/// `seen`: the newest row time 2.x's read of the same venue returns (AccountTransactionSync's `max_seen`).
/// `balances`: the spot amounts before any trade was read; `halted`: the symbols not trading then.
pub(crate) struct Fetched { entries: Vec<Packed>, pending: Option<DateTime<Utc>>, seen: Option<DateTime<Utc>>, balances: BTreeMap<String, String>, halted: BTreeSet<String> }

/// One row as a read holds it until the whole history is in hand: its venue object as one text, not as the two trees an
/// `Entry` carries (a trade's 254 bytes took over 3 KB), so a long history fits a small install. `unpack` is the row again.
/// `guard`: a row with a canonical identity (A12), which the guarded writer stores.
pub(crate) struct Packed { entry: Entry, raw: Box<str>, guard: Option<Box<Event>> }
impl Packed {
    fn new(mut entry: Entry) -> Self {
        let raw = std::mem::replace(&mut entry.raw, Raw::from_value(Value::Null)).into_verbatim().into();
        Self { entry, raw, guard: None }
    }
    pub(super) fn guarded(Input { entry, event }: Input) -> Self { Self { guard: Some(Box::new(event.seed())), ..Self::new(entry) } }
    fn unpack(&self) -> Result<Entry, SyncError> {
        let raw = Raw::parse(&self.raw).and_then(Result::ok).ok_or_else(|| SyncError("a fetched Binance row no longer reads".into()))?;
        Ok(Entry { raw, ..self.entry.clone() })
    }
    /// `unpack` of a guarded row, its identity read again from the row itself.
    pub(super) fn input(&self) -> Result<Input, SyncError> {
        let entry = self.unpack()?;
        let (Some(seed), Some(at)) = (&self.guard, entry.transacted_at) else { return Err(SyncError("a fetched Binance row lost its identity".into())) };
        let event = seed.legacy(&entry.raw.value, binance_writer::identity_ms(at)).map_err(|reason| SyncError(format!("Binance A12 unresolved: {reason}")))?;
        Ok(Input { entry, event })
    }
    /// The row without its raw record.
    pub(super) fn entry(&self) -> &Entry { &self.entry }
    pub(super) fn entry_digest(&self) -> [u8; 32] { sha2::Sha256::digest(format!("{:?}{}", self.entry, self.raw)).into() }
    fn at(&self, ms: i64) -> bool { self.entry.transacted_at.is_some_and(|t| binance_writer::identity_ms(t) == ms) }
    pub(super) fn digest(&self) -> String { hex::encode(sha2::Sha256::digest(format!("{:?}{}{}", self.entry, self.raw, serde_json::to_string(&self.guard).expect("event")))) }
}

/// Refuses a read past MAX_ENTRIES, asked after every page.
fn bounded(rows: usize) -> Result<(), Fail> {
    if rows > MAX_ENTRIES { Err((format!("more than {MAX_ENTRIES} ledger entries in one run"), true)) } else { Ok(()) }
}

/// Every read of the run; no database handle in reach.
/// `now`: where its windows end, the instant the run prepared at (what a wide completion says it covers); `clock` signs.
#[allow(clippy::too_many_arguments)]
async fn fetch<T: Transport, K: Clock + ?Sized>(venue: &BinanceVenue<T>, clock: &K, pacing: Pacing, from: i64, start: &Start, now: DateTime<Utc>) -> Result<Fetched, Fail> {
    let (scope, full) = (start.scope, start.scope == Scope::Full);
    let us = start.key.exchange_type == BINANCE_US;
    let mut t = Transfers::default();
    let parse = |text: String, what: &'static str| async move {
        tokio::task::spawn_blocking(move || page_of(&text, what, MAX_PAGE_NODES).and_then(|node| objects(&node, what)))
            .await.unwrap_or_else(|_| Err(("reading the venue's answer was interrupted".into(), true)))
    };
    let mut withdrawal_calls = 0;
    let mut entries: Vec<Packed> = vec![];
    // A transfer with no identity refuses the read, once the coins are known.
    let (mut refused, mut refusals): (Option<Fail>, usize) = (None, 0);
    for (window_start, window_end) in windows(from, ms(now), WINDOW_DAYS) {
        for (path, what) in [(DEPOSITS_PATH, "deposit"), (WITHDRAWALS_PATH, "withdrawal")] {
            let mut offset = 0;
            loop {
                if path == WITHDRAWALS_PATH { if withdrawal_calls > 0 { tokio::time::sleep(pacing.withdrawals).await; } withdrawal_calls += 1; }
                let query = vec![("startTime", window_start.to_string()), ("endTime", window_end.to_string()), ("offset", offset.to_string()),
                                 ("limit", PAGE.to_string()), ("recvWindow", READ_RECV_WINDOW.to_string())];
                let rows = parse(venue.signed_get(path, query, clock.now(), MAX_PAGE_BYTES).await.map_err(|e| (e, false))?, what).await?;
                for raw in &rows { if path == DEPOSITS_PATH { deposit(raw, &mut t)?; } else { withdrawal(raw, &mut t)?; } }
                let source = if path == DEPOSITS_PATH { Source::Deposit } else { Source::Withdrawal };
                for entry in t.entries.drain(..) {
                    match identified(entry, source, Context::default()) { Ok(i) => entries.push(Packed::guarded(i)), Err(e) => { refusals += 1; refused.get_or_insert(e); } }
                }
                bounded(entries.len() + refusals)?;
                if rows.len() < PAGE { break; }
                offset += PAGE;
            }
        }
    }
    // The symbols, found again every run.
    let info = venue.public_get(EXCHANGE_INFO_PATH, vec![("showPermissionSets", "false".to_string())], MAX_INFO_BYTES).await.map_err(|e| (e, false))?;
    let all = tokio::task::spawn_blocking(move || symbols(&info)).await.unwrap_or_else(|_| Err(("reading the venue's answer was interrupted".into(), true)))?;
    let account = venue.signed_get(ACCOUNT_PATH, vec![("omitZeroBalances", "true".to_string()), ("recvWindow", READ_RECV_WINDOW.to_string())], clock.now(), MAX_PAGE_BYTES)
        .await.map_err(|e| (e, false))?;
    let mut coins = start.coins.clone();
    coins.extend(t.coins.iter().cloned());
    let balances = tokio::task::spawn_blocking(move || held(&account)).await.unwrap_or_else(|_| Err(("reading the venue's answer was interrupted".into(), true)))?;
    coins.extend(balances.keys().cloned());
    let mut moved = start.moved.clone();
    if let Some(before) = &start.snapshot {
        moved.extend(binance_pairs::moved(&before.balances, &balances));
        // A coin in spot only between two wide reads, with no row naming it.
        if scope.whole() { coins.extend(before.held.iter().cloned()); }
    }
    let list: Vec<(&str, &str, &str, bool)> = all.iter().map(|(n, s)| (n.as_str(), s.base.as_str(), s.quote.as_str(), s.trading)).collect();
    let halted: BTreeSet<String> = list.iter().filter(|s| !s.3).map(|s| s.0.to_string()).collect();
    let stored: HashSet<&str> = start.cursors.keys().map(String::as_str).collect();
    let known: HashSet<&str> = start.pairs.iter().chain(start.cursors.keys()).map(String::as_str).collect();
    let orders: HashSet<(&str, &str)> = start.orders.iter().map(|(b, q)| (b.as_str(), q.as_str())).collect();
    let known = narrow_symbols(&list, &known, &orders, &stored);
    let candidates = |coins: &BTreeSet<String>, moved: &BTreeSet<String>| -> Vec<String> {
        if scope == Scope::Narrow { return known.clone(); }
        let mut out: BTreeSet<String> = known.iter().cloned().collect();
        if scope != Scope::Full { out.extend(list.iter().filter(|(_, b, q, _)| moved.contains(*b) && moved.contains(*q)).map(|s| s.0.to_string())); }
        if scope.whole() {
            let held: HashSet<&str> = coins.iter().map(String::as_str).collect();
            out.extend(candidate_symbols(&list, &held, &stored, full));
            // Halted now, and not at every read since the last wide one: it may have traded in between.
            if let Some(before) = &start.snapshot {
                out.extend(list.iter().filter(|(n, b, q, trading)| !trading && !before.halted.contains(*n) && (held.contains(b) || held.contains(q))).map(|s| s.0.to_string()));
            }
        }
        out.into_iter().collect()
    };
    let mut seen = entries.iter().filter_map(|e| e.entry.transacted_at).max();
    // 2.x's trade read starts at the floored start (an incremental sync), or reads the latest page (a full one).
    let v2_from = (!full).then(|| from.max(ms(now - Duration::days(LEDGER_WINDOW_DAYS))));
    if let Some(refused) = refused { return Err(refused); }
    let mut calls = 0;
    // The pairs are chosen again after each round: the rows just read may name a coin not known before (a chain of trades, a
    // coin bought and withdrawn). The other sources are read after the first round, in 2.x's order.
    let (mut asked, mut unexpected, mut sources, mut named): (BTreeSet<String>, usize, bool, usize) = (BTreeSet::new(), 0, false, 0);
    loop {
        for e in &entries[named..] {
            let e = e.entry();
            // A stored row read again in the overlap moved nothing since. Not told by its age: a transfer settles days after its date.
            let new = e.transacted_at.zip(e.base_currency.as_deref()).is_none_or(|(at, coin)| !start.listed.contains(&(e.entry_type, coin.to_string(), binance_writer::identity_ms(at))));
            for coin in [e.base_currency.as_deref(), e.quote_currency.as_deref(), e.fee_currency.as_deref()].into_iter().flatten() {
                if new { moved.insert(coin.to_string()); }
                coins.insert(coin.to_string());
            }
        }
        named = entries.len();
        let round: Vec<String> = candidates(&coins, &moved).into_iter().filter(|n| !asked.contains(n)).collect();
        if round.is_empty() && sources { break; }
        for name in &round {
            let s = &all[name];
            let mut read: Vec<(i64, DateTime<Utc>)> = vec![];
            let mut from_id = start.cursors.get(name).map_or(0, |id| id + 1);
            loop {
                if calls > 0 { tokio::time::sleep(pacing.trades).await; }
                calls += 1;
                let query = vec![("symbol", name.clone()), ("fromId", from_id.to_string()), ("limit", PAGE.to_string()), ("recvWindow", READ_RECV_WINDOW.to_string())];
                let trades = parse(venue.signed_get(TRADES_PATH, query, clock.now(), MAX_PAGE_BYTES).await.map_err(|e| (e, false))?, "trade").await?;
                let mut last = None;
                for raw in &trades {
                    let id = integer(raw, "id", "trade")?;
                    if id < from_id || last.is_some_and(|l| id <= l) { return Err(("the trade list's ids do not advance: nothing was read".into(), true)); }
                    last = Some(id);
                    let rows = normalize_trade(raw, name, &s.base, &s.quote)?;
                    if let Some(at) = rows[0].transacted_at { read.push((id, at)); }
                    entries.extend(rows.into_iter().map(Packed::new));
                }
                bounded(entries.len())?;
                match (trades.len() < PAGE, last) { (true, _) | (_, None) => break, (false, Some(l)) => from_id = l + 1 }
            }
            if !read.is_empty() && !known.contains(name) && (!moved.contains(&s.base) || !moved.contains(&s.quote)) { unexpected += read.len(); }
            asked.insert(name.clone());
            let v2_reads = if full { t.coins.contains(&s.base) || balances.contains_key(&s.base) } else { start.pairs.contains(name) };
            let newest = if v2_reads { v2_trades_seen(start.stored.get(name).map_or(&[][..], Vec::as_slice), &read, v2_from) } else { read.iter().map(|r| r.1).max() };
            seen = seen.max(newest);
        }
        if !sources {
            sources = true;
            let read = entries.len();
            others(venue, clock, pacing, (!full).then_some(from), us, now, &mut entries).await?;
            seen = seen.max(entries[read..].iter().filter_map(|e| e.entry.transacted_at).max());
        }
    }
    crate::engine::log(&format!("[Binance] key {}: {scope:?} read of {} pairs, {} known; {unexpected} new trades on pairs no balance pointed at", start.key.id, asked.len(), known.len()));
    Ok(Fetched { entries, pending: t.pending, seen, balances, halted })
}

/// One signed GET whose answer is an object.
async fn object_at<T: Transport, K: Clock + ?Sized>(venue: &BinanceVenue<T>, clock: &K, path: &'static str, query: Vec<(&'static str, String)>) -> Result<Raw, Fail> {
    let text = venue.signed_get(path, query, clock.now(), MAX_PAGE_BYTES).await.map_err(|e| (e, false))?;
    tokio::task::spawn_blocking(move || page_of(&text, path, MAX_PAGE_NODES).and_then(|node| Raw::from_node(&node).map_err(|_| (format!("unreadable {path}"), true))))
        .await.unwrap_or_else(|_| Err(("reading the venue's answer was interrupted".into(), true)))
}

/// `Array(page[key])`: the objects listed under `key`, none when it is absent or null.
fn listed(page: &Raw, key: &str, what: &str) -> Result<Vec<Raw>, Fail> {
    match page.member(key) {
        None => Ok(vec![]),
        Some(Node::Scalar(s)) if s == "null" => Ok(vec![]),
        Some(node) => objects(node, what),
    }
}

/// `value.to_i / 1000.0` of the first of `keys` present: a time in milliseconds, written as a number or its digits.
fn millis_at(raw: &Raw, keys: &[&str], what: &str) -> Result<DateTime<Utc>, Fail> {
    let value = keys.iter().find_map(|k| raw.value.get(*k).filter(|v| !v.is_null()));
    let ms = match value { Some(Value::Number(n)) => n.as_i64(), Some(Value::String(s)) => s.parse().ok(), _ => None };
    ms.and_then(v2_time_at_ms).ok_or_else(|| (format!("unreadable {what} {}", keys[0]), true))
}

fn coin(raw: &Raw, key: &str, what: &str) -> Result<String, Fail> {
    raw.value.get(key).and_then(Value::as_str).map(str::to_string).ok_or_else(|| (format!("unreadable {what} {key}"), true))
}

/// The total a paged answer states (`page['total'].to_i`).
fn total(page: &Raw) -> i64 {
    match page.value.get("total") { Some(Value::Number(n)) => n.as_i64().unwrap_or(0), Some(Value::String(s)) => s.parse().unwrap_or(0), _ => 0 }
}

/// #import_convert_trades, #import_fiat_payments, #import_dust_conversions, #import_dividends, #import_earn_rewards and
/// #import_earn_subscriptions, in 2.x's order, each walked from `since` (a full sync: from the source's opening) to now.
/// `us`: Binance.US's list (Exchanges::BinanceUs makes every one but #import_dividends a no-op).
async fn others<T: Transport, K: Clock + ?Sized>(venue: &BinanceVenue<T>, clock: &K, pacing: Pacing, since: Option<i64>, us: bool, now: DateTime<Utc>, entries: &mut Vec<Packed>) -> Result<(), Fail> {
    let now = ms(now);
    let recv = || ("recvWindow", READ_RECV_WINDOW.to_string());
    // The windows of a source Binance.US does not have: none.
    let binance_only = |from: i64, days: i64| if us { vec![] } else { windows(from, now, days) };
    for (call, (start, end)) in binance_only(since.unwrap_or(CONVERT_FROM_MS), CONVERT_DAYS).into_iter().enumerate() {
        if call > 0 { tokio::time::sleep(pacing.converts).await; }
        let page = object_at(venue, clock, CONVERT_PATH, vec![("startTime", start.to_string()), ("endTime", end.to_string()), ("limit", CONVERT_LIMIT.to_string()), recv()]).await?;
        let list = listed(&page, "list", "convert")?;
        if list.len() >= CONVERT_LIMIT || page.value.get("moreData") == Some(&Value::Bool(true)) {
            return Err(("more converts in one 30-day window than Binance answers at once: nothing was stored".into(), true));
        }
        for conv in &list {
            let quote = text(conv.value.get("quoteId")).ok_or_else(|| ("unreadable convert quoteId".to_string(), true))?;
            let at = millis_at(conv, &["createTime"], "convert")?;
            let group: Option<crate::sync::activities::Text> = Some(format!("convert_{quote}").into());
            let mut out = entry(SWAP_OUT, &coin(conv, "fromAsset", "convert")?, amount(conv, "fromAmount", "convert")?, conv, at);
            (out.tx_id, out.group_id, out.description) = (Some(format!("{quote}-out")), group.clone(), Some("Convert".into()));
            let mut inn = entry(SWAP_IN, &coin(conv, "toAsset", "convert")?, amount(conv, "toAmount", "convert")?, conv, at);
            (inn.tx_id, inn.group_id, inn.description) = (Some(format!("{quote}-in")), group, Some("Convert".into()));
            entries.extend([out, inn].map(Packed::new));
        }
        bounded(entries.len())?;
    }
    for (kind, entry_type, prefix, description) in [(0, BUY, "fiat-buy", "Fiat purchase"), (1, SELL, "fiat-sell", "Fiat sale")] {
        for (start, end) in binance_only(since.unwrap_or(HISTORY_FROM_MS), WINDOW_DAYS) {
            let mut number = 1;
            loop {
                let page = object_at(venue, clock, FIAT_PATH, vec![("transactionType", kind.to_string()), ("beginTime", start.to_string()), ("endTime", end.to_string()),
                                                                   ("page", number.to_string()), ("rows", FIAT_ROWS.to_string()), recv()]).await?;
                let rows = listed(&page, "data", "fiat payment")?;
                for pay in &rows {
                    if pay.value.get("status").and_then(Value::as_str) != Some("Completed") { continue; }
                    let (crypto, fiat) = (coin(pay, "cryptoCurrency", "fiat payment")?, coin(pay, "fiatCurrency", "fiat payment")?);
                    let (base_amount, quote_amount) = if entry_type == BUY { ("obtainAmount", "sourceAmount") } else { ("sourceAmount", "obtainAmount") };
                    let order = text(pay.value.get("orderNo")).ok_or_else(|| ("unreadable fiat payment orderNo".to_string(), true))?;
                    let mut e = entry(entry_type, &crypto, amount(pay, base_amount, "fiat payment")?, pay, millis_at(pay, &["createTime"], "fiat payment")?);
                    e.quote_amount = Some(amount(pay, quote_amount, "fiat payment")?);
                    e.fee_amount = Some(amount(pay, "totalFee", "fiat payment")?);
                    (e.quote_currency, e.fee_currency) = (Some(fiat.as_str().into()), Some(fiat.into()));
                    (e.tx_id, e.description) = (Some(format!("{prefix}-{order}")), Some(description.into()));
                    entries.push(Packed::new(e));
                }
                bounded(entries.len())?;
                if rows.is_empty() || (number * FIAT_ROWS) as i64 >= total(&page).max(rows.len() as i64) { break; }
                number += 1;
            }
        }
    }
    for (start, end) in binance_only(since.unwrap_or(DUST_FROM_MS), WINDOW_DAYS) {
        let page = object_at(venue, clock, DUST_PATH, vec![("startTime", start.to_string()), ("endTime", end.to_string()), recv()]).await?;
        let dribblets = listed(&page, "userAssetDribblets", "dust conversion")?;
        if dribblets.len() >= DUST_LIMIT { return Err(("more dust conversions in one window than Binance answers at once: nothing was stored".into(), true)); }
        for dribblet in &dribblets {
            entries.extend(repair_map(DUST_PATH, None, dribblet)?.into_iter().map(Packed::guarded));
        }
        bounded(entries.len())?;
    }

    // A full answer may be cut short: its window is read again as two disjoint halves, down to a single millisecond.
    let mut pending: Vec<(i64, i64)> = windows(since.unwrap_or(HISTORY_FROM_MS), now, DIVIDEND_DAYS).into_iter().rev().collect();
    let mut split = false;
    while let Some((start, end)) = pending.pop() {
        if split { tokio::time::sleep(pacing.trades).await; }
        let page = object_at(venue, clock, DIVIDEND_PATH, vec![("startTime", start.to_string()), ("endTime", end.to_string()), ("limit", DIVIDEND_LIMIT.to_string()), recv()]).await?;
        let rows = listed(&page, "rows", "dividend")?;
        if rows.len() >= DIVIDEND_LIMIT {
            if start >= end { return Err(("more dividends in one millisecond than Binance answers at once: nothing was stored".into(), true)); }
            let mid = start + (end - start) / 2;
            pending.extend([(mid + 1, end), (start, mid)]);
            split = true;
            continue;
        }
        for div in &rows {
            let id = text(div.value.get("id")).ok_or_else(|| ("unreadable dividend id".to_string(), true))?;
            let mut e = entry(AIRDROP, &coin(div, "asset", "dividend")?, amount(div, "amount", "dividend")?, div, millis_at(div, &["divTime"], "dividend")?);
            (e.tx_id, e.description) = (Some(format!("dividend-{id}")), div.value.get("enInfo").and_then(Value::as_str).map(str::to_string));
            entries.push(Packed::new(e));
        }
        bounded(entries.len())?;
    }
    let mut calls = 0;
    for (path, _, _, _) in EARN {
        let kinds: &[Option<&str>] = if path == EARN[0].0 { &[Some(FLEXIBLE_REWARD_TYPES[0]), Some(FLEXIBLE_REWARD_TYPES[1]), Some(FLEXIBLE_REWARD_TYPES[2])] } else { &[None] };
        // Two windows share their edge millisecond and Binance answers both with a record there. Each one read at a window's
        // end cancels one copy at the next one's start, so two like rewards stay two.
        let mut edge: Vec<[u8; 32]> = vec![];
        for (start, end) in binance_only(since.unwrap_or(EARN_FROM_MS), EARN_DAYS) { let read = entries.len(); for kind in kinds {
            let mut current = 1;
            loop {
                if calls > 0 { tokio::time::sleep(pacing.earn).await; }
                calls += 1;
                let mut query = vec![("startTime", start.to_string()), ("endTime", end.to_string()), ("current", current.to_string()), ("size", EARN_SIZE.to_string())];
                if let Some(kind) = kind { query.push(("type", kind.to_string())); }
                let page = object_at(venue, clock, path, query).await?;
                let rows = listed(&page, "rows", "earn record")?;
                if rows.is_empty() { break; }
                for row in &rows {
                    for row in repair_map(path, *kind, row)?.into_iter().map(Packed::guarded) {
                        let copy = if row.at(start) { let digest = row.entry_digest(); edge.iter().position(|d| *d == digest) } else { None };
                        match copy { Some(n) => { edge.swap_remove(n); } None => entries.push(row) }
                    }
                }
                bounded(entries.len())?;
                if (current * EARN_SIZE) as i64 >= total(&page) { break; }
                current += 1;
            }
        }
        edge = entries[read..].iter().filter(|e| e.at(end)).map(Packed::entry_digest).collect(); }
    }
    Ok(())
}

/// The maintenance reader shares the exact live mappings, without any live write phases.
pub(super) fn repair_map(path:&str, kind:Option<&str>, raw:&Raw)->Result<Vec<Input>,Fail> {
    let mut result=vec![];
    if [DEPOSITS_PATH,WITHDRAWALS_PATH].contains(&path) {
        let mut transfers=Transfers::default();
        if path==DEPOSITS_PATH {deposit(raw,&mut transfers)?;}else{withdrawal(raw,&mut transfers)?;}
        if transfers.pending.is_some() {return Err(("unsettled transfer".into(),true))}
        for entry in transfers.entries {let source=if entry.entry_type==DEPOSIT {Source::Deposit}else{Source::Withdrawal};result.push(identified(entry,source,Context::default())?);}
    } else if path==DUST_PATH {
        let dribblet=raw;
        let at = millis_at(dribblet, &["operateTime"], "dust conversion")?;
        for detail in &listed(dribblet, "userAssetDribbletDetails", "dust conversion detail")? {
            let id = text(detail.value.get("transId")).ok_or_else(|| ("unreadable dust conversion transId".to_string(), true))?;
            let group: Option<crate::sync::activities::Text> = Some(format!("dust_{id}").into());
            let mut out = entry(SWAP_OUT, &coin(detail, "fromAsset", "dust conversion")?, amount(detail, "amount", "dust conversion")?, detail, at);
            (out.tx_id, out.group_id, out.description) = (Some(format!("dust-{id}-out")), group.clone(), Some("Dust conversion".into()));
            let mut inn = entry(SWAP_IN, "BNB", amount(detail, "transferedAmount", "dust conversion")?, detail, at);
            (inn.fee_currency, inn.fee_amount) = (Some("BNB".into()), Some(amount(detail, "serviceChargeAmount", "dust conversion")?));
            (inn.tx_id, inn.group_id, inn.description) = (Some(format!("dust-{id}-in")), group, Some("Dust conversion".into()));
            let parent = text(dribblet.value.get("transId"));
            let context = Context { parent: parent.as_deref(), occurred_ms: Some(binance_writer::identity_ms(at)), ..Context::default() };
            result.push(identified(out, Source::DustOut, context)?);
            result.push(identified(inn, Source::DustIn, context)?);

        }
    } else {
        let (_,entry_type,prefix,field)=EARN.into_iter().find(|e|e.0==path).ok_or_else(||("unknown repair source".into(),true))?;
        let (id_keys, time_keys, description): (&[&str], &[&str], String) = if entry_type == STAKING_REWARD {
            (&["time", "id"], &["time", "deliverDate"], "Earn reward".into())
        } else {
            (&["purchaseId", "redeemId", "time"], &["time", "createTime"], format!("Earn {}", prefix.replace('-', " ")))
        };
        let row=raw;
        let asset = coin(row, "asset", "earn record")?;
        let id = id_keys.iter().find_map(|k| text(row.value.get(*k))).ok_or_else(|| (format!("unreadable earn record {}", id_keys[0]), true))?;
        let tx_id = if entry_type == STAKING_REWARD { format!("{prefix}-{id}-{asset}") } else { format!("{prefix}-{id}") };
        // 2.x's field, else the one Binance documents for locked rewards and every subscription and
        // redemption (`amount`; 2.x reads nil there and stores 0).
        let quantity = if row.value.get(field).is_some_and(|v| !v.is_null()) { amount(row, field, "earn record")? } else { amount(row, "amount", "earn record")? };
        let mut e = entry(entry_type, &asset, quantity, row, millis_at(row, time_keys, "earn record")?);
        (e.tx_id, e.description) = (Some(tx_id), Some(description.clone()));
        let source = match prefix {
            "flex-reward" => Source::FlexibleReward, "lock-reward" => Source::LockedReward,
            "flex-sub" => Source::FlexibleSubscription, "flex-redeem" => Source::FlexibleRedemption,
            "lock-sub" => Source::LockedSubscription, "lock-redeem" => Source::LockedRedemption,
            _ => unreachable!("the fixed Earn endpoint table"),
        };
        result.push(identified(e, source, Context { requested_type: kind, ..Context::default() })?);

    } Ok(result)
}

fn identified(entry: Entry, source: Source, context: Context<'_>) -> Result<Input, Fail> {
    let event = Event::read(source, &entry.raw.value, context).map_err(|reason| (format!("Binance A12 unresolved: {reason}"), true))?;
    if event.key().is_none() {
        crate::engine::log(&super::binance_identity::keyless_line(source, &entry.raw.value, context.requested_type));
        return Err((format!("Binance A12 unresolved: {}", Unread::keyless(source)), true));
    }
    Ok(Input { entry, event })
}

/// One ledger sync of one Binance or Binance.US key (at its own host), as AccountTransaction::SyncJob#perform runs it,
/// slice 1. Idempotent.
/// `Ok(Err(failure))`: the watermark is untouched and the key records why. Each
/// committed bucket is durable; an unresolved bucket writes nothing and retries safely.
pub async fn sync<T: Transport>(db: &Db, transport: T, key_id: i64, credentials: &Credentials, clock: &dyn Clock, pacing: Pacing) -> Result<Result<Outcome, Failure>, SyncError> {
    let version = capture_bound_version(db, key_id, credentials).await?;
    let venue = phase(db, move |c| Ok(load_key_of(c, key_id, &[BINANCE, BINANCE_US])?.exchange_type)).await?;
    let base = binance::host(&venue).map_or(binance::URL, |(base, _)| base);
    sync_captured(db, transport, base, key_id, credentials, clock, pacing, &version, false, None).await
}

/// A held rate-limit failure (`sync_captured`'s `hold`) that the job gives up on: the key's sync error after all, as
/// `sync_captured` records any failure.
pub(crate) async fn throttled(db: &Db, key_id: i64, credentials: &Credentials, version: &crate::engine::model::CredentialVersion, failure: Failure) -> Result<Result<Outcome, Failure>, SyncError> {
    let (text, creds) = (failure.error, credentials.clone());
    let (error, user_id) = super::commit_for(db, version, move |c| {
        let user_id = c.query_row("SELECT user_id FROM api_keys WHERE id = ?1", [key_id], |r| r.get::<_, i64>(0))?;
        Ok((record_sync_error(c, key_id, &text, &creds)?, user_id))
    }).await?;
    if !failure.raised { ledger::link_transfers_for(db, user_id, Some(version), chrono::Utc::now()).await?; }
    Ok(Err(Failure { error, raised: failure.raised }))
}

/// `base`: where Binance is reached (`Connect::binance_base`; a test points it at a local server). `narrow`: an order-woken
/// run of a healthy key (`sync::jobs`), which on an incremental run reads only the traded pairs; a full import never narrows.
/// How much any other run reads, `start` decides (`binance_pairs::Scope`).
/// `hold`: a run whose read met Binance's rate limit (`BinanceVenue::rate_limited`) records no sync error and sets the
/// cell: the job reads again, or records it (`throttled`).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn sync_captured<T: Transport>(db: &Db, transport: T, base: &str, key_id: i64, credentials: &Credentials, clock: &dyn Clock, pacing: Pacing,
                                                version: &crate::engine::model::CredentialVersion, narrow: bool, hold: Option<&std::cell::Cell<bool>>) -> Result<Result<Outcome, Failure>, SyncError> {
    let prepared = prepare(db, key_id, version, narrow, clock.now()).await?;
    let venue = BinanceVenue::new(transport, base, &credentials.secret).background();
    let fetched = read(&venue, clock, pacing, &prepared).await;
    store(db, key_id, credentials, clock, version, prepared, fetched, venue.rate_limited(), hold).await
}

/// What one read starts from: the stored rows' state it is read against, and the moment it began (the watermark never
/// passes it). Owned, so a read may run apart from the job that prepared it (`sync::jobs`, a wide read beside the runner).
pub(crate) struct Prepared { start: Start, from: i64, now: DateTime<Utc> }
impl Prepared {
    /// When the read began: what a wide completion may say it covers.
    pub(crate) fn began(&self) -> DateTime<Utc> { self.now }
    /// The key's `last_synced_at` the read was prepared against, in microseconds.
    pub(crate) fn raw_watermark(&self) -> Option<i64> { self.start.raw_watermark }
}

/// `sync_captured`'s first phase: the stored state, read in one phase. `now`: the run's start.
pub(crate) async fn prepare(db: &Db, key_id: i64, version: &crate::engine::model::CredentialVersion, narrow: bool, now: DateTime<Utc>) -> Result<Prepared, SyncError> {
    let captured = version.clone();
    let start = phase(db, move |c| start(c, key_id, &captured, narrow, now)).await?;
    // Transfers from the watermark (never past now) less the overlap, else from Binance's opening; no 80-day floor.
    let from = start.watermark.map_or(HISTORY_FROM_MS, |w| ms(w.min(now) - Duration::hours(OVERLAP_HOURS)));
    Ok(Prepared { start, from, now })
}

/// Every read of the run, with no database in reach.
pub(crate) async fn read<T: Transport, K: Clock + ?Sized>(venue: &BinanceVenue<T>, clock: &K, pacing: Pacing, p: &Prepared) -> Result<Fetched, Fail> {
    fetch(venue, clock, pacing, p.from, &p.start, p.now).await
}

/// `sync_captured`'s last phase: a failed read is the key's sync error (or held, `hold`, when `limited`: it met Binance's
/// rate limit); a whole one is stored, all or nothing per write unit, and moves the watermark.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn store(db: &Db, key_id: i64, credentials: &Credentials, clock: &dyn Clock, version: &crate::engine::model::CredentialVersion, prepared: Prepared,
                          fetched: Result<Fetched, Fail>, limited: bool, hold: Option<&std::cell::Cell<bool>>) -> Result<Result<Outcome, Failure>, SyncError> {
    let Prepared { start, now, .. } = prepared;
    let user_id = start.key.user_id;
    let fail = |text: String, raised: bool, limited: bool| {
        let (creds, now) = (credentials.clone(), clock.now());
        async move {
            // Binance's rate limit, held for the job (`hold`): nothing is recorded, and the job reads again or gives up
            // (`throttled`, which records this text as any failure's is).
            if let Some(held) = hold.filter(|_| limited) { held.set(true); return Ok(Err(Failure { error: text, raised })); }
            let error = super::commit_for(db, version, move |c| record_sync_error(c, key_id, &text, &creds)).await?;
            if !raised { ledger::link_transfers_for(db, user_id, Some(version), now).await?; }
            Ok::<_, SyncError>(Err(Failure { error, raised }))
        }
    };
    let fetched = match fetched {
        Ok(fetched) => fetched,
        Err((text, raised)) => return fail(text, raised, limited).await,
    };
    let (prior, raw_watermark, scope) = (start.watermark, start.raw_watermark, start.scope);
    let fresh = Snapshot { stamp: version.cache_stamp(), account: start.key.scope.account, rows_to: start.rows_to, held: fetched.balances.keys().cloned().collect(), halted: fetched.halted, balances: fetched.balances };
    let snapshot = match (scope, start.snapshot) {
        (Scope::Narrow, before) => before.map(|b| b.seen(&fresh.halted, &fresh.balances)),
        (Scope::Selective, Some(before)) => { let Snapshot { halted, held, .. } = before.seen(&fresh.halted, &fresh.balances); Some(Snapshot { halted, held, ..fresh }) }
        _ => Some(fresh),
    };
    let key = Arc::new(start.key);
    let entries = fetched.entries;
    let guarded = entries.iter().enumerate().filter(|(_, e)| e.guard.is_some()).map(|(n, e)| (n, &e.entry));
    let mut batches = match binance_writer::batches(guarded) {
        Ok(batches) => batches,
        Err(error) => return fail(error.0, true, false).await,
    };
    let mut identity_outcome = Outcome::default();
    let mut retained = binance_writer::Retained::default();
    // Stored a unit at a time, each unpacked as it is written (`Progress::over`): every row of this read outside the
    // guarded writer names its id, so none is judged by another row of the read.
    let mut progress = {
        let key = key.clone();
        phase(db, move |c| Ok(Progress::new(ledger::asset_rule(c, key.exchange_id, &key.exchange_type)?, ledger::stored_merged(c, &key)?, Arc::default()))).await?
    };
    let mut from_entry = 0;
    while from_entry < entries.len() {
        if let Some(batch) = batches.remove(&from_entry) {
            // Stamped when stored, not when the read began: a read across midnight invalidates from the store's day, and
            // keeps the snapshots the runner published for the new day meanwhile.
            let batch = batch.into_iter().map(|n| entries[n].input()).collect::<Result<Vec<_>, _>>()?;
            let (key, stored_at) = (key.clone(), clock.now());
            // (A failed write ends the import, and the retained history it was handed goes with it.)
            let out = match super::commit_bots_for_ciphered(db, version, move |c, cipher| {
                retained.check(c)?;
                super::cache::mark_ledger_partial(c, key_id, stored_at)?;
                let (out, added) = binance_writer::store_with(c, cipher, &key, &batch, &mut retained, stored_at)?;
                retained.settle(c, added)?;
                Ok(((out, retained), false))
            }).await {
                Ok((out, kept)) => { retained = kept; out }
                Err(error) if error.0.starts_with("Binance A12 unresolved:") => return fail(error.0, true, false).await,
                Err(error) => return Err(error),
            };
            identity_outcome.imported += out.imported;
            identity_outcome.duplicates += out.duplicates;
            identity_outcome.skipped += out.skipped;
        }
        if entries[from_entry].guard.is_some() { from_entry += 1; continue; }
        let (key, mut to) = (key.clone(), from_entry + 1);
        // The two legs of a crypto trade stay in one unit: either is its pair's cursor, and a stop between them would lose the other.
        let trade = |n: usize| entries[n].entry.group_id.as_deref();
        while to < entries.len() && entries[to].guard.is_none() && (to < from_entry + BATCH || (trade(to).is_some() && trade(to) == trade(to - 1))) { to += 1; }
        let unit = entries[from_entry..to].iter().map(Packed::unpack).collect::<Result<Vec<_>, _>>()?;
        let (rows, unit) = (unit.len(), progress.over(Arc::new(unit)));
        progress = super::commit_for(db, version, move |c| { super::cache::mark_ledger_partial(c, key_id, now)?; ledger::store(c, &key, 0..rows, None, unit, now) }).await?;
        from_entry = to;
    }
    ledger::resolve_recent(db, version, &key, progress.assets.clone(), now).await?;
    let mut outcome = progress.out;
    outcome.imported += identity_outcome.imported;
    outcome.duplicates += identity_outcome.duplicates;
    outcome.skipped += identity_outcome.skipped;
    let max_seen = fetched.seen;
    // The watermark: the newest row 2.x's read returns (its trade page re-reads stored trades; Rust's reads by id never do), held back by a row that could not be saved and by a transfer still pending,
    // never past the moment this sync began; unchanged when nothing was read.
    let watermark = [max_seen, progress.min_skipped, fetched.pending].into_iter().flatten().min().or(prior).map(|w| w.min(now));
    // `update!(last_synced_at:, last_sync_error: nil)`: written only when one of them moves.
    let changed = watermark.map(|w| w.timestamp_micros()) != raw_watermark || key.last_sync_error.is_some();
    // Transfers are linked before the import is stamped complete: a page read between the two, or a stop there, never
    // takes a history with its transfers unlinked as complete.
    let linked = ledger::link_transfers_for(db, user_id, Some(version), clock.now()).await?;
    let producer = version.clone();
    super::commit_for(db, version, move |c| {
        super::cache::record_ledger(c, key_id, &producer, now)?;
        binance_pairs::complete(c, key_id, scope, snapshot.as_ref(), now)?;
        // Compare and set: a watermark another run moved since this read was prepared is newer than this read's, and stays.
        let current: Option<String> = c.query_row("SELECT last_synced_at FROM api_keys WHERE id = ?1", [key_id], |r| r.get(0))?;
        let current = current.map(|t| crate::codec::parse_time(&t).map(|t| t.timestamp_micros()).map_err(|e| SyncError(format!("{e:?}")))).transpose()?;
        if changed && current == raw_watermark { c.execute("UPDATE api_keys SET last_synced_at = ?1, last_sync_error = NULL, updated_at = ?2 WHERE id = ?3", params![watermark.map(sql_time), sql_time(now), key_id])?; }
        Ok(())
    }).await?;
    outcome.watermark = watermark;
    outcome.complete = true;
    outcome.wide_settled = true;
    outcome.linked = linked;
    Ok(Ok(outcome))
}

/// What `backfill` did for one pair.
#[derive(Debug, PartialEq, Eq)]
pub struct Backfilled { pub symbol: String, pub inserted: usize, pub duplicates: usize }

/// `deltabadger binance-backfill`: the trades of each named pair older than its lowest stored one, read from id 0 and
/// stored as a sync stores trades. 2.x's full sync kept only a pair's 500 newest trades, and the sync reads a pair from
/// past its largest stored id, so the older ones are never read otherwise. The caller holds the engine lock (no sync,
/// import or engine runs meanwhile). Every pair is read before anything is stored, and refused when the account holds a
/// row a file wrote on a coin its fills move (base, quote, a commission's coin, in any case): a file's trade can be the
/// same fill in another shape. A key waiting for its UID read reads nothing (`waits_for_read`). Each pair is stored in
/// one transaction with the tracker's invalidation, so a stopped run leaves a pair whole or untouched. The watermark,
/// the import stamps and the job state stay as they are. A venue's answer never reaches the error text.
#[allow(clippy::too_many_arguments)]
pub async fn backfill<T: Transport>(db: &Db, transport: T, base: &str, key_id: i64, credentials: &Credentials, clock: &dyn Clock, pacing: Pacing,
                                    names: &[String]) -> Result<Vec<Backfilled>, SyncError> {
    let version = capture_bound_version(db, key_id, credentials).await?;
    let key = Arc::new(phase(db, move |c| {
        if super::waits_for_read(c, key_id)? { return Err(SyncError("this key's account is not yet identified (its UID is unread): nothing read".into())); }
        load_key_of(c, key_id, &[BINANCE, BINANCE_US])
    }).await?);
    let venue = BinanceVenue::new(transport, base, &credentials.secret).background();
    let unreadable = |what: &str| SyncError(format!("{what}: Binance's answer could not be read or was refused (detail omitted)"));
    let info = venue.public_get(EXCHANGE_INFO_PATH, vec![("showPermissionSets", "false".to_string())], MAX_INFO_BYTES).await.map_err(|_| unreadable("exchange information"))?;
    let all = tokio::task::spawn_blocking(move || symbols(&info)).await.ok().and_then(Result::ok).ok_or_else(|| unreadable("exchange information"))?;
    let mut pairs = vec![];
    for name in names {
        let s = all.get(name).ok_or_else(|| SyncError(format!("{name}: Binance lists no such pair")))?;
        let (k, name_, coins) = (key.clone(), name.clone(), BTreeSet::from([s.base.clone(), s.quote.clone()]));
        let (lowest, filed) = phase(db, move |c| Ok((lowest_api_trade(c, &k, &name_)?, filed_on(c, &k, &coins)?))).await?;
        let lowest = lowest.ok_or_else(|| SyncError(format!("{name}: no trade of it is stored; the sync reads it whole")))?;
        if filed { return Err(SyncError(format!("{name}: a file import holds rows of its coins; nothing stored"))); }
        pairs.push((name.clone(), s.base.clone(), s.quote.clone(), lowest));
    }
    let mut read = vec![];
    let (mut calls, mut held) = (0, 0);
    for (name, base, quote, lowest) in pairs {
        let mut entries = vec![];
        let mut from_id = 0;
        loop {
            if calls > 0 { tokio::time::sleep(pacing.trades).await; }
            calls += 1;
            let query = vec![("symbol", name.clone()), ("fromId", from_id.to_string()), ("limit", PAGE.to_string()), ("recvWindow", READ_RECV_WINDOW.to_string())];
            let text = venue.signed_get(TRADES_PATH, query, clock.now(), MAX_PAGE_BYTES).await.map_err(|_| unreadable(&name))?;
            let trades = page_of(&text, "trade", MAX_PAGE_NODES).and_then(|node| objects(&node, "trade")).map_err(|_| unreadable(&name))?;
            let (mut last, mut reached) = (None, false);
            for raw in &trades {
                let id = integer(raw, "id", "trade").map_err(|_| unreadable(&name))?;
                if id < from_id || last.is_some_and(|l| id <= l) { return Err(SyncError(format!("{name}: the trade list's ids do not advance: nothing stored"))); }
                if id >= lowest { reached = true; break; }
                last = Some(id);
                entries.extend(normalize_trade(raw, &name, &base, &quote).map_err(|_| unreadable(&name))?);
            }
            // Every pair read so far is held until all are stored: the cap counts them all.
            if held + entries.len() > MAX_ENTRIES { return Err(SyncError(format!("{name}: more than {MAX_ENTRIES} ledger entries in one run: nothing stored"))); }
            match (reached || trades.len() < PAGE, last) { (true, _) | (_, None) => break, (false, Some(l)) => from_id = l + 1 }
        }
        held += entries.len();
        // Every coin these fills move (a commission's only when one was charged): a file row on any of them may be one of
        // them. A file row carrying one of their ids would take that fill's place as a duplicate by id.
        let coins: BTreeSet<String> = entries.iter().flat_map(|e| {
            let fee = e.fee_amount.as_ref().is_some_and(|f| !f.is_zero()).then_some(e.fee_currency.as_deref()).flatten();
            [e.base_currency.as_deref(), e.quote_currency.as_deref(), fee]
        }).flatten().map(str::to_string).collect();
        let ids: Vec<String> = entries.iter().filter_map(|e| e.tx_id.clone()).collect();
        let k = key.clone();
        let (filed, taken) = phase(db, move |c| Ok((filed_on(c, &k, &coins)?, filed_id(c, &k, &ids)?))).await?;
        if filed { return Err(SyncError(format!("{name}: a file import holds rows of a coin its trades move; nothing stored"))); }
        if taken { return Err(SyncError(format!("{name}: a file import holds a row with one of its trades' ids; nothing stored"))); }
        read.push((name, entries));
    }
    let mut out = vec![];
    for (name, entries) in read {
        let entries = Arc::new(entries);
        let progress = {
            let (key, batch) = (key.clone(), entries.clone());
            phase(db, move |c| Ok(Progress::new(ledger::asset_rule(c, key.exchange_id, &key.exchange_type)?, ledger::stored_merged(c, &key)?, batch))).await?
        };
        let (k, len) = (key.clone(), entries.len());
        let progress = super::commit_for(db, &version, move |c| {
            let now = Utc::now();
            let progress = ledger::store(c, &k, 0..len, None, progress, now)?;
            if progress.out.imported > 0 { crate::tracker::invalidate_derived(c, k.user_id, now.date_naive())?; }
            Ok(progress)
        }).await?;
        ledger::resolve_recent(db, &version, &key, progress.assets.clone(), clock.now()).await?;
        out.push(Backfilled { symbol: name, inserted: progress.out.imported, duplicates: progress.out.duplicates });
    }
    Ok(out)
}

/// `merge::not_synced`'s shapes, or an origin recorded: a row a file wrote (alias `a`).
fn filed_sql(c: &Connection) -> Result<String, SyncError> {
    let origin = if crate::tracker::import::origins_ready(c)? { "EXISTS(SELECT 1 FROM import_row_origins o WHERE o.transaction_id = a.id) OR " } else { "" };
    Ok(format!("({origin}{})", crate::merge::not_synced("a")))
}

/// The lowest trade id of `symbol` the key's account holds from the venue (a file row's id is the file's word).
fn lowest_api_trade(c: &Connection, key: &Key, symbol: &str) -> Result<Option<i64>, SyncError> {
    let mut s = c.prepare(&format!("SELECT {} FROM account_transactions a WHERE a.user_id = ?1 AND a.exchange_id = ?2 AND a.entry_type IN (0, 1, 2, 3) AND {} AND NOT {}",
                                   key.scope.row_id("a"), key.scope.rows("a"), filed_sql(c)?))?;
    let mut lowest: Option<i64> = None;
    for tx_id in s.query_map(params![key.user_id, key.exchange_id], |r| r.get::<_, Option<String>>(0))? {
        if let Some((name, id)) = tx_id?.as_deref().and_then(trade_cursor) { if name == symbol { lowest = Some(lowest.map_or(id, |l| l.min(id))); } }
    }
    Ok(lowest)
}

/// Whether the key's account holds a row a file wrote carrying one of `ids`.
fn filed_id(c: &Connection, key: &Key, ids: &[String]) -> Result<bool, SyncError> {
    let ids = serde_json::to_string(ids).map_err(|e| SyncError(e.to_string()))?;
    Ok(c.query_row(&format!("SELECT EXISTS(SELECT 1 FROM account_transactions a WHERE a.user_id = ?1 AND a.exchange_id = ?2 AND {} AND {} AND {} IN (SELECT value FROM json_each(?3)))",
                            key.scope.rows("a"), filed_sql(c)?, key.scope.row_id("a")),
                   params![key.user_id, key.exchange_id, ids], |r| r.get::<_, bool>(0))?)
}

/// Whether the key's account holds a row a file wrote whose base, quote or fee coin is one of `coins`, in any case.
fn filed_on(c: &Connection, key: &Key, coins: &BTreeSet<String>) -> Result<bool, SyncError> {
    let coins = serde_json::to_string(&coins.iter().map(|c| c.to_uppercase()).collect::<Vec<_>>()).map_err(|e| SyncError(e.to_string()))?;
    let set = "(SELECT value FROM json_each(?3))";
    Ok(c.query_row(&format!("SELECT EXISTS(SELECT 1 FROM account_transactions a WHERE a.user_id = ?1 AND a.exchange_id = ?2 AND {} AND {} \
                             AND (UPPER(a.base_currency) IN {set} OR UPPER(a.quote_currency) IN {set} OR UPPER(a.fee_currency) IN {set}))",
                            key.scope.rows("a"), filed_sql(c)?),
                   params![key.user_id, key.exchange_id, coins], |r| r.get::<_, bool>(0))?)
}

/// The newest trade time 2.x's `account_trade_list` returns for one pair, the venue holding `stored` and `read` (by id):
/// the first V2_TRADES from `from` (an incremental sync), else the latest V2_TRADES, which end at the newest.
pub fn v2_trades_seen(stored: &[(i64, DateTime<Utc>)], read: &[(i64, DateTime<Utc>)], from: Option<i64>) -> Option<DateTime<Utc>> {
    let venue: std::collections::BTreeMap<i64, DateTime<Utc>> = stored.iter().chain(read).copied().collect();
    match from {
        // A stored time is 2.x's float read of the venue's milliseconds, at most a microsecond under them.
        Some(from) => venue.values().filter(|at| ms(**at + Duration::microseconds(1)) >= from).take(V2_TRADES).max().copied(),
        None => venue.values().rev().take(V2_TRADES).max().copied(),
    }
}

/// The symbols a run reads, in name order: every pair whose base or quote the account held; on an incremental run only
/// those still trading, or with trades stored (a halted pair can have no new trade).
pub fn candidate_symbols(all: &[(&str, &str, &str, bool)], coins: &HashSet<&str>, stored: &HashSet<&str>, full: bool) -> Vec<String> {
    let mut out: Vec<String> = all.iter().filter(|(name, base, quote, trading)| (coins.contains(base) || coins.contains(quote)) && (full || *trading || stored.contains(name)))
        .map(|(name, ..)| name.to_string()).collect();
    out.sort();
    out
}

/// An order-woken run's symbols (item 3), in name order: 2.x's incremental set (`known`: the pairs with trades stored) and the
/// pairs of the account's bot orders (`orders`, by base and quote), each still trading or with trades stored. Every other
/// pair of a held coin waits for the next wide run (02:00, the button).
pub fn narrow_symbols(all: &[(&str, &str, &str, bool)], known: &HashSet<&str>, orders: &HashSet<(&str, &str)>, stored: &HashSet<&str>) -> Vec<String> {
    let mut out: Vec<String> = all.iter().filter(|(name, base, quote, trading)| (known.contains(name) || orders.contains(&(*base, *quote))) && (*trading || stored.contains(name)))
        .map(|(name, ..)| name.to_string()).collect();
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every answer `symbols` gives, as it gave them before it stopped copying the whole answer: the map, or the error
    /// and whether it is raised, in the same precedence.
    #[test]
    fn the_exchange_information_is_read_and_refused_as_before() {
        let read = |text: &str| symbols(text).map(|m| {
            let mut v: Vec<(String, String, String, bool)> = m.into_iter().map(|(n, s)| (n, s.base, s.quote, s.trading)).collect();
            v.sort();
            v
        });
        let info = ("unreadable exchange information".to_string(), true);
        let list = ("unreadable exchange information symbol".to_string(), true);
        let base = ("unreadable exchange information baseAsset".to_string(), true);
        let sym = |n: &str, b: &str, q: &str, t: bool| (n.to_string(), b.to_string(), q.to_string(), t);
        assert_eq!(read(r#"{"symbols":[{"symbol":"AB","baseAsset":"A","quoteAsset":"B","status":"TRADING"},{"symbol":"CD","baseAsset":"C","quoteAsset":"D"},
                          {"symbol":"AB","baseAsset":"A2","quoteAsset":"B2","status":"BREAK"}],"rateLimits":[{"x":1}]}"#),
                   Ok(vec![sym("AB", "A2", "B2", false), sym("CD", "C", "D", false)]));
        assert_eq!(read("[]"), Err(info.clone()));
        assert_eq!(read(r#"{"timezone":"UTC"}"#), Err(info.clone()));
        assert_eq!(read(r#"{"symbols":{}}"#), Err(list.clone()));
        assert_eq!(read(r#"{"symbols":[{"symbol":"A"},0]}"#), Err(list.clone()));
        assert_eq!(read(r#"{"symbols":[{"symbol":"A"},{"symbol":"B","baseAsset":"B","quoteAsset":"C"}]}"#), Err(base.clone()));
        assert_eq!(read(r#"{"symbols":[0,{"$serde_json::private::RawValue":0}]}"#), Err(info.clone()));
        assert_eq!(read(r#"{"symbols":[{"symbol":"A"},{"$serde_json::private::RawValue":"null"}]}"#), Err(base));
        assert_eq!(read(r#"{"$serde_json::private::RawValue":0,"symbols":[]}"#), Err(info.clone()));
        assert_eq!(read(r#"{"symbols":[],"$serde_json::private::RawValue":0}"#), Ok(vec![]));
        assert_eq!(read(r#"{"symbols":[],"meta":{"$serde_json::private::RawValue":0}}"#), Err(info));
        // Not JSON: the body itself, not raised (page_of).
        assert_eq!(read("<html>"), Err(("<html>".to_string(), false)));
    }

    #[test]
    fn times_are_v2s_float_milliseconds() {
        assert_eq!(sql_time(v2_time_at_ms(1_785_578_400_123).unwrap()), "2026-08-01 10:00:00.122999");
        assert_eq!(sql_time(v2_time_at_ms(1_786_010_400_987).unwrap()), "2026-08-06 10:00:00.986999");
        assert_eq!(sql_time(v2_time_at_ms(1_786_096_800_500).unwrap()), "2026-08-07 10:00:00.500000");
        assert_eq!(sql_time(apply_time("2026-08-10 12:00:00").unwrap()), "2026-08-10 12:00:00");
        assert!(apply_time("2026-08-10T12:00:00Z").is_none());
    }

    #[test]
    fn windows_abut_and_stop_at_the_end() {
        let day = 86_400_000;
        assert_eq!(windows(0, 200 * day, WINDOW_DAYS), vec![(0, 89 * day), (89 * day, 178 * day), (178 * day, 200 * day)]);
        assert!(windows(5, 5, WINDOW_DAYS).is_empty());
        assert_eq!(windows(0, 40 * day, 30), vec![(0, 30 * day), (30 * day, 40 * day)]);
    }

    #[test]
    fn a_stored_trade_id_is_read_from_v2_tx_id() {
        assert_eq!(trade_cursor("BTCUSDT-10-100"), Some(("BTCUSDT".into(), 100)));
        assert_eq!(trade_cursor("ETHBTC-3-7-in"), Some(("ETHBTC".into(), 7)));
        assert_eq!(trade_cursor("ETHBTC-3-7-out"), Some(("ETHBTC".into(), 7)));
        assert_eq!(trade_cursor("0xd1"), None);
        assert_eq!(trade_cursor("fiat-buy-123"), None);
        assert_eq!(trade_cursor("ETHBTC-3-7-x"), None);
    }

    #[test]
    fn v2_trade_page_is_500_from_the_start_or_the_latest_500() {
        let venue_ms = |m: i64| 1_785_000_000_123 + m * 60_000;
        let at = |m: i64| v2_time_at_ms(venue_ms(m)).unwrap();
        let stored: Vec<_> = (0..400).map(|i| (i, at(i))).collect();
        let read: Vec<_> = (400..700).map(|i| (i, at(i))).collect();
        assert_eq!(v2_trades_seen(&stored, &read, Some(venue_ms(10))), Some(at(509)), "500 from the start, stored ones first");
        assert_eq!(v2_trades_seen(&stored, &read, Some(ms(at(699)))), Some(at(699)), "a trade at the start's millisecond is read");
        assert_eq!(v2_trades_seen(&stored, &read, Some(venue_ms(699) + 1)), None);
        assert_eq!(v2_trades_seen(&stored, &read, None), Some(at(699)));
    }

    #[test]
    fn pairs_are_read_by_base_or_quote() {
        let all = [("BTCUSDT", "BTC", "USDT", true), ("SOLUSDT", "SOL", "USDT", true), ("ETHBTC", "ETH", "BTC", true), ("XRPEUR", "XRP", "EUR", true), ("LUNAUSDT", "LUNA", "USDT", false)];
        let coins: HashSet<&str> = ["USDT"].into();
        assert_eq!(candidate_symbols(&all, &coins, &HashSet::new(), false), ["BTCUSDT", "SOLUSDT"], "a coin bought and sold back is still read");
        assert_eq!(candidate_symbols(&all, &coins, &HashSet::new(), true), ["BTCUSDT", "LUNAUSDT", "SOLUSDT"], "a full sync reads halted pairs too");
    }

    #[test]
    fn an_order_woken_run_reads_the_traded_pairs_and_the_bots_pairs_only() {
        let all = [("AUSDT", "A", "USDT", true), ("ABTC", "A", "BTC", true), ("CUSDT", "C", "USDT", true), ("XUSDT", "X", "USDT", true),
                   ("DUSDT", "D", "USDT", false), ("EUSDT", "E", "USDT", false)];
        let known: HashSet<&str> = ["AUSDT", "DUSDT", "GONE"].into();
        let orders: HashSet<(&str, &str)> = [("C", "USDT"), ("E", "USDT")].into();
        let stored: HashSet<&str> = ["DUSDT"].into();
        assert_eq!(narrow_symbols(&all, &known, &orders, &stored), ["AUSDT", "CUSDT", "DUSDT"],
                   "a stored pair and a bot's pair, still trading or with trades stored; never a held coin's other pairs");
    }

    #[test]
    fn a_trade_is_normalized_as_v2_does() {
        let raw = Raw::from_value(serde_json::json!({"id": 7, "orderId": 3, "price": "0.04", "qty": "0.5", "quoteQty": "0.02", "commission": "0.0005", "commissionAsset": "ETH", "time": 1_786_096_800_500_i64, "isBuyer": true}));
        let legs = normalize_trade(&raw, "ETHBTC", "ETH", "BTC").unwrap();
        assert_eq!((legs[0].entry_type, legs[0].tx_id.as_deref(), legs[0].fee_currency.as_deref()), (SWAP_IN, Some("ETHBTC-3-7-in"), Some("ETH")));
        assert_eq!((legs[1].entry_type, legs[1].tx_id.as_deref(), legs[1].fee_amount.is_none()), (SWAP_OUT, Some("ETHBTC-3-7-out"), true));
        let sold = Raw::from_value(serde_json::json!({"id": 9, "orderId": 4, "qty": "1", "quoteQty": "2", "commission": "0.1", "commissionAsset": "BTC", "time": 1, "isBuyer": false}));
        let legs = normalize_trade(&sold, "ETHBTC", "ETH", "BTC").unwrap();
        assert_eq!((legs[0].entry_type, legs[1].entry_type, legs[1].fee_currency.as_deref()), (SWAP_OUT, SWAP_IN, Some("BTC")), "a sale's fee is on the leg it received");
        let fiat = normalize_trade(&sold, "ETHUSDT", "ETH", "USDT").unwrap();
        assert_eq!((fiat.len(), fiat[0].entry_type, fiat[0].tx_id.as_deref()), (1, SELL, Some("ETHUSDT-4-9")));
        let garbage = Raw::from_value(serde_json::json!({"id": 9, "orderId": 4, "qty": "abc", "quoteQty": "2", "commission": "0", "time": 1, "isBuyer": true}));
        assert!(normalize_trade(&garbage, "ETHUSDT", "ETH", "USDT").is_err(), "a garbage quantity is refused, never read as 0");
    }

    #[test]
    fn transfers_hold_the_watermark_while_pending() {
        let mut t = Transfers::default();
        let d = |status: i64, at: i64| Raw::from_value(serde_json::json!({"coin": "BTC", "amount": "1", "status": status, "insertTime": at, "txId": "x"}));
        deposit(&d(1, 3_000), &mut t).unwrap();
        deposit(&d(6, 4_000), &mut t).unwrap();
        deposit(&d(0, 2_000), &mut t).unwrap();
        deposit(&d(8, 1_000), &mut t).unwrap();
        deposit(&d(7, 500), &mut t).unwrap();
        assert_eq!((t.entries.len(), t.pending.map(|p| p.timestamp_millis())), (2, Some(1_000)), "credited deposits stored, pending ones hold");
        let w = |status: i64| Raw::from_value(serde_json::json!({"id": "w", "coin": "BTC", "amount": "1", "status": status, "applyTime": "2026-08-10 12:00:00"}));
        let mut t = Transfers::default();
        for s in [6, 4, 3, 1] { withdrawal(&w(s), &mut t).unwrap(); }
        assert_eq!((t.entries.len(), t.entries[0].tx_id.as_deref(), t.entries[0].fee_amount.is_none(), t.pending.is_some()), (1, Some("w"), true, true));
    }
}
