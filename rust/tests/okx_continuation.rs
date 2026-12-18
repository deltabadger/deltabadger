//! OKX's ledger import (PLAN-okx D10, A6) over a scripted OKX: N-run equivalence and cut replays, `after` paging with a
//! re-read boundary, a saturated millisecond, fees and maker rebates through the tracker's walk, the fill→order link,
//! deposit and withdrawal states, a linked withdrawal, the fills' three-month gap, and the throttle.
//! OKX is a Rust-only venue with no recordings: the row shapes follow OKX's v5 docs (asset/deposit-history,
//! asset/withdrawal-history, trade/fills-history), every number a string and every time a millisecond string.
mod common;
use chrono::{DateTime, Utc};
use deltabadger::crypto::Credentials;
use deltabadger::jobs::Db;
use deltabadger::sync::continuation::{Run, Stopwatch};
use deltabadger::sync::okx_ledger;
use deltabadger::venue::http::{HttpRequest, HttpResponse, Transport, TransportError};
use rusqlite::params;
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

const NOW: &str = "2026-09-20T02:00:00Z";
const DAY: i64 = 86_400_000;

fn now_ms() -> i64 { NOW.parse::<DateTime<Utc>>().unwrap().timestamp_millis() }
fn creds() -> Credentials {
    Credentials { ibkr: None, okx_region: Default::default(), redaction_values: vec![], key: "PKTEST".into(), secret: "paper-secret".into(), passphrase: Some("paper".into()) }
}

fn dep(id: &str, ccy: &str, amt: &str, ts: i64, state: &str) -> Value {
    json!({ "actualDepBlkConfirm": "12", "amt": amt, "areaCodeFrom": "", "ccy": ccy, "chain": format!("{ccy}-Bitcoin"), "depId": id, "from": "",
            "fromWdId": "", "state": state, "to": "bc1qdeposit", "ts": ts.to_string(), "txId": format!("0x{id}") })
}
fn wd(id: &str, ccy: &str, amt: &str, fee: &str, ts: i64, state: &str) -> Value {
    json!({ "chain": format!("{ccy}-Bitcoin"), "areaCodeFrom": "", "clientId": "", "fee": fee, "amt": amt, "txId": format!("0x{id}"), "areaCodeTo": "",
            "ccy": ccy, "from": "", "to": "bc1qelsewhere", "state": state, "nonTradableAsset": false, "ts": ts.to_string(), "wdId": id, "feeCcy": ccy })
}
#[allow(clippy::too_many_arguments)]
fn fill(bill: i64, inst: &str, side: &str, sz: &str, px: &str, fee: &str, fee_ccy: &str, ord: &str, ts: i64) -> Value {
    let quote = inst.split('-').nth(1).unwrap();
    json!({ "side": side, "fillSz": sz, "fillPx": px, "fillPxVol": "", "fillFwdPx": "", "fee": fee, "fillPnl": "0", "ordId": ord, "feeRate": "-0.001",
            "instType": "SPOT", "fillPxUsd": "", "instId": inst, "clOrdId": "", "posSide": "net", "billId": bill.to_string(), "subType": "1",
            "fillMarkVol": "", "tag": "", "fillTime": ts.to_string(), "execType": if fee.starts_with('-') { "T" } else { "M" }, "fillIdxPx": "",
            "tradeId": (bill % 7).to_string(), "fillMarkPx": "", "feeCcy": fee_ccy, "ts": ts.to_string(), "tradeQuoteCcy": quote })
}

/// An OKX key with no watermark: a whole-history import. Its user, its exchange and a second (Binance) exchange.
struct Fx { _dir: tempfile::TempDir, db: Db, key: i64, user: i64, exchange: i64, binance: i64, seeded: common::seed::Seeded }
fn install() -> Fx {
    let (dir, o, s) = common::install_alpaca();
    o.primary.execute("UPDATE exchanges SET type = 'Exchanges::Okx', name = 'OKX' WHERE id = ?1", [s.exchange_id]).unwrap();
    o.primary.execute("INSERT INTO exchanges (type, name, maker_fee, taker_fee, created_at, updated_at) VALUES ('Exchanges::Binance', 'Binance', '0.1', '0.1', '2026-01-01', '2026-01-01')", []).unwrap();
    let binance = o.primary.last_insert_rowid();
    Fx { _dir: dir, key: s.api_key_id, user: s.user_id, exchange: s.exchange_id, binance, seeded: s, db: Db::new(o.primary, common::seed::cipher()) }
}

