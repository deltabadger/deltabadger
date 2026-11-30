//! What a Binance ledger sync holds while it reads the exchange information: Binance's answer lists every symbol it ever
//! had (3,756 in November 2026, about 7 MB), and the sync keeps only each one's name, base, quote and status. This binary
//! counts every byte Rust allocates, so it holds nothing else.
//!
//! The ceiling is today's peak plus a few percent. A change that holds less lowers it.
#![cfg(unix)]
mod common;
use common::seed;
use common::two_accounts::Two;
use deltabadger::store::{self, Paths};
use deltabadger::sync;
use deltabadger::venue::http::{HttpRequest, HttpResponse, Transport, TransportError};
use serde_json::{json, Value};
use std::alloc::{GlobalAlloc, Layout};
use std::cell::RefCell;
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

/// Starts a new high-water mark at what is live now.
fn mark() -> usize { let now = LIVE.load(Relaxed); PEAK.store(now, Relaxed); now }
fn mb(bytes: usize) -> usize { bytes / 1_000_000 }

const SYMBOLS: usize = 3_756;
/// What the sync may hold over what was live before it, in MB.
const CEILING_MB: usize = 38;

/// One symbol as Binance lists it (ETHBTC, November 2026): its fields and filters.
const SYMBOL: &str = r#"{"symbol":"ETHBTC","status":"TRADING","baseAsset":"ETH","baseAssetPrecision":8,"quoteAsset":"BTC","quotePrecision":8,"quoteAssetPrecision":8,"baseCommissionPrecision":8,"quoteCommissionPrecision":8,"orderTypes":["LIMIT","LIMIT_MAKER","MARKET","STOP_LOSS","STOP_LOSS_LIMIT","TAKE_PROFIT","TAKE_PROFIT_LIMIT"],"icebergAllowed":true,"ocoAllowed":true,"otoAllowed":true,"opoAllowed":true,"quoteOrderQtyMarketAllowed":true,"allowTrailingStop":true,"cancelReplaceAllowed":true,"amendAllowed":true,"pegInstructionsAllowed":true,"marketQuoteNotionalLimitAllowed":false,"limitQuoteNotionalLimitAllowed":false,"isSpotTradingAllowed":true,"isMarginTradingAllowed":true,"filters":[{"filterType":"PRICE_FILTER","minPrice":"0.00001000","maxPrice":"922327.00000000","tickSize":"0.00001000"},{"filterType":"LOT_SIZE","minQty":"0.00100000","maxQty":"100000.00000000","stepSize":"0.00100000"},{"filterType":"ICEBERG_PARTS","limit":100},{"filterType":"MARKET_LOT_SIZE","minQty":"0.00000000","maxQty":"494.06454811","stepSize":"0.00000000"},{"filterType":"TRAILING_DELTA","minTrailingAboveDelta":10,"maxTrailingAboveDelta":2000,"minTrailingBelowDelta":10,"maxTrailingBelowDelta":2000},{"filterType":"PERCENT_PRICE_BY_SIDE","bidMultiplierUp":"1.2","bidMultiplierDown":"0.5","askMultiplierUp":"2","askMultiplierDown":"0.8","avgPriceMins":5},{"filterType":"NOTIONAL","minNotional":"0.00010000","applyMinToMarket":true,"maxNotional":"9000000.00000000","applyMaxToMarket":false,"avgPriceMins":5},{"filterType":"MAX_NUM_ORDERS","maxNumOrders":200},{"filterType":"MAX_NUM_ORDER_LISTS","maxNumOrderLists":20},{"filterType":"MAX_NUM_ALGO_ORDERS","maxNumAlgoOrders":5},{"filterType":"MAX_NUM_ORDER_AMENDS","maxNumOrderAmends":10}],"permissions":[],"permissionSets":[],"defaultSelfTradePreventionMode":"EXPIRE_MAKER","allowedSelfTradePreventionModes":["EXPIRE_TAKER","EXPIRE_MAKER","EXPIRE_BOTH","DECREMENT","TRANSFER"]}"#;

/// The exchange information: SYMBOLS symbols, none of whose coins the account holds but the last one's base.
fn exchange_info() -> String {
    let template: Value = serde_json::from_str(SYMBOL).unwrap();
    let symbols: Vec<String> = (0..SYMBOLS).map(|n| {
        let mut s = template.clone();
        let (base, quote) = if n + 1 == SYMBOLS { ("HELD".to_string(), "QLAST".to_string()) } else { (format!("B{n}"), format!("Q{n}")) };
        s["symbol"] = json!(format!("{base}{quote}"));
        (s["baseAsset"], s["quoteAsset"]) = (json!(base), json!(quote));
        s.to_string()
    }).collect();
    format!(r#"{{"timezone":"UTC","serverTime":1796012173282,"rateLimits":[],"exchangeFilters":[],"symbols":[{}]}}"#, symbols.join(","))
}

/// Binance as the sync reads it: the exchange information handed out as one new String per request (as the real
/// transport does), no transfers or balances, and a refusal at the first trade list, which ends the run.
#[derive(Clone)]
struct Binance { info: Rc<String>, trades_asked: Rc<RefCell<Vec<String>>> }

impl Transport for Binance {
    async fn send(&self, req: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let (status, body) = match req.path.as_str() {
            "/api/v3/exchangeInfo" => (200, self.info.as_str().to_string()),
            "/api/v3/account" => (200, r#"{"balances":[]}"#.to_string()),
            "/api/v3/myTrades" => {
                self.trades_asked.borrow_mut().extend(req.query.iter().filter(|(k, _)| *k == "symbol").map(|(_, v)| v.clone()));
                (400, r#"{"code":-1100,"msg":"stop"}"#.to_string())
            }
            _ => (200, "[]".to_string()),
        };
        Ok(HttpResponse { status, body })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn reading_binances_exchange_information_holds_little_more_than_the_answer() {
    let dir = common::baseline_install();
    let o = store::open(&Paths::from_env(&|_| None, dir.path())).unwrap();
    let c = &o.primary;
    let kraken = Two::kraken(c, &seed::cipher());
    let binance = Two::venue(c, &seed::cipher(), &kraken.seeded, "Exchanges::Binance", "Binance");
    // The one coin the account ever held: the last symbol's base.
    binance.row(c, 0, 4, "HELD", "1", Some("d1"), None, "2026-09-01 10:00:00");
    let db = deltabadger::jobs::Db::new(store::open(&Paths::from_env(&|_| None, dir.path())).unwrap().primary, seed::cipher());
    let (credentials, _) = sync::credentials_with_version(c, &seed::cipher(), binance.keys[0]).unwrap();
    let venue = Binance { info: Rc::new(exchange_info()), trades_asked: Rc::default() };
    let clock = deltabadger::engine::FixedClock("2026-11-30T00:00:00Z".parse().unwrap());

    let base = mark();
    let _ = sync::binance_ledger::sync(&db, venue.clone(), binance.keys[0], &credentials, &clock, sync::binance_ledger::Pacing::NONE).await.unwrap();
    let held = PEAK.load(Relaxed).saturating_sub(base);

    // The whole list was read: the one pair of a held coin is its last.
    assert_eq!(*venue.trades_asked.borrow(), ["HELDQLAST"]);
    eprintln!("exchange information {} MB; the sync held {} MB over {} MB", mb(venue.info.len()), mb(held), mb(base));
    assert!(held <= CEILING_MB * 1_000_000, "the sync held {} MB over what was live before it (ceiling {CEILING_MB} MB)", mb(held));
}
