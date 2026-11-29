//! What the tracker walk holds in memory, on a synthetic ledger of a large account's shape: referral income in many
//! coins, a dust conversion of 70 of them into 64 BNB legs (one lot per tranche per in-leg), three swaps of the whole
//! holding, ordinary trades, and full price tables. This binary counts every byte Rust allocates, so it holds nothing else.
//!
//! The ceilings are today's peaks plus a few percent. A change that holds less lowers them.
//!
//! The resident size of the whole run (a release build on jemalloc, as the engine ships):
//! `cargo test --release --test tracker_walk_memory -- --ignored --nocapture`.
#![cfg(unix)]
mod common;
use common::{scripted::ok, seed};
use deltabadger::figures::{budget, dec::Dec};
use deltabadger::jobs::{data_api::{self, DataApi}, market::Feed, Db};
use deltabadger::crypto::Credentials;
use deltabadger::sync::jobs::Connect;
use deltabadger::tracker::jobs::{backfill_run, compute, ledger_run, Allowance, WALK};
use deltabadger::tracker::prices::{self, Fetch, Fetcher, PriceService, Reference, Venue};
use deltabadger::tracker::{fx, jobs, walk};
use deltabadger::venue::alpaca::{AlpacaVenue, Urls};
use deltabadger::venue::http::{HttpRequest, HttpResponse, ScriptedTransport, Transport, TransportError};
use rusqlite::{params, Connection};
use serde_json::json;
use std::alloc::{GlobalAlloc, Layout};
use std::path::Path;
use std::rc::Rc;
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

fn live() -> usize { LIVE.load(Relaxed) }
/// Starts a new high-water mark at what is live now.
fn mark() -> usize { let now = live(); PEAK.store(now, Relaxed); now }
fn peak_over(base: usize) -> usize { PEAK.load(Relaxed).saturating_sub(base) }
fn mb(bytes: usize) -> usize { bytes / 1_000_000 }

const NOW: &str = "2026-09-20T03:00:00Z";
const REFERRALS: usize = 3_600;
const ROWS: usize = 11_000;
const DUSTED: usize = 70;
const KEPT: usize = 20;
const DUSTED_LOTS: usize = 480;
const BNB_LEGS: usize = 64;
const PRICE_DAYS: i64 = 2_500;
const FX_CURRENCIES: usize = 30;
const FX_DAYS: i64 = 2_600;

fn day(n: i64) -> chrono::NaiveDate { chrono::NaiveDate::from_ymd_opt(2019, 1, 1).unwrap() + chrono::Days::new(n as u64) }
/// Eight decimals of no particular value, so quotients run long as real ones do.
fn units(n: u64) -> String { format!("{}.{:08}", n / 100_000_000, n % 100_000_000) }

struct Ledger<'a> { c: &'a Connection, user: i64, exchange: i64, key: i64, rows: usize }
impl Ledger<'_> {
    #[allow(clippy::too_many_arguments)] // one ledger row's columns
    fn row(&mut self, kind: i64, base: &str, amount: &str, quote: Option<(&str, &str)>, group: Option<&str>, at: i64, second: u32) {
        self.rows += 1;
        self.c.prepare_cached("INSERT INTO account_transactions (user_id, exchange_id, api_key_id, entry_type, base_currency, base_amount, quote_currency, quote_amount, \
            group_id, tx_id, transacted_at, raw_data, manual_values, created_at, updated_at) \
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, '{}', '{}', '2026-09-01 00:00:00', '2026-09-01 00:00:00')").unwrap()
            .execute(params![self.user, self.exchange, self.key, kind, base, amount, quote.map(|q| q.0), quote.map(|q| q.1), group,
                             format!("t-{}", self.rows), format!("{} {:02}:{:02}:{:02}", day(at), second / 3600, second / 60 % 60, second % 60)]).unwrap();
    }
}

/// Kinds as stored (`Kind::from_stored`).
const BUY: i64 = 0;
const SELL: i64 = 1;
const SWAP_IN: i64 = 2;
const SWAP_OUT: i64 = 3;
const AIRDROP: i64 = 8;
const OTHER_INCOME: i64 = 11;

