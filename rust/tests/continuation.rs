//! A KuCoin ledger import over several runs (plan VB §1.6, slice A1): admission against the deadline, checkpoints,
//! replay after a cut, the stall and chain rules, and a new credential. Every multi-run import must store exactly the
//! rows, and end on exactly the watermark, of the same account imported in one run. 2.x-free: one-run KuCoin imports
//! against 2.x are sync_parity.rs's `kucoin-ledger-` scenarios.
mod common;
use deltabadger::crypto::Credentials;
use deltabadger::engine::{Clock, FixedClock};
use deltabadger::jobs::Db;
use deltabadger::sync::continuation::{Run, Stopwatch, CHAIN_RUNS};
use deltabadger::sync::kucoin_ledger::{self, DEPOSITS_PATH, FILLS_PATH, WITHDRAWALS_PATH};
use deltabadger::sync::ledger::Outcome;
use deltabadger::sync::Failure;
use deltabadger::venue::http::{HttpRequest, HttpResponse, Transport, TransportError};
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

const NOW: &str = "2026-09-20T02:00:00Z";
/// The key's watermark: the import starts 25 hours before it, so the fills are five weekly windows.
const WATERMARK: &str = "2026-08-20T00:00:00Z";
const DAY_MS: i64 = 86_400_000;

fn clock() -> FixedClock { FixedClock(NOW.parse().unwrap()) }
fn creds() -> Credentials { Credentials { ibkr: None, okx_region: Default::default(), redaction_values: vec![], key: "PKTEST".into(), secret: "paper-secret".into(), passphrase: Some("paper".into()) } }
fn start_ms() -> i64 { WATERMARK.parse::<chrono::DateTime<chrono::Utc>>().unwrap().timestamp_millis() - 25 * 3_600_000 }

/// A KuCoin key with a watermark this credential produced.
fn install() -> (tempfile::TempDir, Db, i64) {
    let (dir, o, s) = common::install_alpaca();
    let c = &o.primary;
    c.execute("UPDATE exchanges SET type = 'Exchanges::Kucoin', name = 'KuCoin' WHERE id = ?1", [s.exchange_id]).unwrap();
    c.execute("UPDATE api_keys SET last_synced_at = ?1 WHERE id = ?2", rusqlite::params![deltabadger::sync::sql_time(WATERMARK.parse().unwrap()), s.api_key_id]).unwrap();
    let producer = deltabadger::engine::model::credential_version_by_id(c, s.api_key_id).unwrap().unwrap();
    let tx = c.unchecked_transaction().unwrap();
    deltabadger::sync::cache::record_ledger(&deltabadger::engine::model::check_credential_result(&tx, &Some(producer.clone())).unwrap(), s.api_key_id, &producer, clock().now()).unwrap();
    tx.commit().unwrap();
    (dir, Db::new(o.primary, common::seed::cipher()), s.api_key_id)
}

/// The account: fills spread over the five windows (several pages each), deposits and withdrawals.
fn account() -> Account {
    let t0 = start_ms();
    let fill = |i: i64| json!({ "symbol": "BTC-USDT", "tradeId": format!("t{i}"), "orderId": format!("o{i}"), "side": if i % 3 == 0 { "sell" } else { "buy" },
                                "price": "100", "size": format!("0.{:02}", i % 90 + 1), "funds": format!("{}", i % 90 + 1), "fee": "0.01", "feeCurrency": "USDT",
                                "createdAt": t0 + i * DAY_MS / 3 + 1 });
    let transfer = |i: i64, kind: &str| json!({ "id": format!("{kind}{i}"), "currency": "USDT", "amount": format!("{}", 10 + i), "fee": "0", "createdAt": t0 + i * DAY_MS });
    Account { fills: (0..90).map(fill).collect(), deposits: (0..7).map(|i| transfer(i, "d")).collect(), withdrawals: (0..5).map(|i| transfer(i, "w")).collect() }
}

struct Account { fills: Vec<Value>, deposits: Vec<Value>, withdrawals: Vec<Value> }