#[derive(Default)]
struct Account { deposits: Vec<Value>, withdrawals: Vec<Value>, fills: Vec<Value> }

#[derive(Default)]
struct Watch { at: Cell<Duration>, cut: tokio::sync::Notify }
impl Stopwatch for Watch { fn elapsed(&self) -> Duration { self.at.get() } }

/// OKX as its docs describe the three histories: newest first, `after` exclusive (a time for transfers, a billId for fills),
/// at most `limit` rows; fills filtered to [begin, end] and never asked past three months.
#[derive(Clone)]
struct Venue {
    account: Rc<RefCell<Account>>, watch: Rc<Watch>, latency: Duration, log: Rc<RefCell<Vec<String>>>, cut_at: Rc<Cell<Option<usize>>>,
    now: Rc<Cell<i64>>, throttles: Rc<Cell<usize>>,
    /// The fills page answers a success envelope with no `data`.
    no_data: Rc<Cell<bool>>,
}
struct Moving(Rc<Cell<i64>>);
impl deltabadger::engine::Clock for Moving {
    fn now(&self) -> DateTime<Utc> { DateTime::from_timestamp_millis(self.0.get()).unwrap() }
}
fn ms(v: &Value, k: &str) -> i64 { v[k].as_str().unwrap().parse().unwrap() }
impl Transport for Venue {
    async fn send(&self, r: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let n = self.log.borrow().len() + 1;
        self.watch.at.set(self.watch.at.get() + self.latency);
        if self.cut_at.get() == Some(n) { self.watch.cut.notify_one(); }
        self.log.borrow_mut().push(deltabadger::venue::http::request_key(r));
        // Throttled: first as HTTP 429, then as a 200 whose envelope says 50011.
        if self.throttles.get() > 0 {
            self.throttles.set(self.throttles.get() - 1);
            let status = if self.throttles.get() % 2 == 1 { 429 } else { 200 };
            return Ok(HttpResponse { status, body: json!({"code":"50011","msg":"Too Many Requests","data":[]}).to_string() });
        }
        let q = |k: &str| r.query.iter().find(|(name, _)| *name == k).map(|(_, v)| v.parse::<i64>().unwrap());
        let limit = q("limit").unwrap() as usize;
        let account = self.account.borrow();
        let transfers = |rows: &[Value]| -> Vec<Value> {
            let mut rows: Vec<Value> = rows.iter().filter(|d| q("after").is_none_or(|a| ms(d, "ts") < a)).cloned().collect();
            rows.sort_by_key(|d| -ms(d, "ts"));
            rows.into_iter().take(limit).collect()
        };
        if r.path == okx_ledger::FILLS_PATH && self.no_data.get() { return Ok(HttpResponse { status: 200, body: json!({"code":"0","msg":""}).to_string() }); }
        let data = match r.path.as_str() {
            okx_ledger::DEPOSITS_PATH => transfers(&account.deposits),
            okx_ledger::WITHDRAWALS_PATH => transfers(&account.withdrawals),
            okx_ledger::FILLS_PATH => {
                assert_eq!(r.query.iter().find(|(k, _)| *k == "instType").unwrap().1, "SPOT");
                let (begin, end) = (q("begin").unwrap(), q("end").unwrap());
                let sent = DateTime::from_timestamp_millis(self.now.get()).unwrap();
                assert!(begin >= sent.checked_sub_months(chrono::Months::new(3)).unwrap().timestamp_millis(), "fills asked from {begin}, beyond three months");
                let mut rows: Vec<Value> = account.fills.iter().filter(|f| (begin..=end).contains(&ms(f, "ts")) && q("after").is_none_or(|a| ms(f, "billId") < a)).cloned().collect();
                rows.sort_by_key(|f| -ms(f, "billId"));
                rows.into_iter().take(limit).collect()
            }
            other => panic!("unscripted {other}"),
        };
        Ok(HttpResponse { status: 200, body: json!({"code":"0","msg":"","data":data}).to_string() })
    }
}
fn venue(account: Account, latency: Duration) -> Venue {
    Venue { account: Rc::new(RefCell::new(account)), watch: Rc::default(), latency, log: Rc::default(), cut_at: Rc::default(), now: Rc::new(Cell::new(now_ms())), throttles: Rc::default(), no_data: Rc::default() }
}

type Ran = Result<Result<deltabadger::sync::ledger::Outcome, deltabadger::sync::Failure>, deltabadger::sync::SyncError>;