fn seed_ledger(dir: &Path, user: i64, key: i64) {
    let c = Connection::open(dir.join("production.sqlite3")).unwrap();
    c.execute_batch("BEGIN").unwrap();
    c.execute("INSERT INTO exchanges (type, name, created_at, updated_at) VALUES ('Exchanges::Binance', 'Binance', '2026-01-01', '2026-01-01')", []).unwrap();
    let exchange = c.last_insert_rowid();
    c.execute("UPDATE api_keys SET exchange_id = ?1 WHERE id = ?2", params![exchange, key]).unwrap();
    let dusted: Vec<String> = (0..DUSTED).map(|i| format!("DU{i:02}")).collect();
    let kept: Vec<String> = (0..KEPT).map(|i| format!("KE{i:02}")).collect();
    let mut l = Ledger { c: &c, user, exchange, key, rows: 0 };
    // Referral income: the coins later dusted hold DUSTED_LOTS lots between them.
    for i in 0..REFERRALS {
        let coin = if i < DUSTED_LOTS { &dusted[i % DUSTED] } else { &kept[i % KEPT] };
        l.row(OTHER_INCOME, coin, &units(1_234_567 + 7_919 * i as u64), None, None, (i % 900) as i64, (i % 86_000) as u32);
    }
    // The dust conversion: every dusted coin out, BNB in.
    let mut dust_out: Vec<u64> = vec![0; DUSTED];
    for i in 0..DUSTED_LOTS { dust_out[i % DUSTED] += 1_234_567 + 7_919 * i as u64; }
    for (coin, amount) in dusted.iter().zip(&dust_out) { l.row(SWAP_OUT, coin, &units(*amount), None, Some("dust"), 950, 43_200); }
    let mut bnb = 0;
    for i in 0..BNB_LEGS {
        let amount = 1_370_011 + 1_301 * i as u64;
        bnb += amount;
        l.row(SWAP_IN, "BNB", &units(amount), None, Some("dust"), 950, 43_200);
    }
    // The whole holding, three swaps on.
    let mut held = ("BNB".to_string(), bnb);
    for (n, next) in ["XA", "XB", "XC"].iter().enumerate() {
        let (group, amount) = (format!("swap-{n}"), held.1 * 3 + 17);
        l.row(SWAP_OUT, &held.0, &units(held.1), None, Some(&group), 1_000 + n as i64, 43_200);
        l.row(SWAP_IN, next, &units(amount), None, Some(&group), 1_000 + n as i64, 43_200);
        held = (next.to_string(), amount);
    }
    // One coin nobody has a price for: what makes a pass ask data-api.
    c.execute("INSERT INTO assets (external_id, symbol, name, category, created_at, updated_at) VALUES ('zzz', 'ZZZ', 'ZZZ', 'Cryptocurrency', '2026-01-01', '2026-01-01')", []).unwrap();
    l.row(AIRDROP, "ZZZ", "1", None, None, 1_100, 0);
    // The rest: buys and sales against a stablecoin.
    let rest = ROWS - l.rows;
    for i in 0..rest {
        let coin = ["BTC", "ETH", "SOL"][i % 3];
        let (kind, amount) = if i % 6 < 3 { (BUY, 2_000_003 + 31 * i as u64) } else { (SELL, 1_000_001 + 13 * i as u64) };
        l.row(kind, coin, &units(amount), Some(("USDT", &units(amount * 37 + 11))), None, 200 + (i % 1_600) as i64, (i % 86_000) as u32);
    }
    let symbols = dusted.iter().chain(&kept).map(String::as_str).chain(["BNB", "BTC", "ETH", "SOL", "XA", "XB", "XC"]);
    let mut price = c.prepare("INSERT INTO historical_prices (asset, currency, date, price) VALUES (?1, 'USD', ?2, ?3)").unwrap();
    for (s, symbol) in symbols.enumerate() {
        for d in 0..PRICE_DAYS { price.execute(params![symbol, day(d).to_string(), units(100_000_000 + (s as u64 * 7_919 + d as u64 * 104_729) % 99_999_989)]).unwrap(); }
    }
    drop(price);
    let mut rate = c.prepare("INSERT INTO fx_rates (currency, date, rate) VALUES (?1, ?2, ?3)").unwrap();
    for f in 0..FX_CURRENCIES {
        for d in 0..FX_DAYS { rate.execute(params![format!("C{f:02}"), day(d).to_string(), units(110_000_000 + (f as u64 * 31 + d as u64 * 53) % 9_973)]).unwrap(); }
    }
    drop(rate);
    c.execute_batch("COMMIT").unwrap();
    // A completed ledger and balance read for the key, so the page cache publishes.
    let at: chrono::DateTime<chrono::Utc> = NOW.parse().unwrap();
    let v = deltabadger::engine::model::credential_version_by_id(&c, key).unwrap().unwrap();
    deltabadger::engine::model::credential_write(&c, &Some(v.clone()), |f| {
        deltabadger::sync::cache::record(f, user, exchange, &v, true, at)?;
        deltabadger::sync::cache::record_ledger(f, key, &v, at)
    }).unwrap();
}