type Delay = Box<dyn Fn(usize) -> Duration>;
/// A transfer arriving just before the request of that number: (number, path, row).
type Arrival = (usize, &'static str, Value);
type AfterUnit = Box<dyn Fn(usize)>;

/// The scripted run clock: requests and units advance it as the test says.
#[derive(Default)]
struct Watch { at: Cell<Duration>, units: Cell<usize>, unit_delay: RefCell<Option<Delay>>, cut_at_unit: Cell<Option<usize>>, cut: tokio::sync::Notify,
               /// Called with the unit's number once it has committed (another writer committing between two pages).
               after_unit: RefCell<Option<AfterUnit>> }
impl Stopwatch for Watch {
    fn elapsed(&self) -> Duration { self.at.get() }
    /// A cut as the unit starts lands at its first await: the unit (already on the blocking pool) commits, the run stops.
    fn unit_begun(&self) { if self.cut_at_unit.get() == Some(self.units.get() + 1) { self.cut.notify_one(); } }
    fn unit_done(&self) {
        let n = self.units.get() + 1;
        self.units.set(n);
        if let Some(delay) = self.unit_delay.borrow().as_ref() { self.at.set(self.at.get() + delay(n)); }
        if let Some(after) = self.after_unit.borrow().as_ref() { after(n); }
    }
}

/// KuCoin as the walk reads it: `per_page` items a page, each request `latency` long on the watch, the first `throttled`
/// requests answered 429000.
#[derive(Clone)]
struct Venue { account: Rc<Account>, per_page: usize, watch: Rc<Watch>, latency: Rc<dyn Fn(usize) -> Duration>, throttled: Rc<Cell<usize>>, log: Rc<RefCell<Vec<String>>>,
               /// Every page answered with rows, as its log line.
               served: Rc<RefCell<std::collections::HashSet<String>>>,
               /// Suspend this request after notifying the runner to cut, before any response can reach the store.
               cut_at_request: Rc<Cell<Option<usize>>>,
               /// Transfers committed on the venue after the test began (path, row): served with the account's.
               arrived: Rc<RefCell<Vec<(&'static str, Value)>>>,
               /// Transfers that arrive just before the request of that number (from 0) is answered.
               pending: Rc<RefCell<Vec<Arrival>>> }

impl Transport for Venue {
    async fn send(&self, r: &HttpRequest) -> Result<HttpResponse, TransportError> {
        if let Some(answer) = common::scripted::kucoin_classic_detection(r) { return Ok(answer); }
        let n = self.log.borrow().len();
        self.pending.borrow_mut().retain(|(at, path, row)| if *at <= n { self.arrived.borrow_mut().push((path, row.clone())); false } else { true });
        self.watch.at.set(self.watch.at.get() + (self.latency)(n));
        let q = |k: &str| r.query.iter().find(|(name, _)| *name == k).map(|(_, v)| v.parse::<i64>().unwrap());
        self.log.borrow_mut().push(format!("{} {:?} {:?} {:?}", r.path, q("startAt"), q("endAt"), q("currentPage")));
        if self.cut_at_request.get() == Some(n + 1) {
            self.watch.cut.notify_one();
            // Notification alone cannot interrupt this poll. Keep the answer unavailable until the runner drops us.
            return std::future::pending().await;
        }
        if self.throttled.get() > 0 {
            self.throttled.set(self.throttled.get() - 1);
            return Ok(HttpResponse { status: 429, body: json!({ "code": "429000", "msg": "Too Many Requests" }).to_string() });
        }
        let at = |v: &Value| v["createdAt"].as_i64().unwrap();
        let arrived = self.arrived.borrow();
        let late = |path: &'static str| arrived.iter().filter(move |(p, _)| *p == path).map(|(_, v)| v);
        let mut rows: Vec<&Value> = match r.path.as_str() {
            FILLS_PATH => self.account.fills.iter().filter(|f| at(f) >= q("startAt").unwrap() && at(f) < q("endAt").unwrap()).collect(),
            DEPOSITS_PATH => self.account.deposits.iter().chain(late(DEPOSITS_PATH)).collect(),
            WITHDRAWALS_PATH => self.account.withdrawals.iter().chain(late(WITHDRAWALS_PATH)).collect(),
            other => panic!("unscripted {other}"),
        };
        // Transfers as KuCoin lists them: newest first, within the asked bounds.
        if r.path != FILLS_PATH {
            rows.retain(|d| q("startAt").is_none_or(|s| at(d) >= s) && q("endAt").is_none_or(|e| at(d) < e));
            rows.sort_by_key(|d| std::cmp::Reverse(at(d)));
        }
        let page = q("currentPage").unwrap() as usize;
        let items: Vec<Value> = rows.iter().skip((page - 1) * self.per_page).take(self.per_page).map(|v| {
            let mut v = (*v).clone();
            if r.path != FILLS_PATH && v.get("status").is_none() { v["status"] = json!("SUCCESS"); }
            v
        }).collect();
        if !items.is_empty() { self.served.borrow_mut().insert(self.log.borrow().last().unwrap().clone()); }
        let body = json!({ "code": "200000", "data": { "currentPage": page, "pageSize": 500, "totalNum": rows.len(), "totalPage": rows.len().div_ceil(self.per_page), "items": items } });
        Ok(HttpResponse { status: 200, body: body.to_string() })
    }
}

fn venue(account: &Rc<Account>, per_page: usize, watch: &Rc<Watch>, latency: impl Fn(usize) -> Duration + 'static) -> Venue {
    Venue { account: account.clone(), per_page, watch: watch.clone(), latency: Rc::new(latency), throttled: Rc::new(Cell::new(0)), log: Rc::default(), served: Rc::default(), cut_at_request: Rc::default(), arrived: Rc::default(), pending: Rc::default() }
}

/// Notifying the runner must suspend the request in the same poll: an immediately ready answer can reach a
/// non-cancellable store before a biased select polls its cancellation branch again.
#[test]
fn a_request_cut_never_returns_a_response() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    let watch = Rc::new(Watch::default());
    let v = venue(&Rc::new(account()), 4, &watch, |_| Duration::from_secs(10));
    v.cut_at_request.set(Some(1));
    let request = HttpRequest { method: "GET", base: "https://example.test".into(), path: FILLS_PATH.into(),
        query: vec![("startAt", start_ms().to_string()), ("endAt", (start_ms() + 7 * DAY_MS).to_string()), ("currentPage", "1".into())],
        body: None, not_after: None };
    let mut send = std::pin::pin!(v.send(&request));
    let mut cx = Context::from_waker(Waker::noop());
    let first = send.as_mut().poll(&mut cx);
    assert!(first.is_pending(), "a cut request must not answer in its notifying poll: {first:?}");
    assert!(matches!(std::pin::pin!(watch.cut.notified()).as_mut().poll(&mut cx), Poll::Ready(())));
    assert!(send.as_mut().poll(&mut cx).is_pending(), "the request stays unanswered until dropped");
    assert_eq!(v.log.borrow().len(), 1, "the request was sent once");
    assert!(v.served.borrow().is_empty(), "no page was answered");
}

type Ran = Result<Result<Outcome, Failure>, deltabadger::sync::SyncError>;

/// One run, on its own fresh watch (as each job run starts its own), unless the test cuts it after a number of units.
async fn run(db: &Db, v: &Venue, deadline: Duration, chain: usize) -> Option<Ran> {
    let watch = v.watch.clone();
    watch.at.set(Duration::ZERO);
    watch.units.set(0);
    let run = Run { deadline, chain_runs: chain, stopwatch: &*watch };
    let (key, credentials, clock) = (key_id(db).await, creds(), clock());
    let out = tokio::select! {
        biased;
        _ = watch.cut.notified() => None,
        out = kucoin_ledger::sync_within(db, v.clone(), key, &credentials, &clock, Duration::ZERO, &run) => Some(out),
    };
    // A cut run may leave a unit on the blocking pool: it finishes, as it would in production.
    db.settled().await;
    out
}

async fn key_id(db: &Db) -> i64 { db.run(|c, _| c.query_row("SELECT id FROM api_keys", [], |r| r.get(0)).map_err(|e| e.to_string())).await.unwrap() }

/// What an import leaves: every row as the tracker reads it, and the key's watermark and error.
async fn result(db: &Db) -> (Vec<String>, Option<String>, Option<String>, bool) {
    db.run(|c, _| {
        let mut s = c.prepare("SELECT entry_type, base_currency, base_amount, quote_currency, quote_amount, fee_currency, fee_amount, tx_id, transacted_at, raw_data \
                               FROM account_transactions ORDER BY transacted_at, tx_id").map_err(|e| e.to_string())?;
        let rows = s.query_map([], |r| Ok((0..10).map(|i| format!("{:?}", r.get_ref(i).unwrap())).collect::<Vec<_>>().join("|"))).and_then(|r| r.collect::<Result<Vec<_>, _>>()).map_err(|e| e.to_string())?;
        let (w, e): (Option<String>, Option<String>) = c.query_row("SELECT last_synced_at, last_sync_error FROM api_keys", [], |r| Ok((r.get(0)?, r.get(1)?))).map_err(|e| e.to_string())?;
        let record: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM app_configs WHERE key LIKE 'rust_sync.venue_ledger:%')", [], |r| r.get(0)).map_err(|e| e.to_string())?;
        Ok((rows, w, e, record))
    }).await.unwrap()
}