async fn run(fx: &Fx, v: &Venue, deadline: Duration) -> Option<Ran> {
    v.watch.at.set(Duration::ZERO);
    let run = Run { deadline, chain_runs: 1000, stopwatch: &*v.watch };
    let (credentials, clock) = (creds(), Moving(v.now.clone()));
    let out = tokio::select! {
        biased;
        _ = v.watch.cut.notified() => None,
        out = okx_ledger::sync_within(&fx.db, v.clone(), fx.key, &credentials, &clock, &run, Duration::ZERO) => Some(out),
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    out
}
async fn complete(fx: &Fx, v: &Venue) { assert!(run(fx, v, Duration::from_secs(3600)).await.unwrap().unwrap().unwrap().complete); }

/// Runs until the import completes; how many runs it took.
async fn import(fx: &Fx, v: &Venue, deadline: Duration) -> usize {
    for runs in 1..=1000 {
        if let Some(out) = run(fx, v, deadline).await {
            if out.unwrap().unwrap().complete { return runs; }
            assert!(stored(fx).await.1.is_none(), "a checkpoint never advances the watermark");
        }
    }
    panic!("the import never completed");
}

async fn stored(fx: &Fx) -> (Vec<Value>, Option<String>) {
    let key = fx.key;
    fx.db.run(move |c, _| {
        let mut s = c.prepare("SELECT entry_type, base_currency, base_amount, quote_currency, quote_amount, fee_currency, fee_amount, tx_id, transacted_at, raw_data, \
                               transaction_id, linked_transaction_id FROM account_transactions WHERE api_key_id = ?1 ORDER BY id").unwrap();
        let rows = s.query_map([key], |r| Ok(json!([r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, f64>(2)?, r.get::<_, Option<String>>(3)?,
                                                    r.get::<_, Option<f64>>(4)?, r.get::<_, Option<String>>(5)?, r.get::<_, Option<f64>>(6)?, r.get::<_, Option<String>>(7)?,
                                                    r.get::<_, String>(8)?, r.get::<_, String>(9)?, r.get::<_, Option<i64>>(10)?, r.get::<_, Option<i64>>(11)?]))).unwrap()
            .collect::<Result<Vec<_>, _>>().unwrap();
        let watermark: Option<String> = c.query_row("SELECT last_synced_at FROM api_keys WHERE id = ?1", [key], |r| r.get(0)).unwrap();
        Ok((rows, watermark))
    }).await.unwrap()
}
fn row<'a>(rows: &'a [Value], tx: &str) -> &'a Value { rows.iter().find(|r| r[7] == tx).unwrap_or_else(|| panic!("no row {tx}")) }
async fn error(fx: &Fx) -> Option<String> {
    let key = fx.key;
    fx.db.run(move |c, _| Ok(c.query_row("SELECT last_sync_error FROM api_keys WHERE id = ?1", [key], |r| r.get(0)).unwrap())).await.unwrap()
}

/// The tracker's real walk of the user's rows: each coin's quantity and each cash currency's balance at the end.
async fn holdings(fx: &Fx) -> (BTreeMap<String, f64>, BTreeMap<String, f64>) {
    let user = fx.user;
    fx.db.run(move |c, _| {
        use deltabadger::tracker::{fx::FxTable, prices::{NoFetch, PriceService, Reference}, walk};
        let stored = deltabadger::tracker::rows::load(c, user).unwrap();
        let deposits = stored.iter().map(|r| (r.id, r.amount.clone())).collect();
        let (reference, table) = (Reference::default(), FxTable::default());
        let mut none = NoFetch;
        let mut ps = PriceService::new(&reference, &table, chrono::NaiveDate::from_ymd_opt(2026, 9, 20).unwrap(), &mut none);
        let w = walk::walk_rows(&stored, &deposits, &mut ps).unwrap();
        let (mut coins, mut cash) = (BTreeMap::<String, f64>::new(), BTreeMap::<String, f64>::new());
        for r in w.rows.iter().filter(|r| !r.opening) {
            for (s, a) in walk::quantity_moves(r.kind, &r.base, &r.amount, r.fee_currency.as_ref(), r.fee_amount.as_ref(), r.linked, r.transfer_fee.as_ref()).unwrap() {
                if !s.is_cash() { *coins.entry(s.to_string()).or_default() += a.to_f(); }
            }
            for (s, a) in walk::cash_moves(r.kind, &r.base, &r.amount, r.quote.as_ref(), r.quote_amount.as_ref(), r.fee_currency.as_ref(), r.fee_amount.as_ref()).unwrap() {
                *cash.entry(s.to_string()).or_default() += a.to_f();
            }
        }
        Ok((coins, cash))
    }).await.unwrap()
}
fn close(a: f64, b: f64) -> bool { (a - b).abs() < 1e-9 }