fn install() -> (tempfile::TempDir, i64) {
    let (dir, o, s) = common::install_alpaca();
    drop(o);
    seed_ledger(dir.path(), s.user_id, s.api_key_id);
    (dir, s.user_id)
}

fn open(dir: &Path) -> Db { Db::new(Connection::open(dir.join("production.sqlite3")).unwrap(), seed::cipher()) }

/// data-api with no price for anything, calling `hook` as each request comes in.
#[derive(Clone)]
struct Hooked { inner: ScriptedTransport, hook: Rc<dyn Fn(usize)>, seen: Rc<std::cell::Cell<usize>> }
impl Transport for Hooked {
    async fn send(&self, r: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let n = self.seen.get();
        self.seen.set(n + 1);
        (self.hook)(n);
        self.inner.send(r).await
    }
}
fn data_api_with(hook: impl Fn(usize) + 'static) -> (Hooked, Feed<Hooked>) {
    let inner = ScriptedTransport::from_script(&json!({ "GET /api/v1/historical_prices": [ok(json!({ "prices": [] }))] }));
    let t = Hooked { inner, hook: Rc::new(hook), seen: Rc::new(std::cell::Cell::new(0)) };
    let config = data_api::Config { url: "http://data-api:3000".into(), token: "t".into() };
    (t.clone(), Feed::DataApi(DataApi::new(config, t.clone(), t)))
}

struct NoPrices;
impl Fetcher for NoPrices {
    fn range(&mut self, _: &Fetch, _: &std::collections::HashSet<chrono::NaiveDate>) -> Result<Vec<(chrono::NaiveDate, Dec)>, String> { Ok(vec![]) }
}

/// The most one walk may hold with its inputs, and the job's two passes (the first one's inputs are still held while the
/// second walks): bytes of Rust heap. Measured 237 and 295 MB.
const ONE_PASS_CEILING: usize = 247_000_000;
const TWO_PASS_CEILING: usize = 305_000_000;
/// The located walk's lots after the three swaps: the ledger is only worth measuring while it stays this large.
const LOTS: usize = 25_000;

#[tokio::test(flavor = "current_thread")]
async fn the_walk_of_a_large_ledger_stays_under_its_ceilings() {
    let (dir, user) = install();
    let at: chrono::DateTime<chrono::Utc> = NOW.parse().unwrap();
    let c = Connection::open(dir.path().join("production.sqlite3")).unwrap();

    // What each phase keeps.
    let base = mark();
    let inputs = jobs::load_inputs(&c, user).unwrap();
    let loading = peak_over(base);
    println!("load: inputs {} MB, {} rows", mb(live() - base), inputs.all.len());
    assert_eq!(inputs.rows.len(), ROWS);
    {
        let before = live();
        let fx = fx::FxTable::load(&c).unwrap();
        println!("load:   of which FX rates {} MB ({} rows)", mb(live() - before), FX_CURRENCIES as i64 * FX_DAYS);
        drop(fx);
        let before = live();
        let reference = Reference::load(&c, &Venue::alpaca(&c).unwrap(), &prices::symbols(&inputs.all)).unwrap();
        let stored: i64 = c.query_row("SELECT count(*) FROM historical_prices", [], |r| r.get(0)).unwrap();
        println!("load:   of which reference and prices {} MB ({stored} rows)", mb(live() - before));
        drop(reference);
    }
    let today = at.date_naive();
    let mut none = NoPrices;
    let mut one_pass = 0;
    let (_, used) = budget::scope(WALK, || {
        {
            let before = live();
            let mut ps = PriceService::new(&inputs.reference, &inputs.fx, today, &mut none);
            let rows = walk::enrich(&inputs.rows, &inputs.deposits, &mut ps).unwrap();
            println!("enrich: {} MB", mb(live() - before));
            drop(rows);
        }
        let before = mark();
        let mut ps = PriceService::new(&inputs.reference, &inputs.fx, today, &mut none);
        let w = walk::walk_rows(&inputs.rows, &inputs.deposits, &mut ps).unwrap();
        one_pass = peak_over(base).max(loading);
        println!("walk: holds {} MB, peak {} MB over its inputs, {} MB with them", mb(live() - before), mb(peak_over(before)), mb(one_pass));
        let lots: usize = w.engine.remaining_lots().map(|(_, _, l)| l.len()).sum();
        let coin: usize = w.engine.remaining_lots().filter(|(asset, _, _)| *asset == "XC").map(|(_, _, l)| l.len()).sum();
        println!("walk: {lots} lots ({coin} of the swapped coin), {} disposals", w.engine.disposals.len());
        assert!(coin >= LOTS, "{coin} lots");
        let walk::Walk { rows, engine, global, terms, .. } = w;
        let before = live();
        drop(global);
        println!("walk:   account-wide engine {} MB", mb(before - live()));
        let before = live();
        drop(engine);
        println!("walk:   located engine {} MB", mb(before - live()));
        let before = live();
        drop((rows, terms));
        println!("walk:   rows and terms {} MB", mb(before - live()));
    });
    println!("walk: at most {} MB of decimal digits", mb(used.held as usize * 4));
    drop(inputs);

    // The job, walking twice: a row is stamped during the first pass's fetch.
    let db = open(dir.path());
    let path = dir.path().join("production.sqlite3");
    let (seen, api) = data_api_with(move |n| if n == 0 { stamp_a_row(&path) });
    let before = mark();
    let passes = Passes { at, read: Default::default() };
    let out = compute(&db, Some(&api), None, user, &passes, &mut Allowance::run()).await.unwrap();
    let two_passes = peak_over(before);
    println!("compute, two passes: peak {} MB, keeps {} MB", mb(two_passes), mb(live() - before));
    assert_eq!(passes.read.load(Relaxed), 2, "two passes ({} requests)", seen.inner.requests().len());
    drop(out);

    assert!(one_pass <= ONE_PASS_CEILING, "one pass: {one_pass} bytes");
    assert!(two_passes <= TWO_PASS_CEILING, "two passes: {two_passes} bytes");
}