async fn continuation_record(db: &Db) -> Value {
    let text = db.run(|c, _| c.query_row("SELECT value FROM app_configs WHERE key LIKE 'rust_sync.venue_ledger:%'", [], |r| r.get::<_, String>(0))
        .map_err(|e| e.to_string())).await.unwrap();
    serde_json::from_str(&text).unwrap()
}

/// 385.55 s of reserves (seven tries of 45 s, a 500-row page at the 2.11 s floor, the 60 s finish) leave room for `pages`
/// requests of 10 s each before the next is refused.
fn deadline_for(pages: u64) -> Duration { Duration::from_millis(385_550 + 10_000 * (pages - 1) + 5_000) }
const LONG: Duration = Duration::from_secs(1_000_000);

/// The one-run import every multi-run import must equal.
async fn one_run(per_page: usize) -> (Vec<String>, Option<String>, Option<String>, bool, usize) {
    let (_dir, db, _) = install();
    let (account, watch) = (Rc::new(account()), Rc::new(Watch::default()));
    let v = venue(&account, per_page, &watch, |_| Duration::from_secs(10));
    let out = run(&db, &v, LONG, CHAIN_RUNS).await.unwrap().unwrap().unwrap();
    assert!(out.complete && out.imported == 102, "{out:?}");
    let (rows, w, e, record) = result(&db).await;
    let requests = v.log.borrow().len();
    (rows, w, e, record, requests)
}

