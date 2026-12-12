//! A Binance read keeps its whole history until the last page, then stores it: what each row costs while it waits, and that
//! what is stored does not depend on where a unit of rows ends. This binary counts every byte Rust allocates.
#![cfg(unix)]
mod common;
use common::seed;
use common::two_accounts::Two;
use deltabadger::store::{self, Paths};
use deltabadger::sync::{self, activities::Raw, binance_ledger::{self, Pacing}};
use deltabadger::venue::http::{HttpRequest, HttpResponse, Transport, TransportError};
use serde_json::{json, Value};
use std::alloc::{GlobalAlloc, Layout};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
const HEAP: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;
fn grew(by: usize) { let now = LIVE.fetch_add(by, Relaxed) + by; PEAK.fetch_max(now, Relaxed); }
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 { let p = unsafe { HEAP.alloc(l) }; if !p.is_null() { grew(l.size()) } p }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 { let p = unsafe { HEAP.alloc_zeroed(l) }; if !p.is_null() { grew(l.size()) } p }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) { LIVE.fetch_sub(l.size(), Relaxed); unsafe { HEAP.dealloc(p, l) } }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = unsafe { HEAP.realloc(p, l, new) };
        if !q.is_null() { if new >= l.size() { grew(new - l.size()) } else { LIVE.fetch_sub(l.size() - new, Relaxed); } }
        q
    }
}
#[global_allocator]
static A: Counting = Counting;

/// Starts a new high-water mark at what is live now.
fn mark() -> usize { let now = LIVE.load(Relaxed); PEAK.store(now, Relaxed); now }

/// Trades and rewards answered since the last `read` began.
static SERVED: AtomicUsize = AtomicUsize::new(0);
/// One test at a time: the bytes counted are the whole process's.
static ALONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Binance with `trades` trades of one pair and `rewards` flexible rewards, all in one window. `stop`: the last source
/// refuses, so the run ends with the whole history in hand and stores nothing.
#[derive(Clone)]
struct Binance { trades: usize, rewards: usize, stop: bool }

/// A second apart, but the trades 99 and 100 (the last of one stored unit, the first of the next): one event, two ids.
fn trade(i: usize) -> Value {
    let second = if i == 100 { 99 } else { i };
    json!({ "symbol": "BTCUSDT", "id": i, "orderId": 100_234 + i, "orderListId": -1, "price": "4.00000100", "qty": "12.00000000", "quoteQty": "48.00001200",
            "commission": "10.10000000", "commissionAsset": "BNB", "time": 1_780_000_000_000_i64 + second as i64 * 60_000, "isBuyer": true, "isMaker": false, "isBestMatch": true })
}