/// A fixed clock that counts its readings: `compute` reads it once per pass.
struct Passes { at: chrono::DateTime<chrono::Utc>, read: AtomicUsize }
impl deltabadger::engine::Clock for Passes {
    fn now(&self) -> chrono::DateTime<chrono::Utc> { self.read.fetch_add(1, Relaxed); self.at }
}

/// A ledger that moved: the job walks again.
fn stamp_a_row(path: &Path) {
    Connection::open(path).unwrap().execute("UPDATE account_transactions SET updated_at = '2026-09-02 00:00:00' WHERE tx_id = 't-1'", []).unwrap();
}

#[derive(Clone)]
struct NoVenue;
impl Connect for NoVenue {
    type T = ScriptedTransport;
    fn connect(&self, _: &Credentials) -> AlpacaVenue<ScriptedTransport> { AlpacaVenue::new(ScriptedTransport::default(), Urls::for_passphrase(None)) }
}

/// The process's high-water resident size.
fn max_rss() -> usize {
    let mut u: libc::rusage = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) }, 0);
    // Bytes on macOS, KiB elsewhere.
    u.ru_maxrss as usize * if cfg!(target_os = "macos") { 1 } else { 1024 }
}

/// The whole of what the engine does with the ledger: two passes, the snapshot and the page cache, then the backfill.
#[tokio::test(flavor = "current_thread")]
#[ignore = "a measurement, in a release build"]
async fn resident_size_of_the_ledger_run_and_the_backfill() {
    let (dir, user) = install();
    let at: chrono::DateTime<chrono::Utc> = NOW.parse().unwrap();
    let clock = deltabadger::engine::FixedClock(at);
    println!("seeded: max RSS {} MiB", max_rss() >> 20);
    let db = open(dir.path());
    let path = dir.path().join("production.sqlite3");
    let stamped = path.clone();
    let (_, api) = data_api_with(move |n| if n == 0 { stamp_a_row(&stamped) });
    let walked = ledger_run(&db, Some(&api), None, user, &clock, std::sync::Arc::new(move || at), &mut Allowance::run()).await.unwrap();
    let cached: i64 = Connection::open(&path).unwrap().query_row("SELECT count(*) FROM app_configs WHERE key = ?1", [deltabadger::tracker::cache::key(user)], |r| r.get(0)).unwrap();
    assert_eq!(cached, 1, "the page cache published");
    drop(walked);
    println!("ledger run, two passes and publish: max RSS {} MiB", max_rss() >> 20);
    let swept = backfill_run(&db, &NoVenue, Some(&api), None, user, &clock).await.unwrap();
    assert!(swept);
    println!("after the backfill: max RSS {} MiB", max_rss() >> 20);
}