#[tokio::test(flavor = "current_thread")]
async fn an_import_stopped_at_every_page_boundary_stores_what_one_run_stores() {
    let (rows, watermark, error, record, requests) = one_run(4).await;
    assert!(!record && error.is_none() && watermark.is_some());
    // Each run reads `pages` pages, so over the sizes every source boundary and every point inside a pager is a stop.
    for pages in [1u64, 2, 3, 5, 8] {
        let (_dir, db, _) = install();
        let (account, watch) = (Rc::new(account()), Rc::new(Watch::default()));
        let v = venue(&account, 4, &watch, |_| Duration::from_secs(10));
        let mut runs = 0;
        loop {
            runs += 1;
            let out = run(&db, &v, deadline_for(pages), usize::MAX).await.unwrap().unwrap().unwrap();
            let (_, w, _, rec) = result(&db).await;
            if out.complete { break; }
            assert!(rec, "an unfinished import keeps its record ({pages} pages a run)");
            assert_eq!(w, Some(deltabadger::sync::sql_time(WATERMARK.parse().unwrap())), "the watermark waits for the end");
            assert!(runs < 100, "the import must end");
        }
        assert_eq!(v.log.borrow().len(), requests, "{pages} pages a run: every page read once, none twice");
        assert_eq!(runs as usize, requests.div_ceil(pages as usize), "{pages} pages a run");
        assert_eq!(result(&db).await, (rows.clone(), watermark.clone(), None, false), "{pages} pages a run: 2.x's single-run rows and watermark");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_slow_answer_and_a_throttle_end_the_run_by_checkpoint() {
    let (rows, watermark, ..) = one_run(4).await;
    // Answers near the transport's whole budget: the first page is always read; the second would not fit.
    let (_dir, db, _) = install();
    let (account, watch) = (Rc::new(account()), Rc::new(Watch::default()));
    let v = venue(&account, 4, &watch, |_| Duration::from_secs(44));
    let out = run(&db, &v, Duration::from_secs(420), CHAIN_RUNS).await.unwrap().unwrap().unwrap();
    assert!(!out.complete);
    let sent = v.log.borrow().len();
    assert_eq!((sent, result(&db).await.3), (1, true), "one page, then the checkpoint");
    // A throttled page asked again (each try 44 s): the retries count against the run, and the run ends with its cursor.
    v.throttled.set(3);
    let before = v.log.borrow().len();
    let out = run(&db, &v, deadline_for(2), CHAIN_RUNS).await.unwrap().unwrap().unwrap();
    assert!(!out.complete);
    assert_eq!(v.log.borrow().len() - before, 4, "three throttled tries and the answer; the next page did not fit");
    while !run(&db, &v, LONG, CHAIN_RUNS).await.unwrap().unwrap().unwrap().complete {}
    assert_eq!(result(&db).await, (rows, watermark, None, false));
}

#[tokio::test(flavor = "current_thread")]
async fn slow_and_growing_commits_stop_the_store_in_time_and_the_next_run_goes_on() {
    let (rows, watermark, ..) = one_run(40).await;
    for (name, delay) in [("slow", Box::new(|_: usize| Duration::from_secs(150)) as Delay),
                          ("growing", Box::new(|n: usize| Duration::from_secs(5 * n as u64 * n as u64)))] {
        let (_dir, db, _) = install();
        let (account, watch) = (Rc::new(account()), Rc::new(Watch::default()));
        let v = venue(&account, 40, &watch, |_| Duration::from_secs(1));
        *watch.unit_delay.borrow_mut() = Some(delay);
        let first = run(&db, &v, Duration::from_secs(700), CHAIN_RUNS).await.unwrap().unwrap().unwrap();
        assert!(!first.complete, "{name}: the store stopped before the deadline");
        assert!(watch.at.get() < Duration::from_secs(700), "{name}: {:?} past the deadline", watch.at.get());
        let mut runs = 1;
        while !run(&db, &v, Duration::from_secs(700), CHAIN_RUNS).await.unwrap().unwrap().unwrap().complete { runs += 1; assert!(runs < 200); }
        assert_eq!(result(&db).await, (rows.clone(), watermark.clone(), None, false), "{name}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn an_expensive_first_page_is_read_and_stored_and_the_second_is_refused() {
    let (_dir, db, _) = install();
    let (account, watch) = (Rc::new(account()), Rc::new(Watch::default()));
    let v = venue(&account, 4, &watch, |n| if n == 0 { Duration::from_secs(5_000) } else { Duration::from_secs(1) });
    let out = run(&db, &v, Duration::from_secs(3_600), CHAIN_RUNS).await.unwrap().unwrap().unwrap();
    assert!(!out.complete && out.imported == 4, "{out:?}");
    let sent = v.log.borrow().len();
    assert_eq!((sent, result(&db).await.3), (1, true), "admitted, checkpointed; the second refused");
}

/// A KuCoin account of deposits only, read whole in one run on a fresh install: the rows every multi-run import of it
/// must equal.
async fn one_run_of(account: &Rc<Account>, per_page: usize) -> Vec<String> {
    let (_dir, db, _) = install();
    let v = venue(account, per_page, &Rc::new(Watch::default()), |_| Duration::from_secs(1));
    assert!(run(&db, &v, LONG, CHAIN_RUNS).await.unwrap().unwrap().unwrap().complete);
    result(&db).await.0
}

/// `n` deposits with ids, and at each of `twins` an identical deposit without an id or a walletTxId.
fn deposits(n: i64, twins: &[usize]) -> Account {
    let t = start_ms() + 2 * DAY_MS;
    let mut deposits: Vec<Value> = (0..n).map(|i| json!({ "id": format!("d{i}"), "currency": "USDT", "amount": format!("{}", 1 + i), "fee": "0", "createdAt": t + i })).collect();
    for at in twins { deposits.insert(*at, json!({ "currency": "USDT", "amount": "777", "fee": "0", "createdAt": t + 500 })); }
    Account { fills: vec![], deposits, withdrawals: vec![] }
}

/// The runner cuts a run at an await while a page's write is on the blocking pool: the page lands whole with its
/// checkpoint (a page is one transaction), the run stops, and the next run goes on from there, storing every row once.
#[tokio::test(flavor = "current_thread")]
async fn a_cut_at_a_pages_write_leaves_it_whole_and_the_next_run_stores_nothing_twice() {
    let account = Rc::new(deposits(150, &[99, 100]));
    let rows = one_run_of(&account, 500).await;
    assert_eq!((rows.len(), rows.iter().filter(|r| r.contains("777")).count()), (152, 2), "every deposit once, the identical pair twice");
    let (_dir, db, _) = install();
    let watch = Rc::new(Watch::default());
    let v = venue(&account, 500, &watch, |_| Duration::from_secs(1));
    watch.cut_at_unit.set(Some(1));
    assert!(run(&db, &v, LONG, CHAIN_RUNS).await.is_none(), "cut at the page's write");
    let (stored, w, _, record) = result(&db).await;
    assert_eq!((stored.len(), w, record), (152, Some(deltabadger::sync::sql_time(WATERMARK.parse().unwrap())), true),
               "the page and its checkpoint landed; the watermark did not move");
    watch.cut_at_unit.set(None);
    assert!(run(&db, &v, LONG, CHAIN_RUNS).await.unwrap().unwrap().unwrap().complete);
    assert_eq!(result(&db).await.0, rows);
}

/// Review repro: an id-less deposit checkpointed on one page, an identical one on the next page written in one go with
/// the rest, and a cut at any write: 301 rows, never 302.
#[tokio::test(flavor = "current_thread")]
async fn identical_idless_rows_on_two_pages_survive_a_cut_at_any_write() {
    let account = Rc::new(deposits(299, &[50, 220]));
    let rows = one_run_of(&account, 200).await;
    assert_eq!(rows.len(), 301);
    for cut in 1..=4 {
        let (_dir, db, _) = install();
        let watch = Rc::new(Watch::default());
        let v = venue(&account, 200, &watch, |_| Duration::from_secs(1));
        watch.cut_at_unit.set(Some(cut));
        let _ = run(&db, &v, LONG, CHAIN_RUNS).await;
        watch.cut_at_unit.set(None);
        while !run(&db, &v, LONG, CHAIN_RUNS).await.unwrap().unwrap().unwrap().complete {}
        assert_eq!(result(&db).await.0, rows, "cut at write {cut}");
    }
    // And over runs of one page each, no cut.
    let (_dir, db, _) = install();
    let v = venue(&account, 200, &Rc::new(Watch::default()), |_| Duration::from_secs(10));
    while !run(&db, &v, deadline_for(1), usize::MAX).await.unwrap().unwrap().unwrap().complete {}
    assert_eq!(result(&db).await.0, rows);
}

/// Review repro: KuCoin lists transfers newest first, so a deposit (or withdrawal) committed on the venue between two
/// runs of an import would push rows already stored onto the next page, and those without an id or a walletTxId would
/// be stored twice. Each historical transfer is stored once, as one run before the new ones arrived stores them.
#[tokio::test(flavor = "current_thread")]
async fn a_transfer_arriving_between_runs_shifts_no_page_of_a_resumed_import() {
    let t = start_ms() + 2 * DAY_MS;
    let idless = |i: i64| json!({ "currency": "USDT", "amount": format!("{}", 100 + i), "fee": "0", "createdAt": t + i * 1000 });
    let account = Rc::new(Account { fills: vec![], deposits: (0..5).map(idless).collect(), withdrawals: (5..10).map(idless).collect() });
    let rows = one_run_of(&account, 2).await;
    assert_eq!(rows.len(), 10);
    let (_dir, db, _) = install();
    let v = venue(&account, 2, &Rc::new(Watch::default()), |_| Duration::from_secs(10));
    let late = clock().now().timestamp_millis() + 3_600_000;
    let sent = |path: &str, page: i64| v.log.borrow().iter().any(|l| l.starts_with(path) && l.ends_with(&format!("Some({page})")));
    let mut runs = 0;
    while !run(&db, &v, deadline_for(1), usize::MAX).await.unwrap().unwrap().unwrap().complete {
        runs += 1;
        for (path, n) in [(DEPOSITS_PATH, 0), (WITHDRAWALS_PATH, 1)] {
            if sent(path, 1) && !sent(path, 2) && !v.arrived.borrow().iter().any(|(p, _)| *p == path) {
                v.arrived.borrow_mut().push((path, json!({ "currency": "USDT", "amount": "5", "fee": "0", "createdAt": late + n })));
            }
        }
    }
    assert!(runs >= 6 && v.arrived.borrow().len() == 2, "{runs} runs, {:?}", v.log.borrow());
    assert!(sent(DEPOSITS_PATH, 3) && sent(WITHDRAWALS_PATH, 3), "both sources read on over later runs");
    assert_eq!(result(&db).await.0, rows);
}

/// The number (from 0) of the first request for `path`'s page `page`.
fn request_of(log: &[String], path: &str, page: i64) -> usize { log.iter().position(|l| l.starts_with(path) && l.ends_with(&format!("Some({page})"))).unwrap() }

/// Review repro: a deposit arriving between two pages of one run shifts the unbounded listing; a later run that
/// bounded the listing at the page it resumed would skip the row the shift pushed past it (six deposits, five stored).
/// Every page after the first is bounded at the first page's newest row, in that run and the next: all six once.
#[tokio::test(flavor = "current_thread")]
async fn a_deposit_arriving_between_pages_of_one_run_skips_no_row_of_the_next() {
    let t = start_ms() + 2 * DAY_MS;
    let account = Rc::new(Account { fills: vec![], withdrawals: vec![],
                                    deposits: (0..6).map(|i| json!({ "id": format!("d{i}"), "currency": "USDT", "amount": format!("{}", 1 + i), "fee": "0", "createdAt": t + i * 1000 })).collect() });
    let reference = venue(&account, 2, &Rc::new(Watch::default()), |_| Duration::from_secs(10));
    let (_d, db, _) = install();
    assert!(run(&db, &reference, LONG, CHAIN_RUNS).await.unwrap().unwrap().unwrap().complete);
    let rows = result(&db).await.0;
    assert_eq!(rows.len(), 6);
    let (first, second) = (request_of(&reference.log.borrow(), DEPOSITS_PATH, 1), request_of(&reference.log.borrow(), DEPOSITS_PATH, 2));
    let (_dir, db, _) = install();
    let v = venue(&account, 2, &Rc::new(Watch::default()), |_| Duration::from_secs(10));
    v.pending.borrow_mut().push((first + 1, DEPOSITS_PATH, json!({ "id": "new", "currency": "USDT", "amount": "5", "fee": "0", "createdAt": clock().now().timestamp_millis() })));
    // The first run reads through the deposits' second page and stops by its deadline; the next ones finish.
    let out = run(&db, &v, deadline_for(second as u64 + 1), usize::MAX).await.unwrap().unwrap().unwrap();
    assert!(!out.complete && v.log.borrow().len() == second + 1, "{:?}", v.log.borrow());
    while !run(&db, &v, LONG, usize::MAX).await.unwrap().unwrap().unwrap().complete {}
    assert_eq!(result(&db).await.0, rows);
    let pin = t + 5 * 1000 + 1;
    assert!(v.log.borrow()[second..].iter().filter(|l| l.starts_with(DEPOSITS_PATH)).all(|l| l.contains(&format!("Some({pin})"))), "pages after the first ask endAt {pin}: {:?}", v.log.borrow());
}

/// A trade imported from a file (no id) at `at`: 0.5 BTC bought.
async fn file_row(db: &Db, at: i64) { db.run(move |c, _| file_rows_as(c, &[(at, 0.5)], true).map_err(|e| e.to_string())).await.unwrap(); }

/// Trades imported from a file (no id), each `(at, BTC bought)`, in one transaction.
fn file_rows(c: &rusqlite::Connection, rows: &[(i64, f64)]) -> rusqlite::Result<()> { file_rows_as(c, rows, false) }
/// `market`: as a KuCoin file states the trade, BTC/USDT at 100 with a 0.01 USDT fee (#1110: the API's equal fill
/// becomes this row); else no quote (no API market's: it stays beside the fills).
fn file_rows_as(c: &rusqlite::Connection, rows: &[(i64, f64)], market: bool) -> rusqlite::Result<()> {
    let tx = c.unchecked_transaction()?;
    for &(at, amount) in rows {
        let at = deltabadger::sync::sql_time(chrono::DateTime::from_timestamp_millis(at).unwrap());
        tx.execute("INSERT INTO account_transactions (user_id, exchange_id, entry_type, base_currency, base_amount, quote_currency, quote_amount, fee_currency, fee_amount, \
                    transacted_at, raw_data, manual_values, transfer_link_rejected, created_at, updated_at) SELECT user_id, exchange_id, 0, 'BTC', ?2, ?3, ?2 * 100 * ?4, ?3, 0.01 * ?4, ?1, '{}', '{}', 0, ?1, ?1 \
                    FROM api_keys", rusqlite::params![at, amount, market.then_some("USDT"), market.then_some(1)])?;
    }
    tx.commit()
}

/// Review repro: a trade imported from a file before the import (no id) matches two fills with distinct ids read in
/// different runs. One store marks the first a duplicate of the file row and stores the second; so must two runs.
#[tokio::test(flavor = "current_thread")]
async fn a_file_row_matching_two_fills_in_different_runs_absorbs_only_the_first() {
    let at = start_ms() + DAY_MS;
    let fill = |id: &str| json!({ "symbol": "BTC-USDT", "tradeId": id, "orderId": "o1", "side": "buy", "price": "100", "size": "0.5", "funds": "50",
                                 "fee": "0.01", "feeCurrency": "USDT", "createdAt": at });
    let account = Rc::new(Account { fills: vec![fill("t1"), fill("t2")], deposits: vec![], withdrawals: vec![] });
    let (_dir, db, _) = install();
    file_row(&db, at).await;
    let v = venue(&account, 1, &Rc::new(Watch::default()), |_| Duration::from_secs(1));
    assert!(run(&db, &v, LONG, CHAIN_RUNS).await.unwrap().unwrap().unwrap().complete);
    let rows = result(&db).await.0;
    assert_eq!(rows.len(), 2, "the file row and the second fill");
    let (_dir, db, _) = install();
    file_row(&db, at).await;
    let v = venue(&account, 1, &Rc::new(Watch::default()), |_| Duration::from_secs(10));
    let mut runs = 0;
    while !run(&db, &v, deadline_for(1), usize::MAX).await.unwrap().unwrap().unwrap().complete { runs += 1; }
    assert!(runs >= 2, "the two fills were read in different runs");
    assert_eq!(result(&db).await.0, rows);
}

/// Review repro: a run that stores one page, slowly, keeps that page's measured cost for the next run's estimate.
#[tokio::test(flavor = "current_thread")]
async fn a_slow_single_write_is_kept_for_the_next_runs_estimate() {
    let (_dir, db, _) = install();
    let (account, watch) = (Rc::new(account()), Rc::new(Watch::default()));
    let v = venue(&account, 4, &watch, |_| Duration::from_secs(10));
    *watch.unit_delay.borrow_mut() = Some(Box::new(|_| Duration::from_secs(150)));
    assert!(!run(&db, &v, deadline_for(1), CHAIN_RUNS).await.unwrap().unwrap().unwrap().complete);
    let units: Value = db.run(|c, _| c.query_row("SELECT value FROM app_configs WHERE key LIKE 'rust_sync.venue_ledger:%'", [], |r| r.get::<_, String>(0))
        .map_err(|e| e.to_string())).await.map(|t| serde_json::from_str::<Value>(&t).unwrap()["units"].clone()).unwrap();
    assert_eq!(units, json!([150_000]));
}

/// Runs cut before their first checkpoint make no progress: after STALLS of them the next run fails at once with a sync
/// error (and wakes nothing), and the run after that reads again from the cursor.
#[tokio::test(flavor = "current_thread")]
async fn runs_that_never_checkpoint_stop_the_chain_and_the_cursor_survives() {
    let (rows, watermark, ..) = one_run(4).await;
    let (_dir, db, _) = install();
    let (account, watch) = (Rc::new(account()), Rc::new(Watch::default()));
    let v = venue(&account, 4, &watch, |_| Duration::from_secs(10));
    assert!(!run(&db, &v, deadline_for(2), CHAIN_RUNS).await.unwrap().unwrap().unwrap().complete);
    // Two runs cut with their first request unanswered (the record counts them as they start).
    let unchanged = result(&db).await;
    let mut expected = continuation_record(&db).await;
    for _ in 0..2 {
        v.cut_at_request.set(Some(v.log.borrow().len() + 1));
        let before = v.log.borrow().len();
        assert!(run(&db, &v, deadline_for(2), CHAIN_RUNS).await.is_none());
        assert_eq!(v.log.borrow().len(), before + 1, "only the unanswered request was sent");
        assert_eq!(watch.units.get(), 0, "no store was reached");
        assert_eq!(result(&db).await, unchanged, "no rows, watermark or error changed after draining the cut run");
        for field in ["runs", "chain", "stalls"] { expected[field] = json!(expected[field].as_u64().unwrap() + 1); }
        assert_eq!(continuation_record(&db).await, expected, "only the run counts change; the checkpoint stays intact");
    }
    v.cut_at_request.set(None);
    let before = v.log.borrow().len();
    let third = run(&db, &v, deadline_for(2), CHAIN_RUNS).await;
    let Some(Ok(Err(failure))) = third else { panic!("a stalled import fails: {third:?}") };
    assert!(failure.error.contains("completed no page") && !failure.raised, "{}", failure.error);
    assert_eq!(v.log.borrow().len(), before, "nothing read");
    let (_, w, e, record) = result(&db).await;
    assert!(record && e.is_some() && w == Some(deltabadger::sync::sql_time(WATERMARK.parse().unwrap())));
    while !run(&db, &v, deadline_for(2), CHAIN_RUNS).await.unwrap().unwrap().unwrap().complete {}
    assert_eq!(result(&db).await, (rows, watermark, None, false), "resumed from the cursor, and the error cleared");
}

/// Force a submitted store to commit AFTER cancellation, using SQLite's write lock rather than scheduler timing.
/// Such a cut has made progress once drained; two of them must not trigger the no-checkpoint stall rule.
#[tokio::test(flavor = "current_thread")]
async fn cut_runs_with_in_flight_checkpoints_do_not_stall() {
    use std::future::Future;
    use std::task::Poll;

    struct HeldStore<'a> { writer: rusqlite::Connection, begun: Cell<bool>, watch: &'a Watch }
    impl Stopwatch for HeldStore<'_> {
        fn elapsed(&self) -> Duration { self.watch.elapsed() }
        fn unit_begun(&self) {
            self.writer.execute_batch("BEGIN IMMEDIATE").unwrap();
            self.begun.set(true);
        }
    }

    let (_dir, db, key) = install();
    let watch = Rc::new(Watch::default());
    let v = venue(&Rc::new(account()), 4, &watch, |_| Duration::from_secs(10));
    assert!(!run(&db, &v, deadline_for(2), CHAIN_RUNS).await.unwrap().unwrap().unwrap().complete);
    let path = db.run(|c, _| Ok(c.path().unwrap().to_string())).await.unwrap();
    let held = HeldStore { writer: rusqlite::Connection::open(path).unwrap(), begun: Cell::new(false), watch: &watch };
    held.writer.busy_timeout(Duration::from_secs(5)).unwrap();
    let (credentials, now) = (creds(), clock());
    for _ in 0..2 {
        let before = continuation_record(&db).await;
        let rows = result(&db).await.0.len();
        watch.at.set(Duration::ZERO);
        held.begun.set(false);
        let bounds = Run { deadline: deadline_for(2), chain_runs: CHAIN_RUNS, stopwatch: &held };
        let mut sync = Box::pin(kucoin_ledger::sync_within(&db, v.clone(), key, &credentials, &now, Duration::ZERO, &bounds));
        std::future::poll_fn(|cx| {
            let out = sync.as_mut().poll(cx);
            assert!(out.is_pending(), "the store cannot finish while its write lock is held: {out:?}");
            if held.begun.get() { Poll::Ready(()) } else { Poll::Pending }
        }).await;
        drop(sync);
        // The run has been counted, but the store is still blocked: cancellation itself cannot reset stalls.
        let counted: String = held.writer.query_row("SELECT value FROM app_configs WHERE key LIKE 'rust_sync.venue_ledger:%'", [], |r| r.get(0)).unwrap();
        let counted: Value = serde_json::from_str(&counted).unwrap();
        assert_eq!(counted["stalls"], json!(1));
        assert_eq!(counted["cursor"], before["cursor"]);
        held.writer.execute_batch("ROLLBACK").unwrap();
        db.settled().await;
        let after = continuation_record(&db).await;
        assert_eq!(result(&db).await.0.len(), rows + 4, "the submitted page commits after its caller was dropped");
        assert_ne!(after["cursor"], before["cursor"]);
        assert_eq!(after["stalls"], json!(0), "the committed checkpoint is progress");
    }
    let third = run(&db, &v, deadline_for(2), CHAIN_RUNS).await;
    let Some(Ok(Ok(out))) = third else { panic!("checkpointed cuts must allow continuation: {third:?}") };
    assert!(!out.complete && out.imported > 0, "{out:?}");
    assert_eq!(continuation_record(&db).await["runs"], json!(4));
}

/// CHAIN_RUNS forced to 2: the second run of a chain records that the import is still running and wakes nothing; the
/// next scheduled sync resumes from the cursor; the import ends with the one-run rows.
#[tokio::test(flavor = "current_thread")]
async fn an_import_over_two_capped_chains_ends_with_the_one_run_rows() {
    let (rows, watermark, ..) = one_run(4).await;
    let (_dir, db, _) = install();
    let (account, watch) = (Rc::new(account()), Rc::new(Watch::default()));
    let v = venue(&account, 4, &watch, |_| Duration::from_secs(10));
    let mut capped = 0;
    loop {
        match run(&db, &v, deadline_for(3), 2).await.unwrap().unwrap() {
            Ok(out) if out.complete => break,
            Ok(_) => {}
            Err(failure) => { assert!(failure.error.contains("still running after"), "{}", failure.error); capped += 1; assert!(result(&db).await.3, "the record stays"); }
        }
        assert!(capped < 50);
    }
    assert!(capped >= 2, "the import spans more than two chains");
    let sent = v.log.borrow().len();
    assert_eq!(sent, one_run(4).await.4, "no page read twice");
    assert_eq!(result(&db).await, (rows, watermark, None, false));
}

/// A new credential mid-import discards the record: the next run walks from the start again (#511).
#[tokio::test(flavor = "current_thread")]
async fn a_credential_replacement_mid_import_starts_the_walk_again() {
    let (rows, ..) = one_run(4).await;
    let (_dir, db, _) = install();
    let (account, watch) = (Rc::new(account()), Rc::new(Watch::default()));
    let v = venue(&account, 4, &watch, |_| Duration::from_secs(10));
    assert!(!run(&db, &v, deadline_for(3), CHAIN_RUNS).await.unwrap().unwrap().unwrap().complete);
    let first = v.log.borrow()[0].clone();
    // The same key text, encrypted again: a new ciphertext, a new credential version.
    db.run(|c, cipher| c.execute("UPDATE api_keys SET secret = ?1", [cipher.encrypt("paper-secret")]).map(|_| ()).map_err(|e| e.to_string())).await.unwrap();
    v.log.borrow_mut().clear();
    assert!(run(&db, &v, LONG, CHAIN_RUNS).await.unwrap().unwrap().unwrap().complete);
    // The old watermark was another credential's: the new import reads the whole history, from KuCoin's first day.
    let from = kucoin_ledger::HISTORY_FROM_MS;
    assert_eq!(v.log.borrow()[0], format!("{FILLS_PATH} Some({from}) Some({}) Some(1)", from + 7 * DAY_MS), "not the old cursor ({first})");
    assert_eq!(result(&db).await.0, rows, "the rows of one import, none twice");
}

/// Review repro: a trade imported from a file between two runs (not one of this import's rows) matches a fill the next
/// run reads. One store over the file row marks the fill a duplicate; the run after the file import must
/// too: the rows this import stored are the ones it wrote, not every newer row.
#[tokio::test(flavor = "current_thread")]
async fn a_file_row_imported_between_runs_absorbs_the_fill_it_matches() {
    let t0 = start_ms() + DAY_MS;
    let later = t0 + 21 * DAY_MS;
    let fill = |id: &str, at: i64| json!({ "symbol": "BTC-USDT", "tradeId": id, "orderId": id, "side": "buy", "price": "100", "size": "0.5", "funds": "50",
                                           "fee": "0.01", "feeCurrency": "USDT", "createdAt": at });
    let account = Rc::new(Account { fills: vec![fill("t1", t0), fill("t2", later)], deposits: vec![], withdrawals: vec![] });
    let (_dir, db, _) = install();
    let v = venue(&account, 1, &Rc::new(Watch::default()), |_| Duration::from_secs(10));
    assert!(!run(&db, &v, deadline_for(1), usize::MAX).await.unwrap().unwrap().unwrap().complete);
    assert_eq!(result(&db).await.0.len(), 1, "the first fill stored");
    file_row(&db, later).await;
    while !run(&db, &v, deadline_for(1), usize::MAX).await.unwrap().unwrap().unwrap().complete {}
    assert_eq!(result(&db).await.0.len(), 2, "the first fill and the file row; the second fill is its duplicate");
}

/// Review repro: a new credential rereads history already stored. Every entry is known by its id, so no identity's
/// count decides anything and the record carries none.
#[tokio::test(flavor = "current_thread")]
async fn a_reread_of_known_history_carries_no_repeat_counts() {
    let (_dir, db, _) = install();
    let (account, watch) = (Rc::new(account()), Rc::new(Watch::default()));
    let v = venue(&account, 4, &watch, |_| Duration::from_secs(10));
    assert!(run(&db, &v, LONG, CHAIN_RUNS).await.unwrap().unwrap().unwrap().complete);
    db.run(|c, cipher| c.execute("UPDATE api_keys SET secret = ?1", [cipher.encrypt("paper-secret")]).map(|_| ()).map_err(|e| e.to_string())).await.unwrap();
    // The new import reads from KuCoin's first day: empty weeks first, then the known rows. Stop part-way through them.
    let mut checked = false;
    while !run(&db, &v, deadline_for(5), usize::MAX).await.unwrap().unwrap().unwrap().complete {
        let record: Value = db.run(|c, _| c.query_row("SELECT value FROM app_configs WHERE key LIKE 'rust_sync.venue_ledger:%'", [], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())).await.map(|t| serde_json::from_str::<Value>(&t).unwrap()).unwrap();
        assert_eq!(record["repeats"], json!([]), "no zero counts recorded");
        checked |= !record["max_seen"].is_null();
    }
    assert!(checked, "a run stopped after rereading known rows");
}

/// Review repro: a trade imported from a file between two runs matches two fills with distinct ids, each read in a run of
/// its own after it. One store marks the first a duplicate of the file row and stores the second: three rows, not two.
#[tokio::test(flavor = "current_thread")]
async fn a_file_row_imported_between_runs_absorbs_only_the_first_of_two_fills() {
    let t0 = start_ms() + DAY_MS;
    let later = t0 + 21 * DAY_MS;
    let fill = |id: &str, at: i64| json!({ "symbol": "BTC-USDT", "tradeId": id, "orderId": id, "side": "buy", "price": "100", "size": "0.5", "funds": "50",
                                           "fee": "0.01", "feeCurrency": "USDT", "createdAt": at });
    let account = Rc::new(Account { fills: vec![fill("t1", t0), fill("t2", later), fill("t3", later)], deposits: vec![], withdrawals: vec![] });
    // One store after the file import: the first run's fill, then everything else in a single run.
    let (_dir, db, _) = install();
    let v = venue(&account, 1, &Rc::new(Watch::default()), |_| Duration::from_secs(10));
    assert!(!run(&db, &v, deadline_for(1), usize::MAX).await.unwrap().unwrap().unwrap().complete);
    file_row(&db, later).await;
    assert!(run(&db, &v, LONG, CHAIN_RUNS).await.unwrap().unwrap().unwrap().complete);
    let rows = result(&db).await.0;
    assert_eq!(rows.len(), 3, "the first fill, the file row and the third fill");
    let (_dir, db, _) = install();
    let v = venue(&account, 1, &Rc::new(Watch::default()), |_| Duration::from_secs(10));
    assert!(!run(&db, &v, deadline_for(1), usize::MAX).await.unwrap().unwrap().unwrap().complete);
    file_row(&db, later).await;
    let mut runs = 0;
    while !run(&db, &v, deadline_for(1), usize::MAX).await.unwrap().unwrap().unwrap().complete { runs += 1; }
    assert!(runs >= 2, "the two later fills were read in different runs");
    assert_eq!(result(&db).await.0, rows);
}

/// An account whose rows repeat: fills sharing an identity (type, amount, instant) under distinct ids, and identical
/// deposits without ids.
fn repeating_account() -> Account {
    let t0 = start_ms() + DAY_MS;
    let fill = |i: usize, at: i64, size: &str| json!({ "symbol": "BTC-USDT", "tradeId": format!("t{i}"), "orderId": format!("o{i}"), "side": "buy", "price": "100",
                                                      "size": size, "funds": "1", "fee": "0.01", "feeCurrency": "USDT", "createdAt": at });
    let plan: [(i64, &str); 14] = [(0, "0.1"), (0, "0.5"), (DAY_MS, "0.2"), (0, "0.5"), (8 * DAY_MS, "0.25"), (8 * DAY_MS, "0.3"), (0, "0.5"),
                                   (8 * DAY_MS, "0.25"), (15 * DAY_MS, "0.4"), (22 * DAY_MS, "0.5"), (22 * DAY_MS, "0.5"), (8 * DAY_MS, "0.25"), (23 * DAY_MS, "0.6"), (0, "0.5")];
    let fills = plan.iter().enumerate().map(|(i, (at, size))| fill(i, t0 + at, size)).collect();
    let mut deposits = deposits(5, &[1, 3]).deposits;
    deposits.push(json!({ "currency": "USDT", "amount": "777", "fee": "0", "createdAt": start_ms() + 2 * DAY_MS + 500 }));
    Account { fills, deposits, withdrawals: vec![] }
}

/// What the file import commits: id-less trades matching some of the fills (two of the triple at t0, one of each pair).
fn file_import() -> Vec<(i64, f64)> {
    let t0 = start_ms() + DAY_MS;
    vec![(t0, 0.5), (t0, 0.5), (t0 + 8 * DAY_MS, 0.25), (t0 + 22 * DAY_MS, 0.5)]
}

/// For random page sizes, run lengths, cuts at a page's write, a file import committed and a deposit arriving on the
/// venue at a random request (between runs or between two pages of one), the import over many runs leaves exactly what
/// one run leaves with the file import committed after the same pages, and the deposit there if it arrived before the
/// deposits' first page was read the last time (the read the import kept).
#[tokio::test(flavor = "current_thread")]
async fn any_split_cut_and_interleaved_file_import_equals_one_run() {
    let account = Rc::new(repeating_account());
    let mut seed: u64 = 0x5eed;
    let mut next = |n: u64| { seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); (seed >> 33) % n };
    for case in 0..16 {
        let per_page = 1 + next(3) as usize;
        let commit_after_run = next(12);
        let arrive_at = next(40) as usize;
        let arrival = json!({ "currency": "USDT", "amount": "5", "fee": "0", "createdAt": clock().now().timestamp_millis() + 3_600_000 });
        // Many runs, each of 1-4 pages, some cut at one of their writes; the file import after a run that was not cut.
        let (_dir, db, _) = install();
        let watch = Rc::new(Watch::default());
        let v = venue(&account, per_page, &watch, |_| Duration::from_secs(10));
        v.pending.borrow_mut().push((arrive_at, DEPOSITS_PATH, arrival.clone()));
        let (mut runs, mut cut_last, mut committed) = (0u64, false, None);
        loop {
            if committed.is_none() && runs >= commit_after_run && !cut_last {
                db.run(|c, _| file_rows(c, &file_import()).map_err(|e| e.to_string())).await.unwrap();
                committed = Some(v.served.borrow().len());
            }
            let pages = 1 + next(4);
            watch.cut_at_unit.set((next(3) == 0).then(|| 1 + next(pages) as usize));
            runs += 1;
            assert!(runs < 200, "case {case}: the import must end");
            match run(&db, &v, deadline_for(pages), usize::MAX).await {
                None => cut_last = true,
                Some(out) => { cut_last = false; if out.unwrap().unwrap().complete { break; } }
            }
        }
        let after_pages = match committed {
            Some(n) => n,
            None => { db.run(|c, _| file_rows(c, &file_import()).map_err(|e| e.to_string())).await.unwrap(); usize::MAX }
        };
        let many = result(&db).await;
        let last_first_page = v.log.borrow().iter().rposition(|l| l.starts_with(DEPOSITS_PATH) && l.ends_with("Some(1)")).unwrap();
        let one_run_sees_it = arrive_at <= last_first_page;
        // One run, the file import committed by another connection once that many pages with rows have been stored.
        let (_dir, db, _) = install();
        let path: String = db.run(|c, _| Ok(c.path().unwrap().to_string())).await.unwrap();
        if after_pages == 0 { db.run(|c, _| file_rows(c, &file_import()).map_err(|e| e.to_string())).await.unwrap(); }
        let watch = Rc::new(Watch::default());
        *watch.after_unit.borrow_mut() = Some(Box::new(move |n| if n == after_pages {
            let c = rusqlite::Connection::open(&path).unwrap();
            c.busy_timeout(Duration::from_secs(5)).unwrap();
            file_rows(&c, &file_import()).unwrap();
        }));
        let v = venue(&account, per_page, &watch, |_| Duration::from_secs(10));
        if one_run_sees_it { v.arrived.borrow_mut().push((DEPOSITS_PATH, arrival.clone())); }
        assert!(run(&db, &v, LONG, CHAIN_RUNS).await.unwrap().unwrap().unwrap().complete);
        if after_pages > v.served.borrow().len() {
            db.run(|c, _| file_rows(c, &file_import()).map_err(|e| e.to_string())).await.unwrap();
        }
        assert_eq!(many, result(&db).await, "case {case}: {per_page} a page, file import after {after_pages} pages, deposit before request {arrive_at} (one run sees it: {one_run_sees_it}), {runs} runs");
    }
}