/// 250 deposits (eleven of them in one millisecond across the first page's edge), two withdrawals, 230 fills.
fn many() -> Account {
    let n = now_ms();
    let mut deposits: Vec<Value> = (0..250).map(|i| dep(&format!("d{i}"), "USDT", &format!("1.{i:04}"), n - 40 * DAY + i * 60_000, "2")).collect();
    let edge = ms(&deposits[155], "ts");
    for d in &mut deposits[145..156] { d["ts"] = json!(edge.to_string()); }
    let withdrawals = vec![wd("w1", "USDT", "3", "1", n - 5 * DAY, "2"), wd("w2", "USDT", "4", "1", n - 4 * DAY, "2")];
    let fills = (0..230).map(|i| fill(1000 + i, "BTC-USDT", if i % 2 == 0 { "buy" } else { "sell" }, "0.001", "60000", "-0.06", "USDT", &format!("{}", 500 + i), n - 20 * DAY + i * 60_000)).collect();
    Account { deposits, withdrawals, fills }
}

#[tokio::test(flavor = "current_thread")]
async fn an_import_over_many_runs_stores_what_one_run_stores() {
    let one_fx = install();
    let one = venue(many(), Duration::from_millis(1));
    assert_eq!(import(&one_fx, &one, Duration::from_secs(3600)).await, 1, "a short import is one run");
    let (rows, watermark) = stored(&one_fx).await;
    assert_eq!(rows.len(), 250 + 2 + 230, "every deposit across the shared millisecond, once");
    assert!(watermark.is_some());
    let log = one.log.borrow().clone();
    assert_eq!(log.iter().filter(|k| k.contains("deposit-history")).count(), 3, "three pages of deposits");
    assert_eq!(log.iter().filter(|k| k.contains("fills-history")).count(), 3, "three pages of fills, by billId");
    assert!(log.iter().any(|k| k.contains("fills-history") && k.contains("after=1130")), "paged after the last billId: {log:?}");

    // Slow requests admit one page a run: checkpoints between pages and sources.
    let many_fx = install();
    let slow = venue(many(), Duration::from_secs(60));
    assert!(import(&many_fx, &slow, Duration::from_secs(150)).await >= 7);
    assert_eq!(stored(&many_fx).await, (rows.clone(), watermark.clone()), "N runs store one run's rows and watermark");

    // A run cut mid-walk replays from the last checkpoint and stores nothing twice.
    let cut_fx = install();
    let cut = venue(many(), Duration::from_secs(60));
    cut.cut_at.set(Some(1));
    assert!(run(&cut_fx, &cut, Duration::from_secs(150)).await.is_none());
    cut.cut_at.set(Some(3));
    import(&cut_fx, &cut, Duration::from_secs(150)).await;
    assert_eq!(stored(&cut_fx).await, (rows, watermark), "a cut run replays and stores every row once");
}