impl Transport for Binance {
    async fn send(&self, req: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let q = |k: &str| req.query.iter().find(|(n, _)| *n == k).map(|(_, v)| v.as_str()).unwrap_or_default();
        let ok = |v: Value| Ok(HttpResponse { status: 200, body: v.to_string() });
        match req.path.as_str() {
            "/api/v3/exchangeInfo" => ok(json!({ "symbols": [{ "symbol": "BTCUSDT", "status": "TRADING", "baseAsset": "BTC", "quoteAsset": "USDT" }] })),
            "/api/v3/account" => ok(json!({ "balances": [{ "asset": "BTC", "free": "1", "locked": "0" }] })),
            "/api/v3/myTrades" => { let from: usize = q("fromId").parse().unwrap(); let rows: Vec<Value> = (from..self.trades.min(from + 1000)).map(trade).collect(); SERVED.fetch_add(rows.len(), Relaxed); ok(rows.into()) }
            "/sapi/v1/simple-earn/locked/history/redemptionRecord" if self.stop => Ok(HttpResponse { status: 400, body: r#"{"code":-1100,"msg":"stop"}"#.into() }),
            "/sapi/v1/simple-earn/flexible/history/rewardsRecord" if q("type") == "REALTIME" && (1_780_000_000_000..1_782_592_000_000).contains(&q("startTime").parse::<i64>().unwrap()) => {
                let (page, start): (usize, i64) = (q("current").parse().unwrap(), q("startTime").parse().unwrap());
                let rows: Vec<Value> = ((page - 1) * 100..(page * 100).min(self.rewards)).map(|i| json!({ "asset": "BTC", "rewards": "0.00000123", "projectId": "BTC001", "type": "REALTIME", "time": start + 60_000 * i as i64 })).collect();
                SERVED.fetch_add(rows.len(), Relaxed);
                ok(json!({ "rows": rows, "total": self.rewards }))
            }
            path if path.starts_with("/sapi/v1/capital/") => ok(json!([])),
            _ => ok(json!({ "rows": [], "list": [], "data": [], "userAssetDribblets": [], "total": 0 })),
        }
    }
}

/// One full read of `venue` by a fresh install's Binance key, over what `seeded` put there; what it held at most, and the install.
async fn read(venue: Binance, seeded: impl FnOnce(&rusqlite::Connection, &Two)) -> (usize, Result<sync::ledger::Outcome, String>, rusqlite::Connection, tempfile::TempDir) {
    let dir = common::baseline_install();
    let o = store::open(&Paths::from_env(&|_| None, dir.path())).unwrap();
    let kraken = Two::kraken(&o.primary, &seed::cipher());
    let binance = Two::venue(&o.primary, &seed::cipher(), &kraken.seeded, "Exchanges::Binance", "Binance");
    seeded(&o.primary, &binance);
    let lock = deltabadger::lease::lock(&Paths::from_env(&|_| None, dir.path()), chrono::Utc::now()).unwrap();
    deltabadger::lease::claim(&lock, &o.primary, &seed::cipher(), "long-history", chrono::Utc::now()).unwrap();
    let db = deltabadger::jobs::Db::new(store::open(&Paths::from_env(&|_| None, dir.path())).unwrap().primary, seed::cipher());
    let (credentials, _) = sync::credentials_with_version(&o.primary, &seed::cipher(), binance.keys[0]).unwrap();
    let clock = deltabadger::engine::FixedClock("2026-12-12T00:00:00Z".parse().unwrap());
    SERVED.store(0, Relaxed);
    let base = mark();
    let out = binance_ledger::sync(&db, venue, binance.keys[0], &credentials, &clock, Pacing::NONE).await.unwrap();
    (PEAK.load(Relaxed).saturating_sub(base), out.map_err(|f| f.error), o.primary, dir)
}

/// What a waiting row may cost: a full history is hundreds of thousands of them. (Held as an `Entry`, a trade took 3,271, a reward 4,622.)
const ROW_BYTES: usize = 1_000;

#[tokio::test(flavor = "current_thread")]
async fn a_long_history_holds_each_row_small() {
    const ROWS: usize = 60_000;
    let _alone = ALONE.lock().await;
    for (trades, rewards) in [(ROWS, 0), (0, ROWS)] {
        // The same run over no rows is what the read costs without them.
        let (empty, ..) = read(Binance { trades: 0, rewards: 0, stop: true }, |_, _| {}).await;
        let (held, out, c, _dir) = read(Binance { trades, rewards, stop: true }, |_, _| {}).await;
        assert!(out.is_err_and(|e| e.contains("stop")), "the read reached its last source");
        assert_eq!(SERVED.load(Relaxed), ROWS, "every row was read");
        assert_eq!(c.query_row("SELECT count(*) FROM account_transactions", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        let row = held.saturating_sub(empty) / ROWS;
        eprintln!("{trades} trades, {rewards} rewards: {row} bytes a row");
        assert!(row <= ROW_BYTES, "{trades} trades, {rewards} rewards: {row} bytes a row (ceiling {ROW_BYTES})");
    }
}

struct Reader(Binance);
impl sync::binance_repair::HistoryReader for Reader {
    async fn read(&self, _: &sync::Key, credentials: &deltabadger::crypto::Credentials, _: Option<&str>, clock: &dyn deltabadger::engine::Clock, cutoff: chrono::DateTime<chrono::Utc>) -> sync::binance_repair::Evidence {
        let venue = deltabadger::venue::binance::BinanceVenue::new(self.0.clone(), deltabadger::venue::binance::URL, &credentials.secret).background();
        sync::binance_repair::fetch(&venue, clock, cutoff, false, Pacing::NONE).await
    }
}

/// The history repair over a history the import has just stored (it runs after it) writes nothing again; over one no import
/// stored it writes it all. Either way it holds each row small, and its time grows with the history, not with its square.
#[tokio::test(flavor = "current_thread")]
async fn the_repair_after_an_import_stays_small_and_linear() {
    use deltabadger::jobs::{Cx, Db, Job, Outcome};
    let _alone = ALONE.lock().await;
    let mut took = vec![];
    for (rewards, first) in [(1_000, true), (4_000, true), (4_500, false)] {
        let venue = Binance { trades: 0, rewards, stop: false };
        let began = std::time::Instant::now();
        let (dir, o, s) = common::install();
        let c = o.primary;
        c.execute("UPDATE exchanges SET type = 'Exchanges::Binance' WHERE id = ?1", [s.exchange_id]).unwrap();
        let lock = deltabadger::lease::lock(&Paths::from_env(&|_| None, dir.path()), chrono::Utc::now()).unwrap();
        deltabadger::lease::claim(&lock, &c, &seed::cipher(), "long-history", chrono::Utc::now()).unwrap();
        let db = || Db::new(rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap(), seed::cipher());
        let (credentials, _) = sync::credentials_with_version(&c, &seed::cipher(), s.api_key_id).unwrap();
        let clock = deltabadger::engine::FixedClock("2026-12-12T00:00:00Z".parse().unwrap());
        if first {
            let out = binance_ledger::sync(&db(), venue.clone(), s.api_key_id, &credentials, &clock, Pacing::NONE).await.unwrap().map_err(|f| f.error);
            assert_eq!(out.unwrap().imported, rewards);
        }
        let imported = began.elapsed();
        let ledger = |c: &rusqlite::Connection| c.query_row("SELECT count(*), coalesce(sum(id), 0) FROM account_transactions", [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))).unwrap();
        let before = ledger(&c);
        let (base, began) = (mark(), std::time::Instant::now());
        let out = sync::binance_repair::HistoryRepair::new(Reader(venue)).run(Cx { db: db(), clock: &clock, wakers: Default::default() }, vec![]).await;
        let (held, repaired) = (PEAK.load(Relaxed).saturating_sub(base), began.elapsed());
        assert_eq!(out, Outcome::Done);
        if first { assert_eq!(ledger(&c), before); } else { assert_eq!(ledger(&c).0, rewards as i64); }
        eprintln!("{rewards} rewards, imported first {first}: import {imported:?}, repair {repaired:?}, {} bytes a row", held / rewards);
        took.push((repaired, held / rewards));
    }
    assert!(took[1].0 < took[0].0 * 8, "four times the rows: {took:?}");
    assert!(took[1].1 < 3_000, "bytes a row, nothing to write: {took:?}");
    // Three slices: one's after-images at a time (all of them at once were 11,000 a row).
    assert!(took[2].1 < 8_000, "bytes a row, all to write: {took:?}");
}

/// Two fills of one event with one id-less copy of it stored (a file's row): one is that row, the other is new, also when
/// a stored unit ends between them.
#[tokio::test(flavor = "current_thread")]
async fn a_unit_ending_between_two_like_fills_counts_the_stored_copy_once() {
    let _alone = ALONE.lock().await;
    let at = chrono::DateTime::from_timestamp_millis(1_780_000_000_000 + 99 * 60_000).unwrap().format("%Y-%m-%d %H:%M:%S").to_string();
    let (_, out, c, _dir) = read(Binance { trades: 150, rewards: 120, stop: false }, |c, b| { b.row(c, 0, 0, "BTC", "12", None, None, &at); }).await;
    let out = out.unwrap();
    let count = |tail: &str| c.query_row(&format!("SELECT count(*) FROM account_transactions WHERE {tail}"), [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!((out.imported, out.duplicates), (149 + 120, 1));
    assert_eq!((count("entry_type = 0"), count("entry_type = 6")), (150, 120));
    // Stored as the venue wrote it.
    let raw: String = c.query_row("SELECT raw_data FROM account_transactions WHERE entry_type = 0 AND json_extract(raw_data, '$.id') = 149", [], |r| r.get(0)).unwrap();
    assert_eq!(raw, trade(149).to_string());
}

/// The text a waiting row is kept as reads back as the same object: exact numbers, escapes, order and repeated keys.
#[test]
fn a_row_kept_as_text_is_the_same_row() {
    let _alone = ALONE.blocking_lock();
    for text in [r#"{"id":123456789012345678901234567890,"a":1.10,"e":1E-9,"n":-0,"z":null,"t":true}"#, r#"{"b":1,"a":"x","b":{"c":2,"c":3}}"#,
                 r#"{"s":"caf\u00e9 \ud83d\ude00 \"q\" \\ \/ \n","":[],"k\"":[1,{"d":"0.00000001"},[]]}"#, "{ \"spaced\" : [ 1 , 2 ] }", "{}"] {
        let raw = Raw::parse(text).unwrap().unwrap();
        let again = Raw::parse(&raw.clone().into_verbatim()).unwrap().unwrap();
        assert_eq!((&again, again.text()), (&raw, raw.text()), "{text}");
    }
}