#[tokio::test(flavor = "current_thread")]
async fn fees_rebates_and_the_link_to_the_bots_order() {
    let fx = install();
    let n = now_ms();
    let seeded = common::seed::Seeded { ..fx.seeded };
    let (exchange, order) = (fx.exchange, fx.db.run(move |c, _| {
        let bot = common::seed::insert_bot(c, &seeded, &common::seed::BotSpec::weekly(500.0, "2026-09-01 10:00:00"));
        c.execute("INSERT INTO transactions (bot_id, exchange_id, external_id, status, created_at, updated_at) VALUES (?1, ?2, 'BTC-USDT-111', 1, 'now', 'now')",
                  params![bot, seeded.exchange_id]).unwrap();
        Ok(c.last_insert_rowid())
    }).await.unwrap());
    assert!(exchange > 0);
    let account = Account {
        deposits: vec![dep("d1", "USDT", "1000", n - 3 * DAY, "2")],
        fills: vec![
            // A taker buy charged in the base; a maker sell paid a rebate in the quote.
            fill(1, "BTC-USDT", "buy", "0.01", "50000", "-0.00001", "BTC", "111", n - 2 * DAY),
            fill(2, "BTC-USDT", "sell", "0.005", "52000", "0.05", "USDT", "222", n - DAY),
        ],
        ..Default::default()
    };
    complete(&fx, &venue(account, Duration::ZERO)).await;
    let rows = stored(&fx).await.0;
    assert_eq!(rows.len(), 4);
    let buy = row(&rows, "fill:1");
    assert_eq!((buy[0].clone(), buy[2].clone(), buy[3].clone(), buy[4].clone(), buy[5].clone(), buy[6].clone()),
               (json!(0), json!(0.01), json!("USDT"), json!(500.0), json!("BTC"), json!(0.00001)));
    assert_eq!(buy[10], json!(order), "the fill links to the bot's order {{instId}}-{{ordId}}");
    assert_eq!(serde_json::from_str::<Value>(buy[9].as_str().unwrap()).unwrap()["order_id"], "BTC-USDT-111");
    let sell = row(&rows, "fill:2");
    assert_eq!((sell[0].clone(), sell[5].clone(), sell[6].clone(), sell[10].clone()), (json!(1), Value::Null, Value::Null, Value::Null), "a rebate is no negative fee");
    let rebate = row(&rows, "rebate:2");
    assert_eq!((rebate[0].clone(), rebate[1].clone(), rebate[2].clone(), rebate[10].clone()), (json!(11), json!("USDT"), json!(0.05), Value::Null));
    assert_eq!(buy[8], json!(deltabadger::sync::sql_time(DateTime::from_timestamp_millis(n - 2 * DAY).unwrap())), "booked at fillTime");

    let (coins, cash) = holdings(&fx).await;
    assert!(close(coins["BTC"], 0.01 - 0.00001 - 0.005), "{coins:?}");
    assert!(close(cash["USDT"], 1000.0 - 500.0 + 260.0 + 0.05), "the quote rebate ends in holdings: {cash:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn transfer_states_book_once_and_a_withdrawal_leaves_its_gross() {
    let fx = install();
    let n = now_ms();
    let account = Account {
        deposits: vec![dep("d1", "BTC", "3", n - 10 * DAY, "1"), dep("d0", "BTC", "9", n - 9 * DAY, "0"),
                       // An xStock converted on arrival: booked as credited.
                       json!({"actualDepBlkConfirm":"2","amt":"10","ccy":"AAPLX","chain":"AAPLX-Solana","depId":"x1","from":"","state":"2","to":"addr","ts":(n - 9 * DAY).to_string(),
                              "txId":"0xx1","xstockShareName":"xAAPL","xstockShareAmount":"10.0266"})],
        withdrawals: vec![wd("w-failed", "BTC", "1", "0.0005", n - 8 * DAY, "-1"), wd("w-canceled", "BTC", "1", "0.0005", n - 8 * DAY + 1, "-2"),
                          wd("w-linked", "BTC", "1", "0.0005", n - 7 * DAY, "2"), wd("w-late", "BTC", "2", "0.001", n - 6 * DAY, "4")],
        ..Default::default()
    };
    // The receiving deposit on another venue: 1 BTC, the fee taken on the way.
    let (user, binance) = (fx.user, fx.binance);
    let received = fx.db.run(move |c, _| {
        c.execute("INSERT INTO account_transactions (user_id, exchange_id, entry_type, base_currency, base_amount, tx_id, transacted_at, raw_data, manual_values, \
                   transfer_link_rejected, created_at, updated_at) VALUES (?1, ?2, 4, 'BTC', 1, 'bn-in', ?3, '{}', '{}', 0, '2026-09-01', '2026-09-01')",
                  params![user, binance, deltabadger::sync::sql_time(DateTime::from_timestamp_millis(n - 7 * DAY + 3_600_000).unwrap())]).unwrap();
        Ok(c.last_insert_rowid())
    }).await.unwrap();
    let v = venue(account, Duration::ZERO);
    complete(&fx, &v).await;
    let rows = stored(&fx).await.0;
    let ids: Vec<&str> = rows.iter().map(|r| r[7].as_str().unwrap()).collect();
    assert_eq!(ids, ["dep:x1", "dep:d1", "wd:w-linked"], "credited and successful deposits, successful withdrawals only");
    assert_eq!((row(&rows, "dep:x1")[1].clone(), row(&rows, "dep:x1")[2].clone()), (json!("xAAPL"), json!(10.0266)));
    let linked = row(&rows, "wd:w-linked");
    assert_eq!((linked[1].clone(), linked[2].clone(), linked[5].clone(), linked[6].clone(), linked[11].clone()),
               (json!("BTC"), json!(1.0005), json!("BTC"), json!(0.0005), json!(received)), "gross out, fee beside it, linked to what arrived");

    // Later: d1 succeeds (1 → 2), d0 is credited, w-late succeeds. Each is booked once.
    {
        let mut a = v.account.borrow_mut();
        a.deposits[0]["state"] = json!("2");
        a.deposits[1]["state"] = json!("1");
        a.withdrawals[3]["state"] = json!("2");
    }
    v.now.set(n + 30 * 3_600_000);
    complete(&fx, &v).await;
    v.now.set(n + 31 * 3_600_000);
    complete(&fx, &v).await;
    let rows = stored(&fx).await.0;
    assert_eq!(rows.iter().filter(|r| r[7] == "dep:d1").count(), 1, "a deposit credited then successful is one entry");
    assert_eq!(rows.len(), 5);
    let late = row(&rows, "wd:w-late");
    assert_eq!((late[2].clone(), late[6].clone(), late[11].clone()), (json!(2.001), json!(0.001), Value::Null));

    // 3 + 9 in; 0.0005 lost to the linked transfer; 2.001 out unlinked.
    let (coins, _) = holdings(&fx).await;
    assert!(close(coins["BTC"], 3.0 + 9.0 - 0.0005 - 2.001), "{coins:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_page_of_one_millisecond_marks_the_source_incomplete_and_keeps_the_watermark() {
    let fx = install();
    let n = now_ms();
    let t = n - 2 * DAY;
    let mut deposits = vec![dep("newer", "BTC", "1", t + 5, "2")];
    deposits.extend((0..105).map(|i| dep(&format!("same{i}"), "BTC", "0.01", t, "2")));
    deposits.push(dep("older", "BTC", "1", t - 5, "2"));
    let v = venue(Account { deposits, withdrawals: vec![wd("w1", "BTC", "0.1", "0.0001", n - DAY, "2")], ..Default::default() }, Duration::ZERO);
    for pass in 0..2 {
        let failure = run(&fx, &v, Duration::from_secs(3600)).await.unwrap().unwrap().unwrap_err();
        assert!(failure.error.contains("more than 100 rows at"), "{}", failure.error);
        let (rows, watermark) = stored(&fx).await;
        assert_eq!(watermark, None, "pass {pass}: the watermark waits for the unread rows");
        assert_eq!(rows.len(), 1 + 100 + 1, "pass {pass}: what could be read, once (the withdrawal source still read)");
        assert!(rows.iter().all(|r| r[7] != "dep:older"));
        assert!(error(&fx).await.is_some_and(|e| e.contains("more than 100 rows")));
    }
    let boundary = format!("after={}", t + 1);
    assert_eq!(v.log.borrow().iter().filter(|k| k.contains("deposit-history") && k.contains(&boundary)).count(), 4, "each sync restarts and stops at the boundary");
}

#[tokio::test(flavor = "current_thread")]
async fn a_watermark_older_than_the_fills_reach_is_a_gap_that_stays_visible() {
    let fx = install();
    let n = now_ms();
    let v = venue(Account { deposits: vec![dep("d1", "BTC", "1", n - 121 * DAY, "2")], ..Default::default() }, Duration::ZERO);
    v.now.set(n - 120 * DAY);
    complete(&fx, &v).await;
    assert_eq!(error(&fx).await, None, "a first import's history is not a known gap");
    let first = stored(&fx).await;
    // Four months later, nothing new: the fills from when the first import read them to three months back went unread.
    v.now.set(n);
    v.log.borrow_mut().clear();
    complete(&fx, &v).await;
    let reach = okx_ledger::reach(DateTime::from_timestamp_millis(n).unwrap());
    assert!(v.log.borrow().iter().any(|k| k.contains("fills-history") && k.contains(&format!("begin={}", reach.timestamp_millis()))));
    let gap = error(&fx).await.expect("the gap is reported");
    let read_until = DateTime::from_timestamp_millis(n - 120 * DAY).unwrap();
    assert_eq!(gap, format!("Trade history gap: the venue can no longer serve trades from {} to {}. Import an account statement for this interval.",
                            deltabadger::sync::sql_time(read_until), deltabadger::sync::sql_time(reach)));
    // A restart with flat holdings a day later: the gap is still reported, unchanged (the day since was read), the rows too.
    v.now.set(n + DAY);
    complete(&fx, &v).await;
    assert_eq!(error(&fx).await, Some(gap));
    assert_eq!(stored(&fx).await.0, first.0);
}

#[tokio::test(flavor = "current_thread")]
async fn a_quiet_account_read_in_time_has_no_gap() {
    let fx = install();
    let n = now_ms();
    // The watermark stays at the one old deposit, four months back, but every sync's fills read reaches the last one's.
    let v = venue(Account { deposits: vec![dep("d1", "BTC", "1", n - 121 * DAY, "2")], ..Default::default() }, Duration::ZERO);
    for days in [120, 60, 0] {
        v.now.set(n - days * DAY);
        complete(&fx, &v).await;
        assert_eq!(error(&fx).await, None, "{days} days back");
    }
    assert!(stored(&fx).await.1.unwrap() < deltabadger::sync::sql_time(okx_ledger::reach(DateTime::from_timestamp_millis(n).unwrap())), "the watermark is older than the reach");
}

#[tokio::test(flavor = "current_thread")]
async fn a_resumed_fills_read_whose_reach_moved_past_unread_fills_records_the_gap() {
    let fx = install();
    let n = now_ms();
    let reach = okx_ledger::reach(DateTime::from_timestamp_millis(n).unwrap()).timestamp_millis();
    let hour = 3_600_000;
    let fills = (0..150).map(|i| fill(1000 + i, "BTC-USDT", "buy", "0.001", "60000", "-0.06", "USDT", "1", reach + hour + i * hour)).collect();
    let v = venue(Account { fills, ..Default::default() }, Duration::from_secs(60));
    // One page a run: deposits, withdrawals, then the newest 100 fills.
    while !v.log.borrow().iter().any(|k| k.contains("fills-history")) {
        assert!(!run(&fx, &v, Duration::from_secs(150)).await.unwrap().unwrap().unwrap().complete);
    }
    // Ten days pass before the next run: the 50 oldest fills fall out of the reach, unread.
    v.now.set(n + 10 * DAY);
    import(&fx, &v, Duration::from_secs(150)).await;
    assert_eq!(stored(&fx).await.0.len(), 100);
    let later = okx_ledger::reach(DateTime::from_timestamp_millis(n + 10 * DAY).unwrap());
    // Only the time below the oldest fill read (fill 50) is a gap: the 100 fills read before the reach moved are covered.
    let read_down_to = DateTime::from_timestamp_millis(reach + hour + 50 * hour).unwrap();
    assert!(later.timestamp_millis() > read_down_to.timestamp_millis());
    assert_eq!(error(&fx).await, Some(format!("Trade history gap: the venue can no longer serve trades from {} to {}. Import an account statement for this interval.",
                                              deltabadger::sync::sql_time(DateTime::from_timestamp_millis(reach).unwrap()), deltabadger::sync::sql_time(read_down_to))));
}

#[tokio::test(flavor = "current_thread")]
async fn an_empty_first_sync_still_dates_the_gap_after_months_offline() {
    let fx = install();
    let n = now_ms();
    let v = venue(Account::default(), Duration::ZERO);
    v.now.set(n - 120 * DAY);
    complete(&fx, &v).await;
    assert_eq!((stored(&fx).await, error(&fx).await), ((vec![], None), None), "nothing to date a watermark by");
    v.now.set(n);
    complete(&fx, &v).await;
    let reach = okx_ledger::reach(DateTime::from_timestamp_millis(n).unwrap());
    assert_eq!(error(&fx).await, Some(format!("Trade history gap: the venue can no longer serve trades from {} to {}. Import an account statement for this interval.",
                                              deltabadger::sync::sql_time(DateTime::from_timestamp_millis(n - 120 * DAY).unwrap()), deltabadger::sync::sql_time(reach))));
}

#[tokio::test(flavor = "current_thread")]
async fn a_fills_page_without_data_keeps_the_watermark() {
    let fx = install();
    let n = now_ms();
    let v = venue(Account { deposits: vec![dep("d1", "BTC", "1", n - 5 * DAY, "2")], ..Default::default() }, Duration::ZERO);
    complete(&fx, &v).await;
    let before = stored(&fx).await;
    v.account.borrow_mut().deposits.push(dep("d2", "BTC", "1", n + 3_600_000, "2"));
    v.account.borrow_mut().fills.push(fill(7, "BTC-USDT", "buy", "0.001", "60000", "-0.06", "USDT", "1", n + 1_800_000));
    v.now.set(n + 2 * 3_600_000);
    v.no_data.set(true);
    let failure = run(&fx, &v, Duration::from_secs(3600)).await.unwrap().unwrap().unwrap_err();
    assert!(failure.error.contains("no data array"), "{}", failure.error);
    assert_eq!(stored(&fx).await.1, before.1, "the recent deposit does not move the watermark past unread fills");
    v.no_data.set(false);
    complete(&fx, &v).await;
    assert!(stored(&fx).await.0.iter().any(|r| r[7] == "fill:7"));
}

#[tokio::test(flavor = "current_thread")]
async fn a_fee_in_no_currency_waits_for_a_readable_answer() {
    let fx = install();
    let n = now_ms();
    let mut nameless = fill(7, "BTC-USDT", "buy", "0.001", "60000", "-0.06", "", "1", n - DAY);
    let v = venue(Account { fills: vec![nameless.clone(), fill(8, "BTC-USDT", "buy", "0.001", "60000", "-0.06", "USDT", "1", n - 2 * DAY)], ..Default::default() }, Duration::ZERO);
    let failure = run(&fx, &v, Duration::from_secs(3600)).await.unwrap().unwrap().unwrap_err();
    assert!(failure.error.contains("OKX fill 7"), "{}", failure.error);
    let (rows, watermark) = stored(&fx).await;
    assert_eq!((rows.iter().map(|r| r[7].clone()).collect::<Vec<_>>(), watermark), (vec![json!("fill:8")], None));
    nameless["feeCcy"] = json!("USDT");
    v.account.borrow_mut().fills[0] = nameless;
    complete(&fx, &v).await;
    let rows = stored(&fx).await.0;
    assert_eq!((row(&rows, "fill:7")[5].clone(), row(&rows, "fill:7")[6].clone()), (json!("USDT"), json!(0.06)), "the corrected answer is booked");
}

#[tokio::test(flavor = "current_thread")]
async fn a_conversion_read_by_halves_waits_until_both_are_readable() {
    let fx = install();
    let n = now_ms();
    let converted = |name: &str, amount: &str| {
        let mut d = dep("x1", "AAPLX", "10", n - DAY, "2");
        d["xstockShareName"] = json!(name);
        d["xstockShareAmount"] = json!(amount);
        d
    };
    let v = venue(Account { deposits: vec![converted("xAAPL", ""), dep("d1", "BTC", "1", n - 2 * DAY, "2")], ..Default::default() }, Duration::ZERO);
    let failure = run(&fx, &v, Duration::from_secs(3600)).await.unwrap().unwrap().unwrap_err();
    assert!(failure.error.contains("OKX deposit x1"), "{}", failure.error);
    let (rows, watermark) = stored(&fx).await;
    assert_eq!((rows.iter().map(|r| r[7].clone()).collect::<Vec<_>>(), watermark), (vec![json!("dep:d1")], None), "not booked in AAPLX; the watermark waits");
    v.account.borrow_mut().deposits[0] = converted("", "10.0266");
    assert!(run(&fx, &v, Duration::from_secs(3600)).await.unwrap().unwrap().is_err(), "a name missing is as unreadable");
    v.account.borrow_mut().deposits[0] = converted("xAAPL", "10.0266");
    complete(&fx, &v).await;
    let rows = stored(&fx).await.0;
    assert_eq!((row(&rows, "dep:x1")[1].clone(), row(&rows, "dep:x1")[2].clone()), (json!("xAAPL"), json!(10.0266)));
    assert_eq!(error(&fx).await, None);
}

#[tokio::test(flavor = "current_thread")]
async fn the_throttle_is_asked_again_and_then_fails() {
    let fx = install();
    let n = now_ms();
    let v = venue(Account { deposits: vec![dep("d1", "BTC", "1", n - DAY, "2")], ..Default::default() }, Duration::ZERO);
    v.throttles.set(okx_ledger::RETRIES + 1);
    let failure = run(&fx, &v, Duration::from_secs(3600)).await.unwrap().unwrap().unwrap_err();
    assert!(failure.error.contains("50011"), "{}", failure.error);
    assert_eq!(v.log.borrow().len(), okx_ledger::RETRIES + 1, "the same page asked {} times", okx_ledger::RETRIES + 1);
    assert!(stored(&fx).await.0.is_empty());
    v.throttles.set(2);
    complete(&fx, &v).await;
    assert_eq!(stored(&fx).await.0.len(), 1, "a 429 and a 50011 envelope, then the page");
}
