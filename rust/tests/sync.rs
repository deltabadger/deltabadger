//! The tracker's syncs on a baseline install: the write rule beside a trading engine, the jobs' contract with the
//! scheduler, the live-key refusal, and the hand-run command's lock. (Row-for-row agreement with 2.x: sync_parity.rs.)
//! Wall-clock timing tests here are `#[ignore = "timing: nightly"]`, out of the PR gate; the nightly workflow runs them.
//! By hand: `cargo nextest run --profile timing --run-ignored only` (rust/.config/nextest.toml lists them).
mod common;
use common::seed::{self, BotSpec, Seeded};
use deltabadger::crypto::Credentials;
use deltabadger::engine::{Clock, FixedClock};
use deltabadger::sync::balances::{self, NoPrices, ScriptedPrices};
use deltabadger::engine::events::EngineEvent;
use deltabadger::jobs::data_api::{PriceFuture, PriceSource};
use deltabadger::jobs::schedule::{Jitter, Schedule};
use deltabadger::jobs::{Cx, Db, Job, Outcome, Retry, Wake, DEADLINE};
use deltabadger::sync::WRITE_GAP;
use deltabadger::sync::jobs::{self, BalanceSync, Connect, LedgerSync};
use deltabadger::sync::{self, ledger, SyncError, GUARD_REFUSED};
use deltabadger::venue::alpaca::{AlpacaVenue, Urls};
use deltabadger::venue::http::{HttpRequest, HttpResponse, ScriptedTransport, Transport, TransportError};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::Arc;

const ACTIVITIES: &str = "GET /v2/account/activities";
const NOW: &str = "2026-09-20T02:00:00Z";

fn clock() -> FixedClock { FixedClock(NOW.parse().unwrap()) }
fn paper() -> Credentials { Credentials { ibkr: None, okx_region: Default::default(), redaction_values:vec![], key: "PKTEST".into(), secret: "paper-secret".into(), passphrase: Some("paper".into()) } }
fn ok(body: Value) -> Value { json!({ "status": 200, "body": body }) }
fn interest(id: &str, date: &str) -> Value { json!({ "id": id, "activity_type": "INT", "net_amount": "0.07", "date": date }) }
fn split(id: &str, qty: &str) -> Value { json!({ "id": id, "activity_type": "SPLIT", "symbol": "AAPL", "asset_class": "us_equity", "qty": qty, "date": "2026-09-15" }) }

/// The seed's ids, copyable into the blocking closures.
#[derive(Clone, Copy)]
struct Ids { user_id: i64, exchange_id: i64, btc: i64, quote: i64, ticker_id: i64, api_key_id: i64 }
impl Ids {
    fn seeded(self) -> Seeded { Seeded { user_id: self.user_id, exchange_id: self.exchange_id, btc: self.btc, quote: self.quote, ticker_id: self.ticker_id, api_key_id: self.api_key_id } }
}

/// The Alpaca seed, plus what the syncs read beyond it: a stock, and the venue's asset list.
fn install() -> (tempfile::TempDir, Db, Ids) {
    let (dir, o, s) = common::install_alpaca();
    let c = &o.primary;
    // This fixture names one known account, including its simulated 2.x handbacks.
    let producer=deltabadger::engine::model::credential_version_by_id(c,s.api_key_id).unwrap().unwrap();
    { let tx=c.unchecked_transaction().unwrap(); sync::cache::record_ledger(&deltabadger::engine::model::check_credential_result(&tx,&Some(producer.clone())).unwrap(),s.api_key_id,&producer,clock().now()).unwrap(); tx.commit().unwrap(); }
    c.execute("INSERT INTO assets (external_id, symbol, name, category, created_at, updated_at) VALUES ('AAPL.US', 'AAPL', 'Apple', 'Stock', '2026-01-01', '2026-01-01')", []).unwrap();
    let aapl = c.last_insert_rowid();
    c.execute("INSERT INTO tickers (exchange_id, ticker, base, quote, base_asset_id, quote_asset_id, base_decimals, quote_decimals, price_decimals, minimum_base_size, \
               minimum_quote_size, trading_enabled, available, created_at, updated_at) VALUES (?1, 'AAPL', 'AAPL', 'USD', ?2, ?3, 9, 2, 2, '0.000000001', '1', 1, 1, '2026-01-01', '2026-01-01')",
              rusqlite::params![s.exchange_id, aapl, s.quote]).unwrap();
    // The engine's seed lists BTC and USD for its staleness stamp; this venue lists USD, BTC and AAPL, in that order.
    c.execute("DELETE FROM exchange_assets WHERE exchange_id = ?1", [s.exchange_id]).unwrap();
    for asset in [s.quote, s.btc, aapl] {
        c.execute("INSERT INTO exchange_assets (asset_id, exchange_id, available, created_at, updated_at) VALUES (?1, ?2, 1, '2026-01-01', '2026-01-01')", [asset, s.exchange_id]).unwrap();
    }
    let ids = Ids { user_id: s.user_id, exchange_id: s.exchange_id, btc: s.btc, quote: s.quote, ticker_id: s.ticker_id, api_key_id: s.api_key_id };
    (dir, Db::new(o.primary, seed::cipher()), ids)
}

fn venue(script: Value) -> (ScriptedTransport, AlpacaVenue<ScriptedTransport>) {
    let t = ScriptedTransport::from_script(&script);
    (t.clone(), AlpacaVenue::new(t, Urls::for_passphrase(None)))
}

async fn one<T: rusqlite::types::FromSql + Send + 'static>(db: &Db, sql: &'static str) -> T {
    db.run(move |c, _| c.query_row(sql, [], |r| r.get(0)).map_err(|e| e.to_string())).await.unwrap()
}

/// A second connection, as the engine's: can it take the write lock right now?
fn write_lock_is_free(dir: &Path) -> bool {
    let c = Connection::open(dir.join("production.sqlite3")).unwrap();
    c.busy_timeout(std::time::Duration::ZERO).unwrap();
    c.execute_batch("BEGIN IMMEDIATE; ROLLBACK").is_ok()
}

/// Asks, at every request, whether another writer could take the lock; answers from the script.
#[derive(Clone)]
struct Probing { inner: ScriptedTransport, dir: PathBuf, free: Rc<RefCell<Vec<bool>>> }
impl Transport for Probing {
    async fn send(&self, r: &HttpRequest) -> Result<HttpResponse, TransportError> {
        self.free.borrow_mut().push(write_lock_is_free(&self.dir));
        self.inner.send(r).await
    }
}

struct ProbingPrices { inner: ScriptedPrices, dir: PathBuf, free: Rc<RefCell<Vec<bool>>> }
impl PriceSource for ProbingPrices {
    fn prices<'a>(&'a self, ids: &'a [String], currency: &'a str) -> PriceFuture<'a> {
        self.free.borrow_mut().push(write_lock_is_free(&self.dir));
        self.inner.prices(ids, currency)
    }
}

fn balances_script() -> Value {
    json!({ "GET /v2/account": [ok(json!({ "cash": "100.5" }))],
            "GET /v2/positions": [ok(json!([{ "symbol": "AAPL", "asset_class": "us_equity", "qty": "2", "qty_available": "2" }, { "symbol": "BTCUSD", "asset_class": "crypto", "qty": "0.5", "qty_available": "0.5" }]))],
            "GET /v2/stocks/snapshots": [ok(json!({ "AAPL": { "latestTrade": { "p": 227.52 } } }))] })
}

#[tokio::test(flavor = "current_thread")]
async fn no_write_lock_is_held_while_a_request_is_in_flight() {
    let (dir, db, s) = install();
    let free = Rc::new(RefCell::new(vec![]));
    let pages = json!({ ACTIVITIES: [ok(Value::Array((0..100).map(|i| interest(&format!("i{i:03}"), "2026-09-01")).collect())), ok(json!([interest("last", "2026-09-02")]))] });
    let probing = Probing { inner: ScriptedTransport::from_script(&pages), dir: dir.path().into(), free: free.clone() };
    let out = ledger::sync(&db, &AlpacaVenue::new(probing, Urls::for_passphrase(None)), s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    assert_eq!((out.imported, free.borrow().clone()), (101, vec![true, true]), "two pages, the lock free at each request");

    let probing = Probing { inner: ScriptedTransport::from_script(&balances_script()), dir: dir.path().into(), free: free.clone() };
    let prices = ProbingPrices { inner: ScriptedPrices::from_script(&json!({ "GET /api/v1/prices": [ok(json!({ "data": { "bitcoin": { "usd": 64000.5 } } }))] })), dir: dir.path().into(), free: free.clone() };
    let summary = balances::sync(&db, &AlpacaVenue::new(probing, Urls::for_passphrase(None)), &prices, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    assert_eq!((summary.synced, summary.priced_fresh, summary.pricing_error), (3, 3, None));
    assert_eq!(free.borrow().len(), 6, "account, positions, snapshots, prices");
    assert!(free.borrow().iter().all(|f| *f), "the write lock was held across a request: {:?}", free.borrow());
    assert!(write_lock_is_free(dir.path()), "and nothing is left open after a sync");
}

#[tokio::test(flavor = "current_thread")]
async fn another_writer_holding_the_database_delays_a_sync_but_never_fails_it() {
    let (dir, db, s) = install();
    let path = dir.path().join("production.sqlite3");
    let (held_tx, held) = std::sync::mpsc::channel();
    let engine = std::thread::spawn(move || {
        let c = Connection::open(path).unwrap();
        c.execute_batch("BEGIN IMMEDIATE").unwrap();
        held_tx.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(400));
        c.execute_batch("COMMIT").unwrap();
    });
    held.recv().unwrap();
    let started = std::time::Instant::now();
    let (_, v) = venue(json!({ ACTIVITIES: [ok(json!([interest("i1", "2026-09-01")]))] }));
    let out = ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    engine.join().unwrap();
    assert_eq!(out.imported, 1);
    assert!(started.elapsed() >= std::time::Duration::from_millis(300), "the store waited for the other writer");
}

/// A working bot with a placement intent in hand (as `engine::placement` writes one) and one closed order that names AAPL.
fn bot_that_traded_aapl(c: &Connection, s: Ids) -> i64 {
    let intent = json!({ "cl_ord_id": "c-1", "deadline": "2026-09-19T00:00:10Z", "at": "2026-09-19T00:00:00Z", "ticker_id": s.ticker_id, "limit": false,
                         "price": "64000.0", "amount": "0.0009375", "quote_amount": "60.0", "quote_type": true, "volume": "60.0" });
    let bot = seed::insert_bot(c, &s.seeded(), &BotSpec::weekly(60.0, "2026-09-01 10:00:00").transient("rust_placement", intent));
    // What the order was sent under, as the engine's intent records it (an earlier build's intent gets it at takeover).
    deltabadger::engine::placement::backfill_snapshots(c).unwrap();
    c.execute("INSERT INTO transactions (bot_id, exchange_id, external_id, status, external_status, side, order_type, base, quote, base_asset_id, quote_asset_id, \
               amount, amount_exec, price, quote_amount_exec, bot_interval, bot_quote_amount, transaction_type, error_messages, created_at, updated_at) VALUES (?1, ?2, 'o-1', 0, 2, 0, 0, \
               'AAPL', 'USD', (SELECT id FROM assets WHERE symbol = 'AAPL'), ?3, 10, 10, 10, 100, 'week', 60, 'REGULAR', '[]', '2026-09-02 14:30:00', '2026-09-02 14:30:00')",
              [bot, s.exchange_id, s.quote]).unwrap();
    bot
}

/// What a write that moves a bot's counter passes before it commits: the engine's guard. On an install it refuses (here a
/// working bot with no quote amount), a split of a symbol that bot traded is refused: the unit rolls back, the sync fails,
/// the watermark stays, and the next sync meets the same row.
#[tokio::test(flavor = "current_thread")]
async fn the_engines_guard_refuses_a_split_on_an_install_it_refuses_and_the_ledger_waits_at_that_row() {
    let (_dir, db, s) = install();
    let bot = db.run(move |c, _| { let bot = bot_that_traded_aapl(c, s); refuse_quote_amount(c, bot); Ok(bot) }).await.unwrap();
    let pages = json!({ ACTIVITIES: [ok(json!([interest("before", "2026-09-10"), split("s-remove", "-10"), split("s-add", "100"), interest("after", "2026-09-16")]))] });
    let state = "SELECT (SELECT count(*) FROM account_transactions) || ' rows, generation ' || (SELECT coalesce(restatement_generation, 0) FROM bots) || ', ' || \
                 (SELECT count(*) FROM bot_activity_logs) || ' lines, watermark ' || (SELECT coalesce(last_synced_at, 'none') || ', error ' || coalesce(last_sync_error, 'none') FROM api_keys)";
    let refused = format!("{GUARD_REFUSED}: bot {bot} (scheduled): quote_amount");
    for _ in 0..2 {
        let (_, v) = venue(pages.clone());
        assert_eq!(ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap_err(), SyncError(refused.clone()));
        assert_eq!(one::<String>(&db, state).await, "1 rows, generation 0, 0 lines, watermark none, error none",
                   "the split, a unit of its own, is not stored without its counter, nor anything after it; the unit before it stays and is a duplicate next time");
    }
    let clock = clock();
    let job = LedgerSync::new(Scripted(ScriptedTransport::from_script(&pages)), s.api_key_id);
    assert_eq!(job.run(cx(&db, &clock), vec![Wake::Schedule]).await, Outcome::Failed(refused), "the job record shows it");
    // A balance sync writes nothing the guard looks at: it goes through beside the same working bot.
    let (_, v) = venue(balances_script());
    assert_eq!(balances::sync(&db, &v, &NoPrices, s.api_key_id, &paper(), &clock).await.unwrap().unwrap().synced, 3);
    // Once the bot is one the engine does not run anyway (stopped here), the same activities are stored, split and counter together.
    db.run(|c, _| c.execute("UPDATE bots SET status = 2", []).map_err(|e| e.to_string())).await.unwrap();
    let (_, v) = venue(pages);
    let out = ledger::sync(&db, &v, s.api_key_id, &paper(), &clock).await.unwrap().unwrap();
    assert_eq!((out.duplicates, out.imported), (1, 2));
    assert_eq!(one::<String>(&db, state).await, "3 rows, generation 1, 1 lines, watermark 2026-09-16 00:00:00, error none");
}

/// A14: a split of a symbol a working bot traded no longer makes it one the engine does not run (its counter moved, its
/// members all coins). The split and the counter are stored together, and the bot stays working.
#[tokio::test(flavor = "current_thread")]
async fn a_split_of_a_working_bots_symbol_is_stored_with_its_counter() {
    let (_dir, db, s) = install();
    let bot = db.run(move |c, _| Ok(bot_that_traded_aapl(c, s))).await.unwrap();
    let (_, v) = venue(json!({ ACTIVITIES: [ok(json!([interest("before", "2026-09-10"), split("s-remove", "-10"), split("s-add", "100"), interest("after", "2026-09-16")]))] }));
    let out = ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    assert_eq!(out.imported, 3);
    assert_eq!(one::<String>(&db, "SELECT restatement_generation || ' ' || status FROM bots").await, "1 1", "counter moved, still scheduled");
    let (eligible, reasons) = db.run(move |c, _| {
        let b = deltabadger::engine::model::load_bot(c, bot).map_err(|e| format!("{e:?}"))?;
        Ok((deltabadger::engine::model::all_crypto(c, &b).map_err(|e| format!("{e:?}"))?, deltabadger::engine::eligibility::bot_reasons(c, &b).map_err(|e| format!("{e:?}"))?))
    }).await.unwrap();
    assert!(eligible && reasons.is_empty(), "an all-crypto bot that traded AAPL: {reasons:?}");
}

/// A working bot the engine refuses whatever the sync writes: its quote amount is gone.
fn refuse_quote_amount(c: &Connection, bot: i64) {
    c.execute("UPDATE bots SET settings = json_set(settings, '$.quote_amount', 0) WHERE id = ?1", [bot]).unwrap();
}

/// The guard is the engine's say on what eligibility reads, and costs tens of milliseconds a call: a unit that writes
/// neither a bot nor a split row does not ask it. Here the install is one the guard refuses outright (a working bot with
/// no quote amount), so any unit that asked would fail.
#[tokio::test(flavor = "current_thread")]
async fn only_a_unit_that_writes_what_eligibility_reads_asks_the_engines_guard() {
    let (_dir, db, s) = install();
    db.run(move |c, _| { let bot = bot_that_traded_aapl(c, s); refuse_quote_amount(c, bot); Ok(()) }).await.unwrap();
    // Plain ledger units, a failure recorded on the key, the transfer links, the watermark.
    let (_, v) = venue(json!({ ACTIVITIES: [ok(json!([interest("i-1", "2026-09-01"), { "id": "w-1", "activity_type": "CSW", "net_amount": "-100", "date": "2026-09-02" },
                                                      { "id": "d-1", "activity_type": "CSD", "net_amount": "100", "date": "2026-09-03" }]))] }));
    let out = ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    assert_eq!((out.imported, out.linked, out.splits.len()), (3, 1, 0));
    let (_, v) = venue(json!({ ACTIVITIES: [json!({ "status": 500, "body": { "message": "internal server error" } })] }));
    assert_eq!(ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap_err().error, "internal server error");
    // A balance unit.
    let (_, v) = venue(balances_script());
    assert_eq!(balances::sync(&db, &v, &NoPrices, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap().synced, 3);
    // A split's unit does ask, and is refused: one that would move the bot's counter, and one of a symbol no bot traded.
    for symbol in ["AAPL", "QQQ"] {
        let leg = |id: &str, qty: &str| json!({ "id": id, "activity_type": "SPLIT", "symbol": symbol, "qty": qty, "date": "2026-09-15" });
        let (_, v) = venue(json!({ ACTIVITIES: [ok(json!([leg("s-remove", "-10"), leg("s-add", "100")]))] }));
        let SyncError(refused) = ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap_err();
        assert!(refused.starts_with(GUARD_REFUSED) && refused.contains("quote_amount"), "{symbol}: {refused}");
    }
    assert_eq!(one::<i64>(&db, "SELECT count(*) FROM account_transactions").await, 3);
}

#[tokio::test(flavor = "current_thread")]
async fn a_split_touches_one_counter_on_bots_and_nothing_the_engine_places_with() {
    let (_dir, db, s) = install();
    // A stopped bot: its status and intent are what this test freezes.
    let seeded = db.run(move |c, _| {
        let bot = bot_that_traded_aapl(c, s);
        c.execute("UPDATE bots SET status = 2 WHERE id = ?1", [bot]).map_err(|e| e.to_string())?;
        Ok(bot)
    }).await.unwrap();
    let frozen = "SELECT group_concat(quote(id) || quote(status) || quote(settings) || quote(transient_data) || quote(updated_at) || quote(started_at), '|') FROM bots";
    let orders = "SELECT group_concat(quote(id) || quote(status) || quote(external_status) || quote(amount_exec) || quote(updated_at), '|') FROM transactions";
    let (bots_before, orders_before): (String, String) = (one(&db, frozen).await, one(&db, orders).await);

    let (_, v) = venue(json!({ ACTIVITIES: [ok(json!([split("s-remove", "-10"), split("s-add", "100")]))] }));
    let out = ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    assert_eq!(out.splits, vec![ledger::Split { symbol: "AAPL".into(), at: "2026-09-15T00:00:00Z".parse().unwrap(), restated_bots: vec![seeded], effective_later: false }]);
    assert_eq!(one::<i64>(&db, "SELECT restatement_generation FROM bots").await, 1);
    assert_eq!(one::<String>(&db, "SELECT event || ' ' || details || ' ' || created_at FROM bot_activity_logs").await, r#"asset_split {"base":"AAPL","ratio":"10:1"} 2026-09-15 00:00:00"#);
    assert_eq!((one::<String>(&db, frozen).await, one::<String>(&db, orders).await), (bots_before, orders_before), "status, settings, the placement intent and every order are untouched");

    // The row the engine's holdings walk reads (Plan 2d).
    let row: String = one(&db, "SELECT entry_type || ' ' || base_currency || ' ' || base_amount || ' ' || transacted_at || ' ' || json_extract(raw_data, '$.corporate_action') || ' ' \
                                || json_extract(raw_data, '$.split_ratio') FROM account_transactions").await;
    assert_eq!(row, "15 AAPL 90 2026-09-15 00:00:00 split 10:1");

    // A split imported ahead of its date: the caller is told to bump again at that moment, and the bump is one call.
    let (_, v) = venue(json!({ ACTIVITIES: [ok(json!([{ "id": "later", "activity_type": "SPLIT", "symbol": "AAPL", "asset_class": "us_equity", "qty": "5", "date": "2026-10-05" }]))] }));
    let out = ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    assert!(out.splits[0].effective_later);
    let bumped = ledger::expire_restated(&db, s.user_id, s.exchange_id, "AAPL").await.unwrap();
    assert_eq!((bumped, one::<i64>(&db, "SELECT restatement_generation FROM bots").await), (vec![seeded], 3));
}

/// Every price is held to a venue number's caps, and every value computed from one (fresh or the last stored price)
/// must be finite and within them, before the first balance row is written: past either the sync fails and writes no
/// balance and no clock.
#[tokio::test(flavor = "current_thread")]
async fn a_price_or_a_value_outside_a_venue_numbers_range_fails_the_balance_sync_before_any_write() {
    let (_dir, db, s) = install();
    let state = "SELECT (SELECT count(*) || ' ' || coalesce(group_concat(quote(usd_value)), '') FROM exchange_account_balances) || ', synced ' || (SELECT coalesce(balances_synced_at, 'never') FROM api_keys)";
    let script = json!({ "GET /v2/account": [ok(json!({ "cash": "100.5" }))], "GET /v2/positions": [ok(json!([{ "symbol": "BTCUSD", "asset_class": "crypto", "qty": "1000000000", "qty_available": "1000000000" }]))] });
    let prices = ScriptedPrices::from_script(&json!({ "GET /api/v1/prices": [ok(json!({ "data": { "bitcoin": { "usd": 1e300 } } }))] }));
    let (_, v) = venue(script.clone());
    let failure = balances::sync(&db, &v, &prices, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap_err();
    assert!(failure.error.contains("outside a venue number's range"), "{}", failure.error);
    assert_eq!(one::<String>(&db, state).await, "0 , synced never", "neither the cash row nor the coin's");
    // The last stored price, kept when no fresh one comes: 1e300 times a billion is no number.
    db.run(move |c, _| c.execute("INSERT INTO exchange_account_balances (user_id, exchange_id, asset_id, free, locked, usd_price, priced_at, usd_value, synced_at, created_at, updated_at, account_id) \
                                  VALUES (?1, ?2, ?3, 1, 0, 1e300, '2026-09-01', 1e300, '2026-09-01', '2026-09-01', '2026-09-01', ?4)", [s.user_id, s.exchange_id, s.btc, common::number_one(c, s.user_id, s.exchange_id)]).map_err(|e| e.to_string())).await.unwrap();
    // This numeric-cap control represents a cache actually produced by this key.
    // Unknown legacy cache prices are discarded under R, and are tested separately.
    db.run(move |c,_| {
        let tx=c.unchecked_transaction().map_err(|e|e.to_string())?;
        let version=deltabadger::engine::model::credential_version_by_id(&tx,s.api_key_id).map_err(|e|format!("{e:?}"))?.ok_or("missing fixture key")?;
        sync::cache::record(&deltabadger::engine::model::check_credential_result(&tx,&Some(version.clone())).map_err(|e|format!("{e:?}"))?,s.user_id,s.exchange_id,&version,true,clock().0).map_err(|e|format!("{e:?}"))?;
        tx.commit().map_err(|e|e.to_string())
    }).await.unwrap();
    let (_, v) = venue(script);
    let failure = balances::sync(&db, &v, &NoPrices, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap_err();
    assert!(failure.error.contains("outside a venue number's range"), "{}", failure.error);
    assert_eq!(one::<String>(&db, state).await, "1 1.0e+300, synced never", "the stored row as it was, and no cash row");
}

/// A held position with no symbol cannot be matched to the holding it is. Skipped, the holding would read as 0 and its
/// stored balance would be deleted; the sync fails instead, removes nothing and leaves the key's clock (as 2.x does).
/// A position of a class this build does not map is still skipped, symbol or not.
#[tokio::test(flavor = "current_thread")]
async fn a_held_position_without_a_symbol_fails_the_balance_sync_and_keeps_the_stored_balances() {
    let (_dir, db, s) = install();
    let prices = ScriptedPrices::from_script(&json!({ "GET /api/v1/prices": [ok(json!({ "data": { "bitcoin": { "usd": 64000.5 } } }))] }));
    let (_, v) = venue(balances_script());
    balances::sync(&db, &v, &prices, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    db.run(|c, _| c.execute("UPDATE api_keys SET balances_synced_at = '2026-09-01 00:00:00'", []).map_err(|e| e.to_string())).await.unwrap();
    let state = "SELECT (SELECT count(*) || ' ' || group_concat(asset_id || ':' || free, ',') FROM exchange_account_balances) || ', synced ' || coalesce((SELECT balances_synced_at FROM api_keys), 'never')";
    let stored = one::<String>(&db, state).await;
    assert!(stored.starts_with("3 ") && stored.ends_with(", synced 2026-09-01 00:00:00"), "cash, AAPL and BTC stored: {stored}");
    let btc = json!({ "symbol": "BTCUSD", "asset_class": "crypto", "qty": "0.5", "qty_available": "0.5" });
    for aapl in [json!({ "asset_class": "us_equity", "qty": "2", "qty_available": "2" }), json!({ "symbol": null, "asset_class": "us_equity", "qty": "2", "qty_available": "2" }),
                 json!({ "symbol": " ", "asset_class": "us_equity", "qty": "2", "qty_available": "2" }), json!({ "symbol": 5, "asset_class": "us_equity", "qty": "2", "qty_available": "2" })] {
        let (_, v) = venue(json!({ "GET /v2/account": [ok(json!({ "cash": "100.5" }))], "GET /v2/positions": [ok(json!([aapl.clone(), btc.clone()]))] }));
        let failure = balances::sync(&db, &v, &NoPrices, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap_err();
        assert_eq!((failure.error.as_str(), failure.raised), ("a position without a symbol", false), "{aapl}");
        assert_eq!(one::<String>(&db, state).await, stored, "{aapl}: nothing removed, the clock unmoved");
    }
    let (_, v) = venue(json!({ "GET /v2/account": [ok(json!({ "cash": "100.5" }))], "GET /v2/positions": [ok(json!([{ "asset_class": "us_option", "qty": "1", "qty_available": "1" }]))] }));
    balances::sync(&db, &v, &NoPrices, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
}

/// A venue date is read only within 1970-01-01 ..= 9999-12-31 (UTC); one outside it is an unreadable activity time,
/// which fails the run and stores nothing, as any unreadable time does. Times read back from the database (the
/// watermark, a withdrawal 2.x stored) go through checked arithmetic: none of them panics a sync.
#[tokio::test(flavor = "current_thread")]
async fn a_date_at_the_ends_of_the_calendar_is_unreadable_and_nothing_panics() {
    let (_dir, db, s) = install();
    for date in ["-262143-01-01", "+262142-12-31", "262142-12-31", "1969-12-31", "10000-01-01"] {
        let (_, v) = venue(json!({ ACTIVITIES: [ok(json!([interest("fine", "2026-09-01"), interest("edge", date)]))] }));
        let failure = ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap_err();
        assert_eq!((failure.error.as_str(), failure.raised), ("unreadable activity time", true), "{date}");
        assert_eq!(one::<i64>(&db, "SELECT count(*) FROM account_transactions").await, 0, "{date}: nothing stored");
    }
    let (_, v) = venue(json!({ ACTIVITIES: [ok(json!([interest("first", "1970-01-01"), interest("last", "9999-12-31")]))] }));
    assert_eq!(ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap().imported, 2, "the ends of the range are read");
    // What 2.x may have left: a watermark and a withdrawal at the ends of what the database can hold.
    db.run(move |c, _| {
        c.execute("UPDATE api_keys SET last_synced_at = '-262143-01-01 00:00:00'", []).map_err(|e| e.to_string())?;
        c.execute("INSERT INTO account_transactions (user_id, api_key_id, exchange_id, entry_type, base_currency, base_amount, transacted_at, raw_data, manual_values, \
                   transfer_link_rejected, created_at, updated_at) VALUES (?1, ?2, ?3, 5, 'USD', 10, '+262142-12-31 23:59:59', '{}', '{}', 0, '2026-01-01', '2026-01-01')",
                  [s.user_id, s.api_key_id, s.exchange_id]).map_err(|e| e.to_string())
    }).await.unwrap();
    let (t, v) = venue(json!({ ACTIVITIES: [ok(json!([]))] }));
    ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    assert!(t.requests()[0].query.iter().all(|(k, _)| *k != "after"), "a watermark with no time 25 h before it reads from the beginning");
}

/// A split imported ahead of its date bumps its bots once at import (as 2.x's log_split does) and once more at its
/// date (2.x's Bot::ExpireRestatedMetricsJob): the second bump is kept in the sync's own `app_configs` row, applied by
/// the first ledger sync at or after the date, also after a restart, and then removed.
#[tokio::test(flavor = "current_thread")]
async fn a_split_dated_ahead_bumps_again_at_the_first_sync_on_or_after_its_date_across_a_restart() {
    let (dir, db, s) = install();
    db.run(move |c, _| { let bot = bot_that_traded_aapl(c, s); c.execute("UPDATE bots SET status = 2 WHERE id = ?1", [bot]).map_err(|e| e.to_string()) }).await.unwrap();
    let generation = "SELECT restatement_generation FROM bots";
    let pending = "SELECT count(*) FROM app_configs WHERE key LIKE 'rust_sync.%splits%'";
    let at = |t: &str| FixedClock(t.parse().unwrap());
    let empty = || venue(json!({ ACTIVITIES: [ok(json!([]))] })).1;
    let (_, v) = venue(json!({ ACTIVITIES: [ok(json!([{ "id": "later", "activity_type": "SPLIT", "symbol": "AAPL", "asset_class": "us_equity", "qty": "5", "date": "2026-10-05" }]))] }));
    assert!(ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap().splits[0].effective_later);
    assert_eq!((one::<i64>(&db, generation).await, one::<i64>(&db, pending).await), (1, 1), "the import's own bump, and the one owed at the date");
    ledger::sync(&db, &empty(), s.api_key_id, &paper(), &at("2026-10-04T23:59:59Z")).await.unwrap().unwrap();
    assert_eq!((one::<i64>(&db, generation).await, one::<i64>(&db, pending).await), (1, 1), "nothing before the date");
    // A restart: the process and its connection are gone; what is owed is in the database.
    drop(db);
    let c = Connection::open(dir.path().join("production.sqlite3")).unwrap();
    deltabadger::store::configure(&c).unwrap();
    let db = Db::new(c, seed::cipher());
    ledger::sync(&db, &empty(), s.api_key_id, &paper(), &at("2026-10-05T00:00:00Z")).await.unwrap().unwrap();
    assert_eq!((one::<i64>(&db, generation).await, one::<i64>(&db, pending).await), (2, 0), "bumped at the first sync on its date, and no longer owed");
    ledger::sync(&db, &empty(), s.api_key_id, &paper(), &at("2026-10-06T00:00:00Z")).await.unwrap().unwrap();
    assert_eq!(one::<i64>(&db, generation).await, 2, "once");
}

/// The deferred bump (2.x's Bot::ExpireRestatedMetricsJob) is one guarded write unit through `Db`: a refusal rolls
/// every counter of the unit back, not only the bot the guard named.
#[tokio::test(flavor = "current_thread")]
async fn expire_restated_is_one_guarded_unit_and_a_refusal_rolls_all_of_it_back() {
    let (_dir, db, s) = install();
    let (working, stopped) = db.run(move |c, _| {
        let working = bot_that_traded_aapl(c, s);
        refuse_quote_amount(c, working);
        let stopped = seed::insert_bot(c, &s.seeded(), &BotSpec::weekly(60.0, "2026-09-01 10:00:00"));
        c.execute("UPDATE bots SET status = 2 WHERE id = ?1", [stopped]).map_err(|e| e.to_string())?;
        c.execute("INSERT INTO transactions (bot_id, exchange_id, external_id, status, external_status, side, order_type, base, quote, amount, amount_exec, bot_interval, \
                   bot_quote_amount, transaction_type, error_messages, created_at, updated_at) VALUES (?1, ?2, 'o-2', 0, 2, 0, 0, 'AAPL', 'USD', 10, 10, 'week', 60, 'REGULAR', '[]', \
                   '2026-09-02 14:30:00', '2026-09-02 14:30:00')", [stopped, s.exchange_id]).map_err(|e| e.to_string())?;
        Ok((working, stopped))
    }).await.unwrap();
    let generations = "SELECT group_concat(id || ':' || coalesce(restatement_generation, 0), ' ') FROM (SELECT * FROM bots ORDER BY id)";
    let SyncError(refused) = ledger::expire_restated(&db, s.user_id, s.exchange_id, "AAPL").await.unwrap_err();
    assert!(refused.starts_with(GUARD_REFUSED) && refused.contains("quote_amount"), "{refused}");
    assert_eq!(one::<String>(&db, generations).await, format!("{working}:0 {stopped}:0"), "the stopped bot's counter rolled back with the working bot's");
    db.run(move |c, _| c.execute("UPDATE bots SET status = 2 WHERE id = ?1", [working]).map_err(|e| e.to_string())).await.unwrap();
    assert_eq!(ledger::expire_restated(&db, s.user_id, s.exchange_id, "AAPL").await.unwrap(), vec![working, stopped]);
    assert_eq!(one::<String>(&db, generations).await, format!("{working}:1 {stopped}:1"));
}

/// A key's syncs read its own account's host, as 2.x's set_client does: a live key the live server only, a paper key the
/// paper server only. Two local servers stand for the two hosts; `Urls::pick` makes the choice inside the real factory.
#[tokio::test(flavor = "current_thread")]
async fn each_key_syncs_from_its_own_modes_host() {
    use wiremock::{matchers::{method, path}, Mock, MockServer, ResponseTemplate};
    for mode in ["paper", "live"] {
        let (_dir, db, s) = install();
        db.run(move |c,cipher| c.execute("UPDATE api_keys SET passphrase=?1 WHERE id=?2",(cipher.encrypt(mode),s.api_key_id)).map_err(|e|e.to_string())).await.unwrap();
        let (paper_srv, live_srv) = (MockServer::start().await, MockServer::start().await);
        for server in [&paper_srv, &live_srv] {
            Mock::given(method("GET")).and(path("/v2/account/activities")).respond_with(ResponseTemplate::new(200).set_body_json(json!([]))).mount(server).await;
            Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(json!({ "cash": "100.5" }))).mount(server).await;
            Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(200).set_body_json(json!([]))).mount(server).await;
        }
        let factory = deltabadger::venue::alpaca::LiveFactory::with_hosts(deltabadger::venue::alpaca::Hosts { paper: paper_srv.uri(), live: live_srv.uri(), data: paper_srv.uri() });
        let credentials = Credentials { passphrase: Some(mode.into()), ..paper() };
        let v = factory.connect(&credentials);
        ledger::sync(&db, &v, s.api_key_id, &credentials, &clock()).await.unwrap().unwrap();
        balances::sync(&db, &v, &NoPrices, s.api_key_id, &credentials, &clock()).await.unwrap().unwrap();
        let (used, unused) = if mode == "live" { (&live_srv, &paper_srv) } else { (&paper_srv, &live_srv) };
        let paths: Vec<String> = used.received_requests().await.unwrap().iter().map(|r| r.url.path().to_string()).collect();
        assert_eq!(paths, ["/v2/account/activities", "/v2/account", "/v2/positions"], "{mode}");
        assert!(unused.received_requests().await.unwrap().is_empty(), "{mode}: nothing reaches the other mode's host");
        assert_eq!(one::<String>(&db, "SELECT coalesce(last_sync_error, 'none') FROM api_keys").await, "none", "{mode}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn keys_are_chosen_and_read_as_v2_chooses_and_reads_them() {
    let (_dir, db, s) = install();
    let (reading, credentials) = db.run(move |c, cipher| Ok((sync::reading_keys(c).map_err(|e| e.0)?, sync::credentials(c, cipher, s.api_key_id).map_err(|e| e.0)?))).await.unwrap();
    assert_eq!((reading, credentials), (vec![s.api_key_id], paper()));

    // A read-only key beside the trading key changes nothing; alone (the trading key marked incorrect) it is the one read.
    let (both, alone, not_alpaca) = db.run(move |c, _| {
        c.execute("INSERT INTO api_keys (user_id, exchange_id, key, secret, status, key_type, created_at, updated_at) VALUES (?1, ?2, 'k', 's', 1, 2, '2026-01-01', '2026-01-01')",
                  [s.user_id, s.exchange_id]).map_err(|e| e.to_string())?;
        let read_only = c.last_insert_rowid();
        let both = sync::reading_keys(c).map_err(|e| e.0)?;
        c.execute("UPDATE api_keys SET status = 2 WHERE id = ?1", [s.api_key_id]).map_err(|e| e.to_string())?;
        let alone = sync::reading_keys(c).map_err(|e| e.0)? == vec![read_only];
        c.execute("INSERT INTO exchanges (type, name, maker_fee, taker_fee, created_at, updated_at) VALUES ('Exchanges::Kraken', 'Kraken', '0.25', '0.4', '2026-01-01', '2026-01-01')", []).map_err(|e| e.to_string())?;
        c.execute("INSERT INTO api_keys (user_id, exchange_id, key, secret, status, key_type, created_at, updated_at) VALUES (?1, ?2, 'k', 's', 1, 0, '2026-01-01', '2026-01-01')",
                  [s.user_id, c.last_insert_rowid()]).map_err(|e| e.to_string())?;
        Ok((both, alone, sync::load_key(c, c.last_insert_rowid()).unwrap_err().0))
    }).await.unwrap();
    assert_eq!((both, alone), (vec![s.api_key_id], true));
    assert!(not_alpaca.contains("not an Alpaca key"), "{not_alpaca}");
}

#[tokio::test(flavor = "current_thread")]
async fn the_watermark_never_passes_the_start_of_the_sync_and_one_left_in_the_future_is_brought_back() {
    let (_dir, db, s) = install();
    // What 2.x leaves behind a split dated ahead: a watermark in the future.
    db.run(|c, _| c.execute("UPDATE api_keys SET last_synced_at = '2026-10-05 00:00:00'", []).map_err(|e| e.to_string())).await.unwrap();
    let (t, v) = venue(json!({ ACTIVITIES: [ok(json!([]))] }));
    let out = ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    assert_eq!(t.requests()[0].query.iter().find(|(k, _)| *k == "after").map(|(_, v)| v.as_str()), Some("2026-09-19T01:00:00Z"), "read from now less 25 h, not from the future");
    assert_eq!((out.watermark, one::<String>(&db, "SELECT last_synced_at FROM api_keys").await), (Some(NOW.parse().unwrap()), "2026-09-20 02:00:00".to_string()));
    // A row dated ahead is stored as it is; the watermark stays at the sync's start.
    let (_, v) = venue(json!({ ACTIVITIES: [ok(json!([interest("ahead", "2026-12-01"), interest("behind", "2026-09-10")]))] }));
    let out = ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    assert_eq!((out.imported, out.watermark), (2, Some(NOW.parse().unwrap())));
    assert_eq!(one::<String>(&db, "SELECT max(transacted_at) FROM account_transactions").await, "2026-12-01 00:00:00");
}

#[derive(Clone)]
struct Scripted(ScriptedTransport);
impl Connect for Scripted {
    type T = ScriptedTransport;
    fn connect(&self, _: &Credentials) -> AlpacaVenue<ScriptedTransport> { AlpacaVenue::new(self.0.clone(), Urls::for_passphrase(None)) }
}
fn cx<'a>(db: &Db, clock: &'a dyn Clock) -> Cx<'a> { Cx { db: db.clone(), clock, wakers: Default::default() } }

#[test]
fn each_reading_key_gets_a_ledger_job_and_a_balance_job_scoped_by_its_id() {
    let (dir, _db, s) = install();
    let venues = Scripted(ScriptedTransport::default());
    let ledger = LedgerSync::new(venues.clone(), 7).spec();
    assert_eq!((ledger.name, ledger.scope.as_deref(), ledger.schedule, ledger.jitter, ledger.retry, ledger.deadline),
               ("ledger_sync", Some("7"), Some(Schedule::Daily { hour: 2, minute: 0 }), Jitter::NONE, Retry::None, std::time::Duration::from_secs(3600)));
    let balance = BalanceSync::new(venues.clone(), Rc::new(NoPrices), 7).spec();
    assert_eq!((balance.name, balance.scope.as_deref(), balance.schedule, balance.jitter, balance.retry, balance.deadline),
               ("balance_sync", Some("7"), Some(Schedule::Daily { hour: 2, minute: 30 }), Jitter::NONE, Retry::None, DEADLINE));
    // The ledger job runs on every order the engine records; nothing else runs on an engine event.
    let order = EngineEvent::OrderRecorded { bot_id: 1, transaction_id: 1 };
    let funds = EngineEvent::FundsLow { bot_id: 1, user_id: 1, quote_asset_id: None };
    assert!(LedgerSync::new(venues.clone(), 7).wants(&order) && !LedgerSync::new(venues.clone(), 7).wants(&funds));
    assert!(!BalanceSync::new(venues.clone(), Rc::new(NoPrices), 7).wants(&order));
    // And on every terminal sell fill, which arms the ledger's wash-sale locks before the nightly run.
    let sale = EngineEvent::SaleSettled { bot_id: 1 };
    assert!(LedgerSync::new(venues.clone(), 7).wants(&sale) && !BalanceSync::new(venues.clone(), Rc::new(NoPrices), 7).wants(&sale));

    // What the scheduler registers at start (on the connection it is about to hand its `Db`): per reading key, the ledger jobs first.
    let c = Connection::open(dir.path().join("production.sqlite3")).unwrap();
    let names = |c: &Connection| jobs::register(c, &venues, Rc::new(NoPrices)).unwrap().iter().map(|j| (j.spec().name, j.spec().scope)).collect::<Vec<_>>();
    let key = Some(s.api_key_id.to_string());
    assert_eq!(names(&c), vec![("ledger_sync", key.clone()), ("balance_sync", key), ("credential_scope_factory", None), ("account_copies", None)], "the record is rust_job.ledger_sync:<api_key_id>");
    c.execute("UPDATE api_keys SET status = 2", []).unwrap();
    assert_eq!(names(&c), vec![("credential_scope_factory", None), ("account_copies", None)], "incorrect keys have no sync jobs; the factory waits for a later settings write");
}

/// Plan K4: a reading KuCoin key is scheduled as every venue's is (AccountTransaction::SyncAllJob and AccountBalance::SyncAllJob
/// iterate ApiKey.reading), and its runs go to KuCoin's own sync, through its transport (here one that sends nothing).
#[tokio::test(flavor = "current_thread")]
async fn a_reading_kucoin_key_gets_a_ledger_job_and_a_balance_job_that_reach_kucoin() {
    let (dir, db, s) = install();
    let c = Connection::open(dir.path().join("production.sqlite3")).unwrap();
    c.execute("UPDATE exchanges SET type = 'Exchanges::Kucoin', name = 'KuCoin' WHERE id = (SELECT exchange_id FROM api_keys WHERE id = ?1)", [s.api_key_id]).unwrap();
    let venues = Scripted(ScriptedTransport::default());
    let names = jobs::register(&c, &venues, Rc::new(NoPrices)).unwrap().iter().map(|j| (j.spec().name, j.spec().scope)).collect::<Vec<_>>();
    let key = Some(s.api_key_id.to_string());
    assert_eq!(names, vec![("ledger_sync", key.clone()), ("balance_sync", key), ("credential_scope_factory", None), ("account_copies", None)]);
    let clock = clock();
    for outcome in [LedgerSync::new(venues.clone(), s.api_key_id).run(cx(&db, &clock), vec![Wake::Schedule]).await,
                    BalanceSync::new(venues.clone(), Rc::new(NoPrices), s.api_key_id).run(cx(&db, &clock), vec![Wake::Schedule]).await] {
        let Outcome::Failed(why) = outcome else { panic!("{outcome:?}") };
        // D-KUCOIN-HF-MODE: a KuCoin run reads the account mode first; this transport answers nothing.
        assert!(why.contains("KuCoin account mode could not be determined"), "{why}");
    }
    assert!(venues.0.requests().is_empty(), "nothing went to Alpaca");
    // ApiKey.reading: a trading key lacking a permission KuCoin names gives way to the read-only key.
    let read_only = { c.execute("INSERT INTO api_keys (user_id, exchange_id, key_type, key, secret, status, created_at, updated_at) \
                                 SELECT user_id, exchange_id, 2, key, secret, 1, created_at, updated_at FROM api_keys WHERE id = ?1", [s.api_key_id]).unwrap(); c.last_insert_rowid() };
    c.execute("UPDATE api_keys SET key_type = 0, last_sync_error = '{\"code\":\"400007\",\"msg\":\"Access Denied\"}' WHERE id = ?1", [s.api_key_id]).unwrap();
    assert_eq!(deltabadger::sync::ledger_reading_keys(&c).unwrap(), vec![read_only]);
    c.execute("UPDATE api_keys SET last_sync_error = NULL WHERE id = ?1", [s.api_key_id]).unwrap();
    assert_eq!(deltabadger::sync::ledger_reading_keys(&c).unwrap(), vec![s.api_key_id]);
}

/// PLAN-okx D9/A5/B7: an OKX key's holdings are its trading cash plus its funding account, kept only when no funding bill (a
/// transfer between the two) landed while they were read; an envelope error fails the sync and writes nothing.
#[tokio::test(flavor = "current_thread")]
async fn an_okx_snapshot_adds_both_accounts_and_never_straddles_a_transfer() {
    let (dir, db, s) = install();
    let c = Connection::open(dir.path().join("production.sqlite3")).unwrap();
    c.execute("DELETE FROM exchanges WHERE type = 'Exchanges::Okx' AND id <> ?1", [s.exchange_id]).unwrap();
    c.execute("UPDATE exchanges SET type = 'Exchanges::Okx', name = 'OKX' WHERE id = ?1", [s.exchange_id]).unwrap();
    let clock = clock();
    let envelope = |data: Value| json!({ "code": "0", "msg": "", "data": data });
    let bill = |id: &str| ok(envelope(json!([{ "billId": id, "ccy": "BTC", "balChg": "0.1", "type": "130", "ts": "1" }])));
    let trading = ok(envelope(json!([{ "details": [{ "ccy": "BTC", "cashBal": "0.3", "ordFrozen": "0.1", "availBal": "0.2", "frozenBal": "0.1", "eq": "0.9", "upl": "0.6" }] }])));
    let funding = ok(envelope(json!([{ "ccy": "BTC", "bal": "0.2", "availBal": "0.2", "frozenBal": "0" }])));
    // The first pair of bill reads straddles a transfer ("1" then "2"): read again.
    // …then a transfer whose bill is not visible yet moves the funding balance between its two reads: read again.
    let moved = ok(envelope(json!([{ "ccy": "BTC", "bal": "0.1", "availBal": "0.1", "frozenBal": "0" }])));
    let t = ScriptedTransport::from_script(&json!({ "GET /api/v5/asset/bills?limit=1": [bill("1"), bill("2"), bill("2"), bill("2"), bill("2"), bill("2")],
        "GET /api/v5/account/balance": [trading], "GET /api/v5/asset/balances": [funding.clone(), funding.clone(), funding.clone(), moved, funding.clone(), funding] }));
    balances::sync_okx(&db, t.clone(), &NoPrices, s.api_key_id, &paper(), &clock).await.unwrap().unwrap();
    assert_eq!(t.requests().len(), 15, "three rounds of bills, funding, trading, funding, bills");
    assert_eq!(one::<String>(&db, "SELECT free || ' ' || locked FROM exchange_account_balances WHERE asset_id = (SELECT id FROM assets WHERE symbol = 'BTC')").await,
               "0.4 0.1", "trading cash (not eq) plus funding");
    let refused = ScriptedTransport::from_script(&json!({ "GET /api/v5/asset/bills?limit=1": [bill("2")], "GET /api/v5/asset/balances": [ok(json!({ "code": "50111", "msg": "Invalid OK-ACCESS-KEY", "data": [] }))],
        "GET /api/v5/account/balance": [ok(envelope(json!([{ "details": [] }])))] }));
    let failed = balances::sync_okx(&db, refused, &NoPrices, s.api_key_id, &paper(), &clock).await.unwrap().unwrap_err();
    assert_eq!(failed.error, "OKX API error 50111: Invalid OK-ACCESS-KEY");
}

/// Plan Kraken sync: a reading Kraken key gets its ledger and balance jobs, each reaching Kraken through its own transport. The codes a balance sync cannot name are kept in `rust_sync.kraken_unresolved:<key_id>`, written in
/// the sync's last commit: whichever of the key's two jobs completes last, the record stands; a failed balance read keeps
/// it; the sync that names every code removes it.
#[tokio::test(flavor = "current_thread")]
async fn a_kraken_keys_unresolved_codes_survive_either_job_order_and_go_once_named() {
    let (dir, db, s) = install();
    let c = Connection::open(dir.path().join("production.sqlite3")).unwrap();
    c.execute("UPDATE exchanges SET type = 'Exchanges::Kraken', name = 'Kraken' WHERE id = ?1", [s.exchange_id]).unwrap();
    let venues = Scripted(ScriptedTransport::default());
    let names = jobs::register(&c, &venues, Rc::new(NoPrices)).unwrap().iter().map(|j| (j.spec().name, j.spec().scope)).collect::<Vec<_>>();
    assert_eq!(names, vec![("ledger_sync", Some(s.api_key_id.to_string())), ("balance_sync", Some(s.api_key_id.to_string())), ("credential_scope_factory", None), ("account_copies", None)]);
    let clock = clock();
    let Outcome::Failed(why) = BalanceSync::new(venues.clone(), Rc::new(NoPrices), s.api_key_id).run(cx(&db, &clock), vec![Wake::Schedule]).await else { panic!() };
    assert!(why.contains("Kraken is not connected here"), "{why}");

    let key = format!("rust_sync.kraken_unresolved:{}", s.api_key_id);
    let record = |c: &Connection| c.query_row("SELECT value FROM app_configs WHERE key = ?1", [&key], |r| r.get::<_, String>(0)).ok()
        .map(|v| serde_json::from_str::<Value>(&v).unwrap());
    let answer = |body: Value| ScriptedTransport::from_script(&json!({ "POST /0/private/BalanceEx": [ok(body)] }));
    let held = json!({ "error": [], "result": { "BTC": { "balance": "0.5", "hold_trade": "0.1" }, "ZZZ": { "balance": "9", "hold_trade": "0" }, "QQQ": { "balance": "0", "hold_trade": "0" } } });
    let balance = || async { balances::sync_kraken(&db, answer(held.clone()), &NoPrices, s.api_key_id, &paper(), &clock).await.unwrap().unwrap() };
    let ledger = || async { LedgerSync::new(venues.clone(), s.api_key_id).run(cx(&db, &clock), vec![Wake::Manual(None)]).await };
    let want = json!({ "codes": ["ZZZ"], "at": "2026-09-20T02:00:00.000000Z" });
    // The balance sync completes first, then the ledger job.
    balance().await;
    assert_eq!(record(&c), Some(want.clone()));
    assert!(matches!(ledger().await, Outcome::Failed(_)), "this build reads no Kraken ledger");
    assert_eq!(record(&c), Some(want.clone()));
    // The ledger job completes first, then the balance sync.
    c.execute("DELETE FROM app_configs WHERE key = ?1", [&key]).unwrap();
    assert!(matches!(ledger().await, Outcome::Failed(_)));
    balance().await;
    assert_eq!(record(&c), Some(want.clone()));
    assert_eq!(one::<String>(&db, "SELECT free || ' ' || locked FROM exchange_account_balances WHERE asset_id = (SELECT id FROM assets WHERE symbol = 'BTC')").await, "0.4 0.1");
    // A failed read changes nothing; a sync that names every code removes the record.
    let refused = balances::sync_kraken(&db, answer(json!({ "error": ["EGeneral:Internal error"] })), &NoPrices, s.api_key_id, &paper(), &clock).await.unwrap();
    assert_eq!(refused.unwrap_err().error, "EGeneral:Internal error");
    assert_eq!(record(&c), Some(want));
    c.execute("INSERT INTO assets (external_id, symbol, name, category, created_at, updated_at) VALUES ('zzz-coin', 'ZZZ', 'Zed', 'Cryptocurrency', '2026-01-01', '2026-01-01')", []).unwrap();
    c.execute("INSERT INTO tickers (exchange_id, ticker, base, quote, base_asset_id, quote_asset_id, base_decimals, quote_decimals, price_decimals, minimum_base_size, \
               minimum_quote_size, trading_enabled, available, created_at, updated_at) VALUES (?1, 'ZZZUSD', 'ZZZ', 'USD', last_insert_rowid(), ?2, 8, 2, 2, '1', '1', 1, 0, '2026-01-01', '2026-01-01')",
              rusqlite::params![s.exchange_id, s.quote]).unwrap();
    balance().await;
    assert_eq!(record(&c), None, "named through an unavailable listing (D-KR-6)");
    assert_eq!(one::<i64>(&db, "SELECT count(*) FROM exchange_account_balances WHERE asset_id = (SELECT id FROM assets WHERE symbol = 'ZZZ')").await, 1);
}

#[tokio::test(flavor = "current_thread")]
async fn a_run_reports_done_even_with_nothing_to_import_and_failed_with_the_keys_error() {
    let (_dir, db, s) = install();
    let clock = clock();
    // A first success on an empty account: Done, so the job record can tell it from "never ran"; the key itself is untouched.
    let t = ScriptedTransport::from_script(&json!({ ACTIVITIES: [ok(json!([]))] }));
    assert_eq!(LedgerSync::new(Scripted(t.clone()), s.api_key_id).run(cx(&db, &clock), vec![Wake::Schedule]).await, Outcome::Done);
    assert_eq!((t.requests().len(), one::<Option<String>>(&db, "SELECT last_synced_at FROM api_keys").await), (1, None));

    let t = ScriptedTransport::from_script(&json!({ ACTIVITIES: [{ "status": 401, "body": { "code": 40_110_000, "message": "unauthorized." } }] }));
    assert_eq!(LedgerSync::new(Scripted(t), s.api_key_id).run(cx(&db, &clock), vec![Wake::Schedule]).await, Outcome::Failed("unauthorized.".into()));
    assert_eq!(one::<String>(&db, "SELECT last_sync_error || ' ' || status FROM api_keys").await, "unauthorized. 1", "the ledger job never condemns a key");

    let t = ScriptedTransport::from_script(&balances_script());
    assert_eq!(BalanceSync::new(Scripted(t), Rc::new(NoPrices), s.api_key_id).run(cx(&db, &clock), vec![Wake::Schedule]).await, Outcome::Done);
    assert_eq!(one::<String>(&db, "SELECT count(*) || ' ' || sum(usd_value IS NULL) FROM exchange_account_balances").await, "3 1", "the coin has no price without a market source");
    let t = ScriptedTransport::from_script(&json!({ "GET /v2/account": [{ "status": 401, "body": { "message": "unauthorized." } }] }));
    assert_eq!(BalanceSync::new(Scripted(t.clone()), Rc::new(NoPrices), s.api_key_id).run(cx(&db, &clock), vec![Wake::Manual(None)]).await, Outcome::Failed("unauthorized.".into()));
    assert_eq!(one::<i64>(&db, "SELECT status FROM api_keys").await, 2, "a balance read Alpaca calls unauthorized marks the key incorrect, as 2.x does");
    // The job of a key that stopped being a reading key fails without a request (2.x's job skips it; a job has no "skipped").
    let before = t.requests().len();
    let outcome = BalanceSync::new(Scripted(t.clone()), Rc::new(NoPrices), s.api_key_id).run(cx(&db, &clock), vec![Wake::Schedule]).await;
    assert_eq!((outcome, t.requests().len()), (Outcome::Failed(format!("api key {} is not a reading key", s.api_key_id)), before));
    // A key this instance cannot decrypt: the error names no secret.
    db.run(|c, _| { let other = deltabadger::crypto::Cipher::new(&deltabadger::crypto::EncryptionKeys::resolve(&|_| None, "another-instance").map_err(|e| format!("{e:?}"))?);
                    c.execute("UPDATE api_keys SET secret = ?1", [other.encrypt("s3cr3t")]).map_err(|e| e.to_string()) }).await.unwrap();
    let Outcome::Failed(text) = LedgerSync::new(Scripted(t), s.api_key_id).run(cx(&db, &clock), vec![Wake::Schedule]).await else { panic!("an unreadable key must fail the run") };
    assert!(text.contains("unreadable") && !text.contains("s3cr3t"), "{text}");
}

#[tokio::test(flavor = "current_thread")]
async fn any_number_of_orders_wake_one_sync_and_a_replay_stores_nothing_more() {
    let (_dir, db, s) = install();
    let clock = clock();
    let order = |bot_id: i64, transaction_id: i64| Wake::Event(EngineEvent::OrderRecorded { bot_id, transaction_id });
    let t = ScriptedTransport::from_script(&json!({ ACTIVITIES: [ok(json!([interest("i1", "2026-09-01")]))] }));
    let job = LedgerSync::new(Scripted(t.clone()), s.api_key_id);
    assert_eq!(job.run(cx(&db, &clock), vec![order(1, 1), order(1, 2), order(2, 3), Wake::Manual(None)]).await, Outcome::Done);
    assert_eq!((t.requests().len(), one::<i64>(&db, "SELECT count(*) FROM account_transactions").await), (1, 1), "four wakes, one sync");
    // Idempotent: the same wakes replayed (a retry, a run dropped and started again) store nothing more.
    assert_eq!(job.run(cx(&db, &clock), vec![order(1, 1)]).await, Outcome::Done);
    assert_eq!(one::<i64>(&db, "SELECT count(*) FROM account_transactions").await, 1);
    assert_eq!(t.requests()[1].query.iter().find(|(k, _)| *k == "after").map(|(_, v)| v.as_str()), Some("2026-08-30T23:00:00Z"), "from the watermark less 25 h");
}

/// A venue that never answers its second request.
#[derive(Clone)]
struct Hanging(ScriptedTransport);
impl Transport for Hanging {
    async fn send(&self, r: &HttpRequest) -> Result<HttpResponse, TransportError> {
        if self.0.requests().len() == 1 { std::future::pending::<()>().await; }
        self.0.send(r).await
    }
}
struct HangingVenues(ScriptedTransport);
impl Connect for HangingVenues {
    type T = Hanging;
    fn connect(&self, _: &Credentials) -> AlpacaVenue<Hanging> { AlpacaVenue::new(Hanging(self.0.clone()), Urls::for_passphrase(None)) }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_run_dropped_at_its_deadline_leaves_nothing_half_written() {
    let (_dir, db, s) = install();
    let clock = clock();
    let pages = json!({ ACTIVITIES: [ok(Value::Array((0..100).map(|i| interest(&format!("i{i:03}"), "2026-09-01")).collect())), ok(json!([interest("last", "2026-09-02")]))] });
    let t = ScriptedTransport::from_script(&pages);
    let job = LedgerSync::new(HangingVenues(t.clone()), s.api_key_id);
    // As the runner does (2f S-2, R1): the run is dropped at its next await once its deadline has passed.
    assert!(tokio::time::timeout(job.spec().deadline, job.run(cx(&db, &clock), vec![Wake::Schedule])).await.is_err(), "the run never ends on its own");
    assert_eq!(one::<String>(&db, "SELECT (SELECT count(*) FROM account_transactions) || ' ' || coalesce(last_synced_at, 'never') || ' ' || coalesce(last_sync_error, 'none') FROM api_keys").await,
               "0 never none", "the first page is not stored on its own, and the key is as it was");
    // The next run starts over and stores everything.
    let t = ScriptedTransport::from_script(&pages);
    assert_eq!(LedgerSync::new(Scripted(t), s.api_key_id).run(cx(&db, &clock), vec![Wake::Schedule]).await, Outcome::Done);
    assert_eq!(one::<i64>(&db, "SELECT count(*) FROM account_transactions").await, 101);
}

#[tokio::test(flavor = "current_thread")]
async fn a_read_of_the_ledger_past_any_limit_fails_the_run_and_moves_nothing() {
    let (_dir, db, s) = install();
    let untouched = "SELECT (SELECT count(*) FROM account_transactions) || ' rows, watermark ' || coalesce(last_synced_at, 'none') FROM api_keys";
    let item = |id: String| interest(&id, "2026-09-01");
    let page = |ids: std::ops::Range<usize>, last: &str| { let mut p: Vec<Value> = ids.map(|i| item(format!("i{i}"))).collect(); p.push(item(last.into())); ok(Value::Array(p)) };
    let text = |body: String| json!({ "status": 200, "body": body }); // a body as the venue's own bytes
    let repeat = "the ledger's page tokens repeat: nothing was read".to_string();
    let cases: Vec<(&str, Value, String)> = vec![
        ("a page of more items than were asked for", json!({ ACTIVITIES: [ok(Value::Array((0..101).map(|i| item(format!("i{i}"))).collect()))] }),
         "an activities page with more items than were asked for".into()),
        ("a page over the byte limit", json!({ ACTIVITIES: [ok(json!([{ "id": "big", "activity_type": "INT", "net_amount": "1", "date": "2026-09-01", "note": "x".repeat(ledger::MAX_PAGE_BYTES) }]))] }),
         format!("Client::TransientNetworkError: the response body is over {} bytes", ledger::MAX_PAGE_BYTES)),
        ("a page inside the byte limit with more keys than a page may hold",
         json!({ ACTIVITIES: [text(format!("[{{\"id\":\"wide\",{}}}]", (0..12_000).map(|i| format!("\"k{i}\":0")).collect::<Vec<_>>().join(",")))] }),
         "an activities page with more values than one answer may hold".into()),
        ("a page inside the byte limit with one long list",
         json!({ ACTIVITIES: [text(format!("[{{\"id\":\"long\",\"list\":[{}]}}]", vec!["0"; 100_000].join(",")))] }),
         "an activities page with more values than one answer may hold".into()),
        ("page tokens that come round again", json!({ ACTIVITIES: [page(0..99, "token-a"), page(100..199, "token-b"), page(200..299, "token-a")] }), repeat.clone()),
        ("a page token that does not move (2.x fails this one too)", json!({ ACTIVITIES: [page(0..99, "token-a"), page(100..199, "token-a")] }), repeat.clone()),
        ("a short last page that ends on a token already used", json!({ ACTIVITIES: [page(0..99, "token-a"), ok(json!([item("token-a".into())]))] }), repeat.clone()),
        ("a full page whose last activity has no id", json!({ ACTIVITIES: [ok(Value::Array((0..100).map(|i| if i == 99 { json!({ "activity_type": "INT", "net_amount": "1", "date": "2026-09-01" }) } else { item(format!("i{i}")) }).collect()))] }),
         "a full page of the ledger ends with an activity that has no id: nothing was read".into()),
        ("a quantity that underflows a double, unquoted",
         json!({ ACTIVITIES: [text(r#"[{"id":"f","activity_type":"FILL","symbol":"AAPL","side":"buy","qty":1e-999,"price":"1","transaction_time":"2026-09-10T14:30:00Z"}]"#.into())] }),
         "unreadable qty: beyond 10^±40".into()),
    ];
    for (what, script, error) in cases {
        let (_, v) = venue(script);
        let failure = ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap_err();
        assert_eq!((failure.error.as_str(), failure.raised), (error.as_str(), true), "{what}");
        assert_eq!((one::<String>(&db, untouched).await, one::<String>(&db, "SELECT last_sync_error FROM api_keys").await), ("0 rows, watermark none".to_string(), error), "{what}: nothing stored, and the key says why");
    }
    // The job's outcome is what the runner records.
    let clock = clock();
    let job = LedgerSync::new(Scripted(ScriptedTransport::from_script(&json!({ ACTIVITIES: [page(0..99, "token-a"), page(100..199, "token-a")] }))), s.api_key_id);
    assert_eq!(job.run(cx(&db, &clock), vec![Wake::Schedule]).await, Outcome::Failed(repeat));
}

/// A ledger served as Alpaca serves it: ascending, 100 a page, `page_token` the id after which the page starts.
#[derive(Clone)]
struct Paged { activities: Rc<Vec<Value>>, requests: Rc<RefCell<Vec<Query>>>, fail_next: Rc<Cell<bool>> }
type Query = Vec<(String, String)>;
impl Paged {
    fn new(activities: Vec<Value>) -> Self { Self { activities: Rc::new(activities), requests: Rc::default(), fail_next: Rc::default() } }
    fn venue(&self) -> AlpacaVenue<Paged> { AlpacaVenue::new(self.clone(), Urls::for_passphrase(None)) }
    /// (page_token, after) of every request so far.
    fn asked(&self) -> Vec<(Option<String>, Option<String>)> {
        let of = |q: &Query, k: &str| q.iter().find(|(name, _)| name == k).map(|(_, v)| v.clone());
        self.requests.borrow().iter().map(|q| (of(q, "page_token"), of(q, "after"))).collect()
    }
}
impl Transport for Paged {
    async fn send(&self, r: &HttpRequest) -> Result<HttpResponse, TransportError> {
        self.requests.borrow_mut().push(r.query.iter().map(|(k, v)| (k.to_string(), v.clone())).collect());
        if self.fail_next.replace(false) { return Err(TransportError::NotSent("connection refused".into())); }
        let token = r.query.iter().find(|(k, _)| *k == "page_token").map(|(_, v)| v.as_str());
        let from = token.map_or(0, |t| self.activities.iter().position(|a| a["id"] == t).map_or(self.activities.len(), |i| i + 1));
        Ok(HttpResponse { status: 200, body: Value::Array(self.activities.iter().skip(from).take(100).cloned().collect()).to_string() })
    }
}
#[derive(Clone)]
struct PagedVenues(Paged);
impl Connect for PagedVenues {
    type T = Paged;
    fn connect(&self, _: &Credentials) -> AlpacaVenue<Paged> { self.0.venue() }
}

/// Codex round 2, finding 3: a history longer than one run reads is imported over several runs. A run stops at its
/// page cap, stores what it read and records where it stopped; the watermark and the job's success wait for the end.
#[tokio::test(flavor = "current_thread")]
async fn an_import_longer_than_one_run_continues_where_it_stopped_and_ends_as_one_read_would() {
    // 1,050 activities a minute apart; a three-leg split lies across the end of the first run's third page. 2.x merges
    // split legs that are consecutive in one read, so a run does not cut such a group: its last legs wait for the next run.
    let start: chrono::DateTime<chrono::Utc> = "2026-03-01T00:00:00Z".parse().unwrap();
    let leg = |id: &str, qty: &str| json!({ "id": id, "activity_type": "SPLIT", "symbol": "AAPL", "asset_class": "us_equity", "qty": qty, "date": "2026-03-01" });
    let history: Vec<Value> = (0..1_050i64).map(|i| match i {
        298 => leg("cut-remove", "-10"),
        299 => leg("cut-add-1", "15"),
        300 => leg("cut-add-2", "15"),
        _ => json!({ "id": format!("a-{i:04}"), "activity_type": "INT", "net_amount": "0.07", "transaction_time": (start + chrono::Duration::minutes(i)).to_rfc3339() }),
    }).collect();
    let rows = "SELECT count(*) || ' rows; ' || group_concat(tx_id || ' ' || base_amount || ' ' || transacted_at || ' ' || coalesce(description, '-') || ' ' || raw_data, '|') FROM (SELECT * FROM account_transactions ORDER BY id)";
    let key = "SELECT coalesce(last_synced_at, 'none') || ', error ' || coalesce(last_sync_error, 'none') || ', ' || (SELECT count(*) FROM app_configs WHERE key LIKE 'rust_sync.%') || ' import row' FROM api_keys";
    let three_pages = ledger::Limits { pages: 3, runs: 100 };
    let stopped_bot = |c: &Connection, s: Ids| { let bot = bot_that_traded_aapl(c, s); c.execute("UPDATE bots SET status = 2 WHERE id = ?1", [bot]).unwrap(); };

    // One read of the whole ledger, for comparison.
    let (whole_rows, whole_key) = {
        let (_dir, db, s) = install();
        db.run(move |c, _| { stopped_bot(c, s); Ok(()) }).await.unwrap();
        let out = ledger::sync(&db, &Paged::new(history.clone()).venue(), s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
        assert_eq!((out.complete, out.imported), (true, 1_048));
        (one::<String>(&db, rows).await, one::<String>(&db, key).await)
    };
    assert!(whole_rows.starts_with("1048 rows; ") && whole_rows.contains(r#""merged_activity_ids":["cut-remove","cut-add-1","cut-add-2"],"split_ratio":"3:1""#));
    assert_eq!(whole_key, "2026-03-01 17:29:00, error none, 0 import row", "the watermark is the newest activity");

    // The same ledger, three pages a run.
    let (dir, db, s) = install();
    db.run(move |c, _| { stopped_bot(c, s); Ok(()) }).await.unwrap();
    let server = Paged::new(history.clone());
    let clock = clock();
    let job = LedgerSync::new(PagedVenues(server.clone()), s.api_key_id).within(three_pages);
    for (run, stored) in [(1, 298), (2, 596), (3, 896)] {
        assert_eq!(job.run(cx(&db, &clock), vec![Wake::Schedule]).await, Outcome::NothingNew, "run {run}: not yet whole, so no success for Plan 2d to read");
        assert_eq!(one::<i64>(&db, "SELECT count(*) FROM account_transactions").await, stored, "run {run}");
        assert_eq!(one::<String>(&db, key).await, "none, error none, 1 import row", "run {run}: the watermark has not moved");
    }
    assert_eq!(one::<String>(&db, "SELECT json_extract(value, '$.cursor') || ' ' || json_extract(value, '$.stored') FROM app_configs WHERE key = 'rust_sync.ledger:1'").await, "a-0897 896",
               "plain JSON under the key's own name: where the import stopped");
    // The run that reaches the end, an hour on, writes the watermark, removes its record, and is the job's first success.
    let later = FixedClock(clock.now() + chrono::Duration::hours(1));
    assert_eq!(job.run(cx(&db, &later), vec![Wake::Schedule]).await, Outcome::Done);
    // D-GAP-LEDGER-FIRST: it covers what happened up to the import's first run, not its last.
    let read = db.run(|c, _| deltabadger::jobs::state::read(c, jobs::LEDGER_READ, Some("1"))).await.unwrap();
    assert_eq!(read.last_success_at, Some(clock.now()), "the import's start");
    assert_eq!((one::<String>(&db, rows).await, one::<String>(&db, key).await), (whole_rows.clone(), whole_key.clone()), "the rows and the watermark one read stores");
    let asked = server.asked();
    assert_eq!(asked.iter().map(|(token, _)| token.clone()).collect::<Vec<_>>(),
               [None, Some("a-0099".into()), Some("a-0199".into()), Some("a-0297".into()), Some("a-0397".into()), Some("a-0497".into()), Some("a-0597".into()), Some("a-0697".into()),
                Some("a-0797".into()), Some("a-0897".into()), Some("a-0997".into())], "each run goes on from the last id the run before it stored: the first from before the split's legs");
    assert!(asked.iter().all(|(_, after)| after.is_none()), "a first import asks for the whole history on every run");
    assert!(write_lock_is_free(dir.path()));
    // And a run after the import is an ordinary incremental one (with the jobs' own cap: this ledger's last 25 hours
    // are more than three pages).
    let before = server.asked().len();
    assert_eq!(LedgerSync::new(PagedVenues(server.clone()), s.api_key_id).run(cx(&db, &clock), vec![Wake::Schedule]).await, Outcome::Done);
    assert_eq!(server.asked()[before], (None, Some("2026-02-28T16:29:00Z".to_string())), "from the watermark less 25 h");
    assert_eq!((one::<String>(&db, rows).await, one::<String>(&db, key).await), (whole_rows.clone(), whole_key.clone()));

    // A run that fails in the middle of an import leaves the record: the next run goes on from the same place.
    let (_dir, db, s) = install();
    let server = Paged::new(history.clone());
    let venue = server.venue();
    assert!(!ledger::sync_within(&db, &venue, s.api_key_id, &paper(), &clock, three_pages).await.unwrap().unwrap().complete);
    server.fail_next.set(true);
    let failure = ledger::sync_within(&db, &venue, s.api_key_id, &paper(), &clock, three_pages).await.unwrap().unwrap_err();
    assert!(failure.raised && failure.error.starts_with("Client::TransientNetworkError"), "{failure:?}");
    assert_eq!(one::<i64>(&db, "SELECT count(*) FROM app_configs WHERE key = 'rust_sync.ledger:1'").await, 1);
    assert!(!ledger::sync_within(&db, &venue, s.api_key_id, &paper(), &clock, three_pages).await.unwrap().unwrap().complete);
    assert_eq!(server.asked()[3..5].iter().map(|(token, _)| token.clone()).collect::<Vec<_>>(), [Some("a-0297".to_string()), Some("a-0297".to_string())], "the failed request, then the same one again");
    // A run dropped between two units of a slice (a stop, a crash) has recorded nothing new: the next run reads the
    // slice again, finds its stored rows duplicates, and goes on.
    {
        let (credentials, stored) = (paper(), |dir: &Path| Connection::open(dir.join("production.sqlite3")).unwrap().query_row("SELECT count(*) FROM account_transactions", [], |r| r.get::<_, i64>(0)).unwrap());
        let (dir2, db2, s2) = install();
        let server = Paged::new(history.clone());
        let venue = server.venue();
        {
            let run = ledger::sync_within(&db2, &venue, s2.api_key_id, &credentials, &clock, three_pages);
            let first_unit = async { while stored(dir2.path()) < 100 { tokio::time::sleep(std::time::Duration::from_millis(5)).await; } };
            tokio::select! { _ = run => panic!("the run ended before it was dropped"), () = first_unit => {} }
        }
        assert_eq!(one::<String>(&db2, "SELECT json_extract(value, '$.runs') || ' run, cursor [' || json_extract(value, '$.cursor') || ']' FROM app_configs WHERE key LIKE 'rust_sync.%'").await, "1 run, cursor []",
                   "the run is counted, and no slice is recorded that was not stored whole");
        let mut runs = 0;
        while !ledger::sync_within(&db2, &venue, s2.api_key_id, &credentials, &clock, three_pages).await.unwrap().unwrap().complete { runs += 1; }
        assert_eq!((runs, one::<i64>(&db2, "SELECT count(*) FROM account_transactions").await), (3, 1_048));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn an_import_that_ends_exactly_at_the_cap_and_one_v2_overtook_both_end_well() {
    let item = |i: usize| interest(&format!("e-{i:03}"), "2026-09-01");
    let three_pages = ledger::Limits { pages: 3, runs: 100 };
    // Exactly three full pages: the run cannot know the ledger ends there, so it stops at its cap; the next run asks
    // once more, gets nothing, and finishes.
    let (_dir, db, s) = install();
    let server = Paged::new((0..300).map(item).collect());
    let venue = server.venue();
    let first = ledger::sync_within(&db, &venue, s.api_key_id, &paper(), &clock(), three_pages).await.unwrap().unwrap();
    assert_eq!((first.complete, first.imported, first.watermark), (false, 300, None));
    assert_eq!(one::<String>(&db, "SELECT coalesce(last_synced_at, 'none') FROM api_keys").await, "none");
    let second = ledger::sync_within(&db, &venue, s.api_key_id, &paper(), &clock(), three_pages).await.unwrap().unwrap();
    assert_eq!((second.complete, second.imported, second.duplicates), (true, 0, 0));
    assert_eq!(server.asked().last(), Some(&(Some("e-299".to_string()), None)), "one request, from the last id");
    assert_eq!(one::<String>(&db, "SELECT last_synced_at || ' ' || (SELECT count(*) FROM app_configs WHERE key LIKE 'rust_sync.%') FROM api_keys").await, "2026-09-01 00:00:00 0");
    assert_eq!((ledger::MAX_PAGES, ledger::MAX_ACTIVITIES), (500, 50_000), "the jobs' own cap: a ledger of exactly 50,000 activities takes two runs");

    // After a handback: 2.x syncs from the public watermark (an unfinished import has not moved it), reads what Rust
    // stored as duplicates, and writes its own watermark. The record Rust left is then about another state of the
    // key: the next Rust run ignores it, starts from the watermark as any sync does, and removes it.
    let (_dir, db, s) = install();
    let server = Paged::new((0..450).map(item).collect());
    let venue = server.venue();
    assert!(!ledger::sync_within(&db, &venue, s.api_key_id, &paper(), &clock(), three_pages).await.unwrap().unwrap().complete);
    assert_eq!(one::<String>(&db, "SELECT coalesce(last_synced_at, 'none') || ' ' || (SELECT count(*) FROM app_configs WHERE key = 'rust_sync.ledger:1') FROM api_keys").await, "none 1",
               "what 2.x finds: no watermark, so it reads the whole ledger");
    db.run(|c, _| c.execute("UPDATE api_keys SET last_synced_at = '2026-09-01 00:00:00'", []).map_err(|e| e.to_string())).await.unwrap(); // 2.x's own sync
    let before = server.asked().len();
    let after_v2 = ledger::sync_within(&db, &venue, s.api_key_id, &paper(), &clock(), three_pages).await.unwrap().unwrap();
    assert_eq!(server.asked()[before], (None, Some("2026-08-30T23:00:00Z".to_string())), "no page token; from 2.x's watermark less 25 h");
    assert_eq!((after_v2.complete, one::<i64>(&db, "SELECT count(*) FROM app_configs WHERE key LIKE 'rust_sync.%'").await), (false, 1), "450 activities are again more than three pages: a new import, recorded anew");
    let done = ledger::sync_within(&db, &venue, s.api_key_id, &paper(), &clock(), three_pages).await.unwrap().unwrap();
    assert_eq!((done.complete, one::<i64>(&db, "SELECT count(*) FROM account_transactions").await, one::<i64>(&db, "SELECT count(*) FROM app_configs WHERE key LIKE 'rust_sync.%'").await), (true, 450, 0));

    // Codex round 4, finding 6: an ignored record goes with the first run that completes, also one that has nothing
    // to write: the venue returns nothing new, the watermark stays, and the key has no error to clear.
    let records = "SELECT count(*) FROM app_configs WHERE key LIKE 'rust_sync.%'";
    let (_dir, db, s) = install();
    assert!(!ledger::sync_within(&db, &Paged::new((0..450).map(item).collect()).venue(), s.api_key_id, &paper(), &clock(), three_pages).await.unwrap().unwrap().complete);
    db.run(|c, _| c.execute("UPDATE api_keys SET last_synced_at = '2026-09-01 00:00:00'", []).map_err(|e| e.to_string())).await.unwrap(); // 2.x's own sync
    let before = one::<String>(&db, "SELECT last_synced_at || ' ' || updated_at || ' ' || coalesce(last_sync_error, 'none') FROM api_keys").await;
    let (_, empty) = crate::venue(json!({ ACTIVITIES: [ok(json!([]))] }));
    let idle = ledger::sync(&db, &empty, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    assert_eq!((idle.complete, idle.imported, one::<i64>(&db, records).await), (true, 0, 0), "an idle run still removes the record it ignored");
    assert_eq!(one::<String>(&db, "SELECT last_synced_at || ' ' || updated_at || ' ' || coalesce(last_sync_error, 'none') FROM api_keys").await, before, "and writes nothing to the key");
    // A row under the import's name that is not this port's JSON is ignored and removed the same way; a run that
    // fails leaves it for the run that completes.
    db.run(|c, _| c.execute("INSERT INTO app_configs (key, value, created_at, updated_at) VALUES ('rust_sync.ledger:1', 'not json', '2026-09-01', '2026-09-01')", []).map_err(|e| e.to_string())).await.unwrap();
    let (_, failing) = crate::venue(json!({ ACTIVITIES: [json!({ "status": 500, "body": { "message": "internal server error" } })] }));
    assert!(ledger::sync(&db, &failing, s.api_key_id, &paper(), &clock()).await.unwrap().is_err());
    assert_eq!(one::<i64>(&db, records).await, 1);
    assert!(ledger::sync(&db, &empty, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap().complete);
    assert_eq!(one::<i64>(&db, records).await, 0);
}

/// The ledger, the key and the bots' counters: what an import over several runs must leave as one read leaves them.
async fn ledger_state(db: &Db) -> String {
    one::<String>(db, "SELECT (SELECT count(*) || ' rows; ' || coalesce(group_concat(coalesce(tx_id, '-') || ' ' || base_amount || ' ' || transacted_at || ' ' || coalesce(description, '-') || ' ' || raw_data, '|'), '') \
                       FROM (SELECT * FROM account_transactions ORDER BY id)) || ' / watermark ' || coalesce(last_synced_at, 'none') || ', error ' || coalesce(last_sync_error, 'none') || ', ' || \
                       (SELECT count(*) FROM app_configs WHERE key LIKE 'rust_sync.%') || ' import row, counters ' || (SELECT coalesce(group_concat(restatement_generation), '') FROM bots) FROM api_keys").await
}

/// Imports `history` in one read, and again at `pages` pages a run on a second install (a stopped bot that traded AAPL
/// on both). Returns the state one read leaves, the state the runs leave, the rows after the first run, and what each
/// run asked for.
async fn one_read_and_capped(history: &[Value], pages: usize) -> (String, String, i64, Vec<Vec<Option<String>>>) {
    let stopped_bot = |c: &Connection, s: Ids| { let bot = bot_that_traded_aapl(c, s); c.execute("UPDATE bots SET status = 2 WHERE id = ?1", [bot]).unwrap(); };
    let (_dir, db, s) = install();
    db.run(move |c, _| { stopped_bot(c, s); Ok(()) }).await.unwrap();
    assert!(ledger::sync(&db, &Paged::new(history.to_vec()).venue(), s.api_key_id, &paper(), &clock()).await.unwrap().unwrap().complete);
    let whole = ledger_state(&db).await;

    let (_dir, db, s) = install();
    db.run(move |c, _| { stopped_bot(c, s); Ok(()) }).await.unwrap();
    let server = Paged::new(history.to_vec());
    let venue = server.venue();
    let (mut asked, mut first_run_rows) = (vec![], None);
    loop {
        let from = server.asked().len();
        let out = ledger::sync_within(&db, &venue, s.api_key_id, &paper(), &clock(), ledger::Limits { pages, runs: 100 }).await.unwrap().unwrap();
        asked.push(server.asked()[from..].iter().map(|(token, _)| token.clone()).collect());
        first_run_rows.get_or_insert(one::<i64>(&db, "SELECT count(*) FROM account_transactions").await);
        if out.complete { break; }
        assert!(asked.len() < 20, "the import does not end");
    }
    (whole, ledger_state(&db).await, first_run_rows.unwrap_or_default(), asked)
}

/// Codex round 4, findings 1 and 2: a run that stops at its cap stops where 2.x's grouping allows. 2.x merges split
/// legs that are neighbours after it has dropped the cancelled activities, so the stop is decided on that sequence;
/// only the group the run ends in waits for the next run; and a run that holds nothing but one group reads on to its end.
#[tokio::test(flavor = "current_thread")]
async fn a_capped_run_reconciles_split_legs_and_always_moves_on() {
    let ints = |prefix: &str, n: usize| -> Vec<Value> { (0..n).map(|i| interest(&format!("{prefix}-{i:03}"), "2026-09-01")).collect() };
    let leg = |id: &str, symbol: &str, qty: &str, date: &str| json!({ "id": id, "activity_type": "SPLIT", "symbol": symbol, "qty": qty, "date": date });
    let cancelled = |id: &str, kind: &str| json!({ "id": id, "activity_type": kind, "symbol": "AAPL", "asset_class": "us_equity", "qty": "999", "net_amount": "1", "date": "2026-09-15", "status": "canceled" });
    let cancelled_fill = json!({ "id": "c-fill", "activity_type": "FILL", "symbol": "AAPL", "side": "buy", "qty": "1", "price": "1", "transaction_time": "2026-09-15T14:30:00Z", "status": "canceled" });
    let day = "2026-09-15";
    // The cap falls after the hundredth activity. `before` INTs, then the activities around it, then five more INTs.
    let around = |before: usize, middle: Vec<Value>| -> Vec<Value> { ints("i", before).into_iter().chain(middle).chain(ints("z", 5)).collect() };
    let merged = r#""merged_activity_ids":["s-remove","s-add"],"split_ratio":"2:1""#;

    // Finding 1, as Codex gave it: the run ends `SPLIT -10`, a cancelled INT; the next begins `SPLIT +20`.
    let (whole, capped, first_run, asked) = one_read_and_capped(&around(98, vec![leg("s-remove", "AAPL", "-10", day), cancelled("c-1", "INT"), leg("s-add", "AAPL", "20", day)]), 1).await;
    assert_eq!(capped, whole);
    assert!(whole.starts_with("104 rows; ") && whole.contains("s-remove 10 2026-09-15 00:00:00 Split (AAPL) 2:1 ") && whole.contains(merged) && whole.ends_with("counters 1"), "one row of +10, 2:1, one bump: {whole}");
    assert_eq!((first_run, &asked[1][0]), (98, &Some("i-097".to_string())), "the first run leaves the leg and the cancelled activity after it; the second starts before the leg");

    // Its neighbours. Each must end as one read ends; what one read stores is said beside it.
    let cases: Vec<(&str, usize, Vec<Value>, &str)> = vec![
        ("other dropped kinds between the legs, on both sides of the cap", 97,
         vec![leg("s-remove", "AAPL", "-10", day), cancelled("c-1", "DIV"), cancelled("c-2", "ZZZ"), cancelled("c-3", "CSD"), leg("s-add", "AAPL", "20", day)], merged),
        ("a cancelled split leg between the legs: dropped, so it is no leg", 98,
         vec![leg("s-remove", "AAPL", "-10", day), cancelled("c-1", "SPLIT"), leg("s-add", "AAPL", "20", day)], merged),
        ("the cap between two legs with nothing between them", 99, vec![leg("s-remove", "AAPL", "-10", day), leg("s-add", "AAPL", "20", day)], merged),
        ("three legs, cancelled activities among them, the cap after the second", 96,
         vec![leg("s-remove", "AAPL", "-10", day), cancelled("c-1", "INT"), leg("s-add", "AAPL", "15", day), cancelled("c-2", "FEE"), leg("s-add-2", "AAPL", "15", day)],
         r#""merged_activity_ids":["s-remove","s-add","s-add-2"],"split_ratio":"3:1""#),
        ("a cancelled FILL between the legs: retained, but no longer separates the split", 98,
         vec![leg("s-remove", "AAPL", "-10", day), cancelled_fill.clone(), leg("s-add", "AAPL", "20", day)], merged),
        ("another symbol's leg between them", 98, vec![leg("s-remove", "AAPL", "-10", day), leg("k-remove", "KLAC", "-5", day), leg("s-add", "AAPL", "20", day)], merged),
        ("the same symbol on the next date", 99, vec![leg("s-remove", "AAPL", "-10", day), leg("s-add", "AAPL", "20", "2026-09-16")], "s-add 20 2026-09-16 00:00:00 Split (AAPL) "),
        ("a cancelled activity as the last of the run, after an ordinary one", 99, vec![cancelled("c-1", "INT"), leg("s-remove", "AAPL", "-10", day), leg("s-add", "AAPL", "20", day)], merged),
    ];
    for (what, before, middle, stored) in cases {
        let (whole, capped, _, _) = one_read_and_capped(&around(before, middle), 1).await;
        if what.starts_with("a cancelled FILL") || what == "another symbol's leg between them" {
            // D-ALPACA-SPLIT-GROUPING: the capped read updates a partial group. The
            // final rows match one read; the two committed versions each invalidate metrics.
            assert!(capped.ends_with("counters 2") && whole.ends_with("counters 1"));
            assert_eq!(capped.trim_end_matches("counters 2"),whole.trim_end_matches("counters 1"),"{what}");
        } else { assert_eq!(capped, whole, "{what}"); }
        assert!(whole.contains(stored), "{what}: {whole}");
    }

    // Finding 2: a full page of complete splits of different symbols. Only the last pair waits; the run stores the rest.
    let pairs: Vec<Value> = (0..50).flat_map(|i| [leg(&format!("p{i:02}-remove"), &format!("S{i:02}"), "-1", day), leg(&format!("p{i:02}-add"), &format!("S{i:02}"), "2", day)]).collect();
    let (whole, capped, first_run, asked) = one_read_and_capped(&pairs.iter().cloned().chain(ints("z", 30)).collect::<Vec<_>>(), 1).await;
    assert_eq!(capped, whole);
    assert!(whole.starts_with("80 rows; "), "{whole}");
    assert_eq!((first_run, asked.len(), &asked[1][0]), (49, 2, &Some("p48-add".to_string())), "49 splits stored by the first run; the fiftieth read again by the second");
    // The same when the whole ledger is such pages, and it ends on one.
    let (whole, capped, _, asked) = one_read_and_capped(&pairs.iter().cloned().chain(pairs.iter().map(|l| { let mut l = l.clone(); l["id"] = json!(format!("q{}", l["id"].as_str().unwrap())); l["date"] = json!("2026-09-16"); l })).collect::<Vec<_>>(), 1).await;
    assert_eq!(capped, whole);
    assert!(whole.starts_with("100 rows; ") && asked.len() == 3, "{} runs: {whole}", asked.len());

    // One split larger than a run: the run that holds nothing else reads on to its end, and stops after it.
    let long: Vec<Value> = std::iter::once(leg("l-remove", "AAPL", "-100", day)).chain((1..120).map(|i| leg(&format!("l-add-{i:03}"), "AAPL", "1", day))).collect();
    let (whole, capped, first_run, asked) = one_read_and_capped(&ints("i", 50).into_iter().chain(long).chain(ints("z", 80)).collect::<Vec<_>>(), 1).await;
    assert_eq!(capped, whole);
    assert!(whole.starts_with("131 rows; ") && whole.contains("l-remove 19 2026-09-15 00:00:00 Split (AAPL) 25:21 ") && whole.ends_with("counters 1"), "{}", whole.split('|').filter(|row| row.contains("l-remove") || row.contains("counters")).map(|row| row.chars().take(300).collect::<String>()).collect::<Vec<_>>().join(" ... "));
    assert_eq!((first_run, asked.iter().map(Vec::len).collect::<Vec<_>>()), (50, vec![1, 2, 1]), "the second run reads a second page for the sake of the split; the third finds the end");
    assert_eq!(asked[1], [Some("i-049".to_string()), Some("l-add-099".to_string())]);
}

/// Codex rounds 4 and 5: a run reads past its pages only to finish the one split it holds nothing but, and within one
/// bound: five more pages at most, whatever they hold, and the split at most 500 legs, checked on every page it
/// appends. Past it the run fails; every run of an import is counted when it starts, the first too, so an import that
/// keeps failing is ended after its runs, not retried for ever.
#[tokio::test(flavor = "current_thread")]
async fn a_split_too_long_for_a_run_fails_it_and_the_import_is_ended_after_its_runs() {
    let too_long = "a split longer than a run of the ledger import may read on for: nothing was read";
    let legs = |n: usize| (0..n).map(|i| json!({ "id": format!("leg-{i:03}"), "activity_type": "SPLIT", "symbol": "AAPL", "asset_class": "us_equity", "qty": if i == 0 { "-1000" } else { "1" }, "date": "2026-09-15" }));
    let state = "SELECT (SELECT count(*) FROM account_transactions) || ' rows, watermark ' || coalesce(last_synced_at, 'none') || ', runs ' || \
                 coalesce((SELECT json_extract(value, '$.runs') FROM app_configs WHERE key = 'rust_sync.ledger:1'), 'no record') || ', error ' || coalesce(last_sync_error, 'none') FROM api_keys";
    assert_eq!((ledger::MAX_SPLIT_LEGS, ledger::MAX_READ_ON_PAGES), (500, 5));
    let one_page = ledger::Limits { pages: 1, runs: 4 };
    // Codex round 5's three ledgers, at one page a run, and one that never ends: each run fails within its five extra
    // pages, stores nothing, and is counted.
    let cancelled = |i: usize| json!({ "id": format!("c-{i:06}"), "activity_type": "INT", "net_amount": "1", "date": "2026-09-15", "status": "canceled" });
    let cases: Vec<(&str, Vec<Value>, usize)> = vec![
        ("550 legs of one split, and nothing after them (a short last page)", legs(550).collect(), 6),
        ("550 legs, then 50 other activities on the same page", legs(550).chain((0..50).map(|i| interest(&format!("z-{i:03}"), "2026-09-16"))).collect(), 6),
        ("one leg, then 100,000 cancelled activities (2.x drops them, so the split never ends)", legs(1).chain((0..100_000).map(cancelled)).collect(), 6),
        ("700 legs", legs(700).collect(), 6),
    ];
    for (what, ledger, requests) in cases {
        let (_dir, db, s) = install();
        let server = Paged::new(ledger);
        let failure = ledger::sync_within(&db, &server.venue(), s.api_key_id, &paper(), &clock(), one_page).await.unwrap().unwrap_err();
        assert_eq!((failure.error.as_str(), failure.raised, server.asked().len()), (too_long, true, requests), "{what}: the run's page and five more");
        assert_eq!(one::<String>(&db, state).await, format!("0 rows, watermark none, runs 1, error {too_long}"), "{what}: nothing stored, and the run counted");
    }
    // Just inside the bound: 500 legs are read to their end.
    let (_dir, db, s) = install();
    let out = ledger::sync_within(&db, &Paged::new(legs(500).chain((0..30).map(|i| interest(&format!("z-{i:03}"), "2026-09-16"))).collect()).venue(), s.api_key_id, &paper(), &clock(), one_page).await.unwrap().unwrap();
    assert_eq!((out.complete, out.imported), (true, 31));
    assert_eq!(one::<String>(&db, state).await, "31 rows, watermark 2026-09-16 00:00:00, runs no record, error none", "a run that completes removes its count");

    // An import that fails before it ever stored a slice: the first attempt is counted too, and the import is ended at
    // its last run.
    let (_dir, db, s) = install();
    let venue = Paged::new(legs(700).collect()).venue();
    for run in 1..=4 {
        let failure = ledger::sync_within(&db, &venue, s.api_key_id, &paper(), &clock(), one_page).await.unwrap().unwrap_err();
        assert_eq!(failure.error, too_long, "run {run}");
        assert_eq!(one::<String>(&db, state).await, format!("0 rows, watermark none, runs {run}, error {too_long}"), "run {run}");
    }
    let gave_up = "the ledger import did not end within its runs: it was stopped, and starts again at the next sync";
    assert_eq!(ledger::sync_within(&db, &venue, s.api_key_id, &paper(), &clock(), one_page).await.unwrap().unwrap_err().error, gave_up);
    assert_eq!(one::<String>(&db, state).await, format!("0 rows, watermark none, runs no record, error {gave_up}"));

    // The split lies behind fifty other activities: the first run stores those, and every later run fails at the split.
    let (_dir, db, s) = install();
    let server = Paged::new((0..50).map(|i| interest(&format!("i-{i:03}"), "2026-09-01")).chain(legs(700)).collect());
    let venue = server.venue();
    let limits = one_page;
    assert!(!ledger::sync_within(&db, &venue, s.api_key_id, &paper(), &clock(), limits).await.unwrap().unwrap().complete);
    assert_eq!(one::<String>(&db, state).await, "50 rows, watermark none, runs 1, error none");
    for run in 2..=4 {
        let failure = ledger::sync_within(&db, &venue, s.api_key_id, &paper(), &clock(), limits).await.unwrap().unwrap_err();
        assert_eq!(failure.error, too_long, "run {run}");
        assert_eq!(one::<String>(&db, state).await, format!("50 rows, watermark none, runs {run}, error {too_long}"), "run {run}: a failed run is a counted run");
    }
    let gave_up = "the ledger import did not end within its runs: it was stopped, and starts again at the next sync";
    let failure = ledger::sync_within(&db, &venue, s.api_key_id, &paper(), &clock(), limits).await.unwrap().unwrap_err();
    assert_eq!((failure.error.as_str(), failure.raised), (gave_up, true));
    assert_eq!(one::<String>(&db, state).await, format!("50 rows, watermark none, runs no record, error {gave_up}"), "the import is ended: no record, the watermark where it was");
    // A run dropped before it stored anything is counted too.
    let (_dir, db, s) = install();
    let server = Paged::new((0..250).map(|i| interest(&format!("i-{i:03}"), "2026-09-01")).collect());
    let venue = server.venue();
    assert!(!ledger::sync_within(&db, &venue, s.api_key_id, &paper(), &clock(), limits).await.unwrap().unwrap().complete);
    {
        let (credentials, clock) = (paper(), clock());
        let run = ledger::sync_within(&db, &venue, s.api_key_id, &credentials, &clock, limits);
        let counted = async { while one::<String>(&db, state).await != "100 rows, watermark none, runs 2, error none" { tokio::time::sleep(std::time::Duration::from_millis(2)).await; } };
        tokio::select! { _ = run => panic!("the run ended before it was dropped"), () = counted => {} }
    }
    assert!(one::<String>(&db, state).await.contains("runs 2"));
}

/// Codex round 3, finding 7: an import that goes round, over more than one run, is stopped. Each run remembers where
/// every earlier run of the import stopped; and an import has a stated number of runs.
#[tokio::test(flavor = "current_thread")]
async fn an_import_that_goes_round_or_does_not_end_is_stopped_and_says_so() {
    /// A ledger of seven full pages that then starts again from the first: a cycle no single run of three pages sees.
    #[derive(Clone)]
    struct Round { tokens: Rc<RefCell<Vec<Option<String>>>>, endless: bool }
    impl Transport for Round {
        async fn send(&self, r: &HttpRequest) -> Result<HttpResponse, TransportError> {
            let token = r.query.iter().find(|(k, _)| *k == "page_token").map(|(_, v)| v.clone());
            self.tokens.borrow_mut().push(token.clone());
            // The page after token "p<n>-99": page n + 1, or with `endless` false page (n + 1) mod 7.
            let after = token.and_then(|t| t.strip_prefix('p')?.split('-').next()?.parse::<usize>().ok()).map_or(0, |n| n + 1);
            let page = if self.endless { after } else { after % 7 };
            Ok(HttpResponse { status: 200, body: Value::Array((0..100).map(|i| interest(&format!("p{page}-{i:02}"), "2026-09-01")).collect()).to_string() })
        }
    }
    let state = "SELECT (SELECT count(*) FROM account_transactions) || ' rows, watermark ' || coalesce(last_synced_at, 'none') || ', ' || \
                 (SELECT count(*) FROM app_configs WHERE key LIKE 'rust_sync.%') || ' import row, error ' || coalesce(last_sync_error, 'none') FROM api_keys";
    let (_dir, db, s) = install();
    let round = Round { tokens: Rc::default(), endless: false };
    let venue = AlpacaVenue::new(round.clone(), Urls::for_passphrase(None));
    let limits = ledger::Limits { pages: 3, runs: 100 };
    // Pages 0-2, 3-5, then 6, 0 and 1 again: no token repeats inside a run, and the third run stops where no run stopped before.
    for (run, rows) in [(1, 300), (2, 600), (3, 700)] {
        let out = ledger::sync_within(&db, &venue, s.api_key_id, &paper(), &clock(), limits).await.unwrap().unwrap();
        assert!(!out.complete, "run {run}");
        assert_eq!(one::<String>(&db, state).await, format!("{rows} rows, watermark none, 1 import row, error none"), "run {run}");
    }
    assert_eq!(one::<String>(&db, "SELECT json_extract(value, '$.runs') || ' runs, ' || json_extract(value, '$.pages') || ' pages, stops ' || json_extract(value, '$.cursors') FROM app_configs WHERE key LIKE 'rust_sync.%'").await,
               r#"3 runs, 9 pages, stops ["p2-99","p5-99","p1-99"]"#);
    // The fourth run reads page 2 again, whose last id is where the first run stopped: the import is going round.
    let stopped = "the ledger import met a page token it had already passed: it was stopped, and starts again at the next sync";
    let failure = ledger::sync_within(&db, &venue, s.api_key_id, &paper(), &clock(), limits).await.unwrap().unwrap_err();
    assert_eq!((failure.error.as_str(), failure.raised), (stopped, true));
    assert_eq!(one::<String>(&db, state).await, format!("700 rows, watermark none, 0 import row, error {stopped}"), "the record is gone, the watermark is where it was, the key says why");
    // And the job's outcome is what the runner records.
    let clock = clock();
    let job = |transport: Round| {
        #[derive(Clone)]
        struct Venues(Round);
        impl Connect for Venues {
            type T = Round;
            fn connect(&self, _: &Credentials) -> AlpacaVenue<Round> { AlpacaVenue::new(self.0.clone(), Urls::for_passphrase(None)) }
        }
        LedgerSync::new(Venues(transport), s.api_key_id)
    };
    // A ledger that never ends and never repeats: the import is given up after its runs.
    let (_dir, db, s2) = install();
    let endless = job(Round { tokens: Rc::default(), endless: true }).within(ledger::Limits { pages: 1, runs: 3 });
    for run in 1..=3 { assert_eq!(endless.run(cx(&db, &clock), vec![Wake::Schedule]).await, Outcome::NothingNew, "run {run}"); }
    let gave_up = "the ledger import did not end within its runs: it was stopped, and starts again at the next sync";
    assert_eq!(endless.run(cx(&db, &clock), vec![Wake::Schedule]).await, Outcome::Failed(gave_up.into()));
    assert_eq!(one::<String>(&db, state).await, format!("300 rows, watermark none, 0 import row, error {gave_up}"));
    assert_eq!((s2.api_key_id, ledger::MAX_IMPORT_RUNS, ledger::Limits::RUN.runs), (s.api_key_id, 100, 100));
}

#[tokio::test(flavor = "current_thread")]
async fn a_malformed_balance_answer_fails_the_sync_and_removes_nothing() {
    let (_dir, db, s) = install();
    let (_, v) = venue(balances_script());
    assert_eq!(balances::sync(&db, &v, &NoPrices, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap().synced, 3);
    let state = "SELECT (SELECT group_concat(asset_id || ':' || free || ':' || coalesce(usd_value, 'none') || ':' || synced_at, ' ') FROM exchange_account_balances) || ' at ' || balances_synced_at FROM api_keys";
    let before: String = one(&db, state).await;
    let later = FixedClock("2026-09-21T02:30:00Z".parse().unwrap());
    let good_account = json!({ "cash": "100.5" });
    let aapl = json!([{ "symbol": "AAPL", "asset_class": "us_equity", "qty": "2", "qty_available": "2" }]);
    let cases: Vec<(&str, Value, Value, Value, String)> = vec![
        ("a position that is no object", good_account.clone(), json!([5]), json!({}), "unreadable position".into()),
        ("a quantity past the caps", good_account.clone(), json!([{ "symbol": "AAPL", "asset_class": "us_equity", "qty": "1e400", "qty_available": "1e400" }]), json!({}), "unreadable qty: beyond 10^±40".into()),
        ("a quantity that is no number", good_account.clone(), json!([{ "symbol": "AAPL", "asset_class": "us_equity", "qty": "many", "qty_available": "many" }]), json!({}), "unreadable qty: not a plain decimal number".into()),
        ("cash past the caps", json!({ "cash": "9".repeat(70) }), aapl.clone(), json!({}), "unreadable cash: more than 64 significant digits".into()),
        ("cash that is no number", json!({ "cash": true }), aapl.clone(), json!({}), "unreadable cash: not a number".into()),
        ("an account that is a list", json!([{ "cash": "1" }]), aapl.clone(), json!({}), "unreadable account".into()),
        ("a snapshot that is no object", good_account.clone(), aapl.clone(), json!({ "AAPL": 5 }), "unreadable snapshot for AAPL".into()),
        ("more positions than one run holds", good_account.clone(), Value::Array(vec![aapl[0].clone(); balances::MAX_POSITIONS + 1]), json!({}), "more than 5000 positions".into()),
        ("a million empty positions inside the byte limit", good_account.clone(), json!(format!("[{}]", vec!["[]"; 1_300_000].join(","))), json!({}), "more than 5000 positions".into()),
        ("one position with more keys than an answer may hold", good_account.clone(),
         json!(format!("[{{\"symbol\":\"AAPL\",\"qty\":\"2\",{}}}]", (0..200_000).map(|i| format!("\"k{i}\":0")).collect::<Vec<_>>().join(","))), json!({}),
         "positions with more values than one answer may hold".into()),
        ("a quantity that underflows a double, unquoted (a double reads it as 0, which would drop the holding)", good_account.clone(),
         json!(r#"[{"symbol":"AAPL","asset_class":"us_equity","qty":1e-999,"qty_available":1e-999}]"#), json!({}), "unreadable qty: beyond 10^±40".into()),
        ("cash that underflows a double, unquoted", json!(r#"{"cash":1e-999}"#), aapl.clone(), json!({}), "unreadable cash: beyond 10^±40".into()),
        ("an account answer over the byte limit", json!({ "cash": "1", "note": "x".repeat(balances::MAX_ACCOUNT_BYTES) }), aapl.clone(), json!({}),
         "Client::TransientNetworkError: the response body is over 65536 bytes".into()),
    ];
    for (what, account, positions, snapshots, error) in cases {
        let (_, v) = venue(json!({ "GET /v2/account": [ok(account)], "GET /v2/positions": [ok(positions)], "GET /v2/stocks/snapshots": [ok(snapshots)] }));
        let failure = balances::sync(&db, &v, &NoPrices, s.api_key_id, &paper(), &later).await.unwrap().unwrap_err();
        assert_eq!((failure.error.as_str(), failure.raised), (error.as_str(), false), "{what}");
        assert_eq!(one::<String>(&db, state).await, before, "{what}: every balance is as it was, and the key's clock did not move");
        assert_eq!(one::<i64>(&db, "SELECT status FROM api_keys").await, 1, "{what}: the key is not condemned for an answer this port refuses");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn an_unreadable_snapshot_price_updates_holdings_and_keeps_the_last_price() {
    for value in [json!("NaN"), json!("Infinity"), json!("-Infinity"), json!("garbage"), json!("1e400"), json!(true), json!({})] {
        let (_dir, db, s) = install();
        let (_, v) = venue(balances_script());
        balances::sync(&db, &v, &NoPrices, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
        let (_, v) = venue(json!({
            "GET /v2/account": [ok(json!({ "cash": "100" }))],
            "GET /v2/positions": [ok(json!([{ "symbol": "AAPL", "asset_class": "us_equity", "qty": "2", "qty_available": "2" }]))],
            "GET /v2/stocks/snapshots": [ok(json!({ "AAPL": { "latestTrade": { "p": value } } }))]
        }));
        let later = FixedClock("2026-09-21T02:30:00Z".parse().unwrap());
        let summary = balances::sync(&db, &v, &NoPrices, s.api_key_id, &paper(), &later).await.unwrap().unwrap();
        assert_eq!((summary.synced, summary.priced_fresh, summary.priced_stale), (2, 1, 1), "{value}");
        assert_eq!(one::<f64>(&db, "SELECT usd_value FROM exchange_account_balances WHERE asset_id = (SELECT id FROM assets WHERE symbol = 'AAPL')").await, 455.04);
        assert_eq!(one::<String>(&db, "SELECT priced_at FROM exchange_account_balances WHERE asset_id = (SELECT id FROM assets WHERE symbol = 'AAPL')").await, "2026-09-20 02:00:00");
    }
}

/// Run by the test below, as a child process, so that what the sync prints can be read.
#[tokio::test(flavor = "current_thread")]
async fn log_probe_child() {
    if std::env::var("D2A_LOG_PROBE").is_err() { return; }
    let (_dir, db, s) = install();
    // The key's own secret as an activity id (an activity that cannot be saved: no symbol), and the key's own id as the
    // page token an unfinished import stops at.
    let secret_id = format!("{}-0123456789abcdefghij", paper().secret);
    let mut first: Vec<Value> = vec![json!({ "id": secret_id, "activity_type": "FILL", "side": "buy", "qty": "1", "price": "1", "transaction_time": "2026-09-01T10:00:00Z" })];
    first.extend((1..99).map(|i| interest(&format!("i{i}"), "2026-09-01")));
    first.push(interest(&format!("{}-cursor", paper().key), "2026-09-01"));
    let server = Paged::new(first.into_iter().chain([interest("tail", "2026-09-01")]).collect());
    let one_page = ledger::Limits { pages: 1, runs: 100 };
    let out = ledger::sync_within(&db, &server.venue(), s.api_key_id, &paper(), &clock(), one_page).await.unwrap().unwrap();
    assert_eq!((out.complete, out.imported, out.skipped), (false, 99, 1));
    let out = ledger::sync_within(&db, &server.venue(), s.api_key_id, &paper(), &clock(), one_page).await.unwrap().unwrap();
    assert_eq!((out.complete, out.imported), (true, 1));
}

#[test]
fn no_value_of_an_answer_reaches_the_log() {
    let out = Command::new(std::env::current_exe().unwrap()).args(["--exact", "log_probe_child", "--nocapture", "--test-threads=1"]).env("D2A_LOG_PROBE", "1").output().unwrap();
    let printed = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{printed}");
    for line in ["[alpaca] Account transaction sync skipped invalid entry 1 of 100 (entry_type=0)",
                 "[alpaca] ledger import of api key 1 is not complete: 99 activities stored so far, the next run continues"] {
        assert!(printed.contains(line), "{line}\n{printed}");
    }
    for value in [paper().secret, paper().key, "0123456789abcdefghij".to_string(), "-cursor".to_string()] {
        assert!(!printed.contains(&value), "{value:?} of the answer was printed:\n{printed}");
    }
}

/// The write rule over a history of tens of thousands of rows: every write unit is short, and a writer on another
/// connection (the engine's, the web's) gets the lock between two of them.
#[tokio::test(flavor = "current_thread")]
#[ignore = "timing: nightly"]
async fn over_a_large_history_every_write_unit_is_short_and_another_writer_gets_in() {
    let (dir, db, s) = install();
    // 30,000 ledger rows of the last week with no asset (every sync looks at them again), 2,000 withdrawals nothing
    // matches and 150 that a deposit does, and 10 stopped bots with 1,000 closed AAPL orders each.
    db.run(move |c, _| {
        let run = |sql: &str| c.execute_batch(sql).map_err(|e| e.to_string());
        let rows = |n: usize, columns: &str| format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {n}) \
             INSERT INTO account_transactions (user_id, api_key_id, exchange_id, entry_type, base_currency, base_amount, tx_id, transacted_at, raw_data, manual_values, \
             transfer_link_rejected, created_at, updated_at) SELECT {}, {}, {}, {columns}, '{{}}', 0, '2026-09-19 00:00:00', '2026-09-19 00:00:00' FROM n;", s.user_id, s.api_key_id, s.exchange_id);
        run("BEGIN")?;
        run(&rows(30_000, r#"11, 'USD', 0.07, 'h-' || i, datetime('2026-01-01', '+' || i || ' minutes'), '{"activity_type":"INT"}'"#))?;
        run(&rows(2_000, "5, 'EUR', 1000 + i, 'w-' || i, datetime('2025-01-01', '+' || i || ' hours'), '{}'"))?;
        run(&rows(150, "5, 'USD', 500 + i, 'wm-' || i, datetime('2025-06-01', '+' || (i * 100) || ' hours'), '{}'"))?;
        run(&rows(150, "4, 'USD', 499.5 + i, 'dm-' || i, datetime('2025-06-01', '+' || (i * 100 + 1) || ' hours'), '{}'"))?;
        for _ in 0..10 {
            let bot = seed::insert_bot(c, &s.seeded(), &BotSpec { status: 2, ..BotSpec::weekly(60.0, "2026-01-01 10:00:00") });
            run(&format!(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000) \
                 INSERT INTO transactions (bot_id, exchange_id, external_id, status, external_status, side, order_type, base, quote, amount, amount_exec, bot_interval, bot_quote_amount, \
                 transaction_type, error_messages, created_at, updated_at) SELECT {bot}, {}, 'o-{bot}-' || i, 0, 2, 0, 0, 'AAPL', 'USD', 1, 1, 'week', 60, 'REGULAR', '[]', \
                 datetime('2026-01-01', '+' || i || ' hours'), '2026-01-01 00:00:00' FROM n;", s.exchange_id))?;
        }
        run("COMMIT")
    }).await.unwrap();

    // The other writer: one small write at a time, as the engine makes them, with the engine's busy timeout.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = {
        let (stop, path) = (stop.clone(), dir.path().join("production.sqlite3"));
        std::thread::spawn(move || {
            let c = Connection::open(path).unwrap();
            c.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
            let (mut writes, mut longest) = (0u32, std::time::Duration::ZERO);
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let asked = std::time::Instant::now();
                c.execute_batch("BEGIN IMMEDIATE").unwrap();
                longest = longest.max(asked.elapsed());
                c.execute("UPDATE bots SET updated_at = updated_at WHERE id = 1", []).unwrap();
                c.execute_batch("COMMIT").unwrap();
                writes += 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            (writes, longest)
        })
    };

    // 3,000 activities in 30 pages: 2,898 new rows a minute apart, 100 the history already holds, and one split of two legs.
    let start: chrono::DateTime<chrono::Utc> = "2026-09-10T00:00:00Z".parse().unwrap();
    let pages: Vec<Value> = (0..30).map(|p| ok(Value::Array((0..100).map(|i| match (p, i) {
        (0, _) => interest(&format!("h-{}", i + 1), "2026-09-01"),
        (15, 50) => split("big-remove", "-10"),
        (15, 51) => split("big-add", "100"),
        _ => json!({ "id": format!("n-{p}-{i}"), "activity_type": "INT", "net_amount": "0.07", "transaction_time": (start + chrono::Duration::minutes(p * 100 + i)).to_rfc3339() }),
    }).collect()))).chain([ok(json!([]))]).collect();
    let (_, v) = venue(json!({ ACTIVITIES: pages }));
    let out = ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let (writes, longest_wait) = writer.join().unwrap();

    println!("large history: the longest write unit held the lock for {:?}; the other writer waited at most {longest_wait:?}, over {writes} writes", db.longest_write_hold());
    assert_eq!((out.imported, out.duplicates, out.linked, out.splits.len()), (2_899, 100, 150, 1));
    assert_eq!(out.splits[0].restated_bots.len(), 10);
    assert_eq!(one::<i64>(&db, "SELECT count(*) FROM bot_activity_logs WHERE event = 'asset_split'").await, 10);
    // What keeps a unit short is its size: at most `ledger::BATCH` rows, then `WRITE_GAP` with nothing held.
    assert_eq!(ledger::BATCH, 100);
    // Plan 2f's WRITE_LOCK_BOUND, and Plan 2e's bound on what may hold the runtime thread (an engine write waits here).
    // Wall-clock bounds hold for a release build; a debug build on a busy machine took 146 ms, so it gets five times the room.
    let room = if cfg!(debug_assertions) { 5 } else { 1 };
    assert!(db.longest_write_hold() < std::time::Duration::from_millis(100 * room), "the longest write unit held the lock for {:?}", db.longest_write_hold());
    assert!(longest_wait < std::time::Duration::from_millis(250 * room), "the other writer waited {longest_wait:?} for the lock");
    assert!(writes > 30, "the other writer got in between the units: {writes} writes");
    assert_eq!(WRITE_GAP, std::time::Duration::from_millis(110));
}

#[tokio::test(flavor = "current_thread")]
async fn a_run_dropped_between_two_units_leaves_whole_units_and_the_watermark_where_it_was() {
    let (dir, db, s) = install();
    let pages = json!({ ACTIVITIES: (0..5).map(|p| ok(Value::Array((0..if p == 4 { 50 } else { 100 }).map(|i| interest(&format!("c-{p}-{i}"), "2026-09-01")).collect()))).collect::<Vec<_>>() });
    let stored = |dir: &Path| Connection::open(dir.join("production.sqlite3")).unwrap().query_row("SELECT count(*) FROM account_transactions", [], |r| r.get::<_, i64>(0)).unwrap();
    {
        let (_, v) = venue(pages.clone());
        let (clock, credentials) = (clock(), paper());
        let run = ledger::sync(&db, &v, s.api_key_id, &credentials, &clock);
        let first_unit = async { while stored(dir.path()) < 100 { tokio::time::sleep(std::time::Duration::from_millis(5)).await; } };
        tokio::select! {
            _ = run => panic!("the run ended before it was dropped"),
            () = first_unit => {} // dropped here, as a stop or a deadline drops it: in the gap after a unit
        }
    }
    let rows = one::<i64>(&db, "SELECT count(*) FROM account_transactions").await; // waits for a unit still in hand
    assert!(rows % 100 == 0 && (100..450).contains(&rows), "whole units only: {rows} rows");
    assert_eq!(one::<String>(&db, "SELECT coalesce(last_synced_at, 'none') || ' ' || coalesce(last_sync_error, 'none') FROM api_keys").await, "none none", "the watermark is where it was");
    assert!(write_lock_is_free(dir.path()), "no transaction is left open");
    // The next run reads what is stored as duplicates, stores the rest, and only then moves the watermark.
    let (_, v) = venue(pages);
    let out = ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    assert_eq!((out.duplicates as i64, out.imported as i64), (rows, 450 - rows));
    assert_eq!(one::<String>(&db, "SELECT count(*) || ' ' || (SELECT last_synced_at FROM api_keys) FROM account_transactions").await, "450 2026-09-01 00:00:00");
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_run_by_hand_is_held_to_the_jobs_deadline() {
    let (_dir, db, s) = install();
    let clock = clock();
    let pages = json!({ ACTIVITIES: [ok(Value::Array((0..100).map(|i| interest(&format!("i{i:03}"), "2026-09-01")).collect())), ok(json!([]))] });
    let job = LedgerSync::new(HangingVenues(ScriptedTransport::from_script(&pages)), s.api_key_id);
    assert_eq!(jobs::run_within_deadline(&job, cx(&db, &clock), vec![Wake::Manual(None)]).await, Outcome::Failed("dropped past its 3600s deadline".into()));
    assert_eq!(one::<i64>(&db, "SELECT count(*) FROM account_transactions").await, 0);
}
// ---- the hand-run command ----

fn cli(dir: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_deltabadger"));
    c.args(args).env("STORAGE_DIR", dir).env("SECRET_KEY_BASE", "engine-test-secret")
        .env_remove("DATABASE_URL").env_remove("ACTIVE_RECORD_ENCRYPTION_PRIMARY_KEY").env_remove("ACTIVE_RECORD_ENCRYPTION_KEY_DERIVATION_SALT");
    c
}
fn stderr(out: &std::process::Output) -> String { String::from_utf8_lossy(&out.stderr).to_string() }

#[test]
fn sync_by_hand_takes_the_engine_lock_and_refuses_while_v2_or_an_engine_holds_it() {
    let (dir, o, _) = common::install_alpaca();
    // The secret opens only under another instance's SECRET_KEY_BASE: every sync this test runs fails while reading the key,
    // before any request. The real binary's factory reaches Alpaca's real hosts, so no run here may get that far.
    let other = deltabadger::crypto::Cipher::new(&deltabadger::crypto::EncryptionKeys::resolve(&|_| None, "another-instance").unwrap());
    o.primary.execute("UPDATE api_keys SET secret = ?1", [other.encrypt("secret")]).unwrap();
    drop(o);
    for bad in [vec!["sync"], vec!["sync", "everything"], vec!["sync", "ledger", "one"], vec!["sync", "ledger", "1", "2"]] {
        let out = cli(dir.path(), &bad).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{bad:?}");
        assert!(stderr(&out).contains("usage: deltabadger sync ledger|balances [<api_key_id>]"), "{bad:?}: {}", stderr(&out));
    }
    let out = cli(dir.path(), &["sync", "ledger"]).env_remove("SECRET_KEY_BASE").output().unwrap();
    assert!(out.status.code() == Some(1) && stderr(&out).contains("SECRET_KEY_BASE"), "{}", stderr(&out));

    // What every 2.x process holds for its lifetime: shared. A `run` or `serve`
    // holds it exclusive. Either way the sync refuses before it opens a database.
    let v2 = std::fs::OpenOptions::new().write(true).create(true).truncate(false).open(dir.path().join(".engine.lock")).unwrap();
    v2.try_lock_shared().unwrap();
    for kind in ["ledger", "balances"] {
        let out = cli(dir.path(), &["sync", kind]).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{kind}");
        assert!(stderr(&out).contains("another Deltabadger engine is running on this data"), "{kind}: {}", stderr(&out));
    }
    drop(v2);

    // With the lock free it runs: the job fails reading the key (exit 2), says only that, and sends nothing.
    for kind in ["ledger", "balances"] {
        let out = cli(dir.path(), &["sync", kind]).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{kind}: {}", stderr(&out));
        let job = if kind == "ledger" { "ledger_sync:1" } else { "balance_sync:1" };
        assert!(stderr(&out).contains(&format!("{job} failed: api key 1 is unreadable")), "{kind}: {}", stderr(&out));
    }
    let c = Connection::open(dir.path().join("production.sqlite3")).unwrap();
    assert_eq!(c.query_row("SELECT last_sync_error FROM api_keys", [], |r| r.get::<_, Option<String>>(0)).unwrap(), None, "an unreadable key is this install's fault, not the key's");
    assert!(deltabadger::lease::read(&c, &seed::cipher()).unwrap().is_none(), "a hand-run sync claims nothing");

    // No key to read (the one key marked incorrect): nothing to do, exit 0. Named, a key is synced whatever its status.
    c.execute("UPDATE api_keys SET status = 2", []).unwrap();
    drop(c);
    let out = cli(dir.path(), &["sync", "balances"]).output().unwrap();
    assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).trim().to_string()), (Some(0), "no Alpaca key to sync".to_string()), "{}", stderr(&out));
    let out = cli(dir.path(), &["sync", "ledger", "1"]).output().unwrap();
    assert!(out.status.code() == Some(2) && stderr(&out).contains("ledger_sync:1 failed: api key 1 is unreadable"), "{}", stderr(&out));
}

/// On an install the engine refuses (here a working bot with no quote amount), a ledger sync still writes what is not the
/// engine's business: the guard is asked only by a unit that moves a bot's counter. In process: a venue failure needs a
/// venue, and the hand-run command's factory would reach Alpaca's real hosts.
#[tokio::test(flavor = "current_thread")]
async fn a_failed_sync_records_its_error_on_an_install_the_guard_would_refuse() {
    let (_dir, o, s) = common::install_alpaca();
    let bot = seed::insert_bot(&o.primary, &s, &BotSpec::weekly(60.0, "2026-09-01 10:00:00"));
    refuse_quote_amount(&o.primary, bot);
    let db = Db::new(o.primary, seed::cipher());
    let (_, v) = venue(json!({ ACTIVITIES: [{ "status": 500, "body": { "message": "internal server error" } }] }));
    let failure = ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap_err();
    assert!(failure.error == "internal server error" && !failure.error.contains(GUARD_REFUSED), "{failure:?}");
    assert_eq!(one::<String>(&db, "SELECT last_sync_error FROM api_keys").await, "internal server error", "written, on an install the guard would refuse");
}

/// Every split's unit passes the engine's guard, not only one that moves a bot's counter: a split row is something
/// eligibility's walk reads. A14 (D-SPLIT-NEVER-A-COIN): a split named like a working crypto bot's coin ("BTC", which no
/// bot's order names) is the security's, refuses nothing, and is stored.
#[tokio::test(flavor = "current_thread")]
async fn a_split_named_like_a_working_bots_coin_is_stored_and_refuses_nothing() {
    let (_dir, db, s) = install();
    db.run(move |c, _| Ok(seed::insert_bot(c, &s.seeded(), &BotSpec::weekly(60.0, "2026-09-01 10:00:00")))).await.unwrap();
    let btc_split = |id: &str, qty: &str| json!({ "id": id, "activity_type": "SPLIT", "symbol": "BTC", "qty": qty, "date": "2026-09-15" });
    let (_, v) = venue(json!({ ACTIVITIES: [ok(json!([interest("i1", "2026-09-10"), btc_split("b-remove", "-1"), btc_split("b-add", "2")]))] }));
    ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    assert_eq!(one::<String>(&db, "SELECT (SELECT count(*) FROM account_transactions) || ', status ' || (SELECT status FROM bots)").await, "2, status 1",
               "the interest and the merged split are stored; the bot stays scheduled");
}

/// #478: a security's split names only the bots whose orders bought the security or stored no asset. A coin bot that
/// shares the name gets no `asset_split` line and keeps its counter, at import, at expiry and at the deferred date.
#[tokio::test(flavor = "current_thread")]
async fn a_securitys_split_never_names_a_coin_bot_that_shares_its_symbol() {
    let (_dir, db, s) = install();
    // coin: bought the coin. stock: bought the security. both: the coin and a security position since sold flat (left out
    // of the holders: its coin rows do not count). mixed: the coin and the security still held.
    let [coin, stock, both, mixed] = db.run(move |c, _| {
        c.execute("INSERT INTO assets (external_id, symbol, name, category, created_at, updated_at) VALUES ('BTC.US', 'BTC', 'BTC', 'Stock', '2026-01-01', '2026-01-01')", []).map_err(|e| e.to_string())?;
        let security = c.last_insert_rowid();
        c.execute("INSERT INTO tickers (exchange_id, ticker, base, quote, base_asset_id, quote_asset_id, base_decimals, quote_decimals, price_decimals, minimum_base_size, \
                   minimum_quote_size, trading_enabled, available, created_at, updated_at) VALUES (?1, 'BTC', 'BTC', 'USD', ?2, ?3, 9, 2, 2, '0.000000001', '1', 1, 1, '2026-01-01', '2026-01-01')",
                  [s.exchange_id, security, s.quote]).map_err(|e| e.to_string())?;
        let order = |bot: i64, asset: i64, side: i64, n: i64| c.execute(
            "INSERT INTO transactions (bot_id, exchange_id, external_id, status, external_status, side, order_type, base, quote, base_asset_id, quote_asset_id, \
             amount, amount_exec, price, quote_amount_exec, bot_interval, bot_quote_amount, transaction_type, error_messages, created_at, updated_at) VALUES (?1, ?2, ?3, 0, 2, ?4, 0, \
             'BTC', 'USD', ?5, ?6, 1, 1, 60, 60, 'week', 60, 'REGULAR', '[]', '2026-09-02 14:30:00', '2026-09-02 14:30:00')",
            rusqlite::params![bot, s.exchange_id, format!("o-{bot}-{n}"), side, asset, s.quote]).map_err(|e| e.to_string());
        let mut bots = [0; 4];
        for bot in &mut bots {
            *bot = seed::insert_bot(c, &s.seeded(), &BotSpec::weekly(60.0, "2026-09-01 10:00:00"));
            c.execute("UPDATE bots SET status = 2 WHERE id = ?1", [*bot]).map_err(|e| e.to_string())?;
        }
        let [coin, stock, both, mixed] = bots;
        order(coin, s.btc, 0, 1)?;
        order(stock, security, 0, 1)?;
        order(both, s.btc, 0, 1)?; order(both, security, 0, 2)?; order(both, security, 1, 3)?;
        order(mixed, s.btc, 0, 1)?; order(mixed, security, 0, 2)?;
        Ok(bots)
    }).await.unwrap();
    let generations = "SELECT group_concat(id || ':' || coalesce(restatement_generation, 0), ' ') FROM (SELECT * FROM bots ORDER BY id)";
    let lines = "SELECT coalesce(group_concat(bot_id, ' '), '') FROM (SELECT bot_id FROM bot_activity_logs WHERE event = 'asset_split' ORDER BY bot_id)";
    let leg = |id: &str, qty: &str, date: &str| json!({ "id": id, "activity_type": "SPLIT", "symbol": "BTC", "asset_class": "us_equity", "qty": qty, "date": date });
    let (_, v) = venue(json!({ ACTIVITIES: [ok(json!([leg("s-remove", "-1", "2026-09-15"), leg("s-add", "2", "2026-09-15")]))] }));
    let out = ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    assert_eq!(out.splits[0].restated_bots, vec![stock, both, mixed], "named: every bot that bought the security, not the coin's");
    assert_eq!(one::<String>(&db, lines).await, format!("{stock} {mixed}"), "a line for the holders only: the coin rows add nothing to a net position");
    assert_eq!(one::<String>(&db, generations).await, format!("{coin}:0 {stock}:1 {both}:1 {mixed}:1"), "every bot whose orders bought the security moves; the coin bot does not");
    assert_eq!(ledger::expire_restated(&db, s.user_id, s.exchange_id, "BTC").await.unwrap(), vec![stock, both, mixed]);
    // Imported ahead of its date: the import's bump and the deferred one name the same bots.
    let (_, v) = venue(json!({ ACTIVITIES: [ok(json!([leg("later", "5", "2026-10-05")]))] }));
    assert!(ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap().splits[0].effective_later);
    ledger::sync(&db, &venue(json!({ ACTIVITIES: [ok(json!([]))] })).1, s.api_key_id, &paper(), &FixedClock("2026-10-05T00:00:00Z".parse().unwrap())).await.unwrap().unwrap();
    assert_eq!(one::<String>(&db, generations).await, format!("{coin}:0 {stock}:4 {both}:4 {mixed}:4"));
}

/// Wall time that follows tokio's clock, so a paused test runtime moves it (as in tests/jobs.rs).
#[derive(Clone, Copy)]
struct TokioClock { start: chrono::DateTime<chrono::Utc>, origin: tokio::time::Instant }
impl Clock for TokioClock {
    fn now(&self) -> chrono::DateTime<chrono::Utc> { self.start + chrono::Duration::from_std(self.origin.elapsed()).unwrap() }
}
fn tokio_clock(at: &str) -> TokioClock { TokioClock { start: at.parse().unwrap(), origin: tokio::time::Instant::now() } }
const MINUTE: std::time::Duration = std::time::Duration::from_secs(60);
const HOUR: std::time::Duration = std::time::Duration::from_secs(3600);

/// The script's answers, and when (on the test's clock, "HH:MM") each request was sent and to which path.
#[derive(Clone)]
struct Timed { inner: ScriptedTransport, clock: TokioClock, sent: Rc<RefCell<Vec<(String, String)>>> }
impl Timed {
    fn new(script: &Value, clock: TokioClock) -> Self { Self { inner: ScriptedTransport::from_script(script), clock, sent: Rc::default() } }
    fn sent(&self) -> Vec<(String, String)> { self.sent.borrow().clone() }
}
impl Transport for Timed {
    async fn send(&self, r: &HttpRequest) -> Result<HttpResponse, TransportError> {
        self.sent.borrow_mut().push((r.path.to_string(), self.clock.now().format("%H:%M").to_string()));
        self.inner.send(r).await
    }
}
impl Connect for Timed {
    type T = Timed;
    fn connect(&self, _: &Credentials) -> AlpacaVenue<Timed> { AlpacaVenue::new(self.clone(), Urls::for_passphrase(None)) }
}

/// Runs the real scheduler over `jobs` on the install's file, as `serve` does (its own connection, the engine's
/// events), for `virtual_time` of the test's clock, sending each event at its offset; then stops it.
async fn schedule(dir: &Path, jobs: Vec<Box<dyn Job>>, clock: &TokioClock, events: Vec<(std::time::Duration, EngineEvent)>, virtual_time: std::time::Duration) {
    let mut engine = deltabadger::engine::events::EngineEvents::default();
    let rx = engine.subscribe();
    // Like serve, this harness resolves the tracker wake emitted by a completed sync.
    // The prior harness silently dropped that wake; keep the restart assertions unchanged.
    let api: Rc<Option<deltabadger::jobs::data_api::DataApi<ScriptedTransport>>> = Rc::new(None);
    let resolver = deltabadger::jobs::resolve::all(Scripted(ScriptedTransport::from_script(&json!({}))), api,
                                                deltabadger::tracker::jobs::system_wall());
    let s = deltabadger::jobs::Scheduler::new(Connection::open(dir.join("production.sqlite3")).unwrap(), seed::cipher(), jobs, Some(rx))
        .with_resolver(resolver);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let (ended, ()) = tokio::join!(s.run(stopped, clock), async {
        let mut at = std::time::Duration::ZERO;
        for (offset, e) in events { tokio::time::sleep(offset - at).await; at = offset; engine.send(e); }
        tokio::time::sleep(virtual_time - at).await;
        stop.send(true).unwrap();
    });
    ended.unwrap();
}

/// A job's record, `rust_job.<name>:<api_key_id>`: (last run, last success, last error, incomplete since), minutes.
fn record(dir: &Path, job: &str, key: i64) -> [String; 4] {
    let c = Connection::open(dir.join("production.sqlite3")).unwrap();
    let s = deltabadger::jobs::state::read(&c, job, Some(&key.to_string())).unwrap();
    let t = |t: Option<chrono::DateTime<chrono::Utc>>| t.map_or("never".to_string(), |t| t.format("%Y-%m-%dT%H:%M").to_string());
    [t(s.last_run_at), t(s.last_success_at), s.last_error.unwrap_or_else(|| "none".into()), t(s.incomplete_since)]
}

fn ran_at(dir: &Path, key: i64, ledger: &str, balances: &str) {
    let c = Connection::open(dir.join("production.sqlite3")).unwrap();
    let key = key.to_string();
    deltabadger::jobs::state::record_success(&c, jobs::LEDGER_SYNC, Some(&key), ledger.parse().unwrap()).unwrap();
    deltabadger::jobs::state::record_success(&c, jobs::BALANCE_SYNC, Some(&key), balances.parse().unwrap()).unwrap();
}

fn night_script() -> Value {
    let mut script = balances_script();
    script[ACTIVITIES] = json!([ok(json!([interest("i1", "2026-09-01")]))]);
    script
}
const ACTIVITIES_PATH: &str = "/v2/account/activities";

/// 2.x's cadence under the real scheduler, as `serve` registers the jobs: each reading key's ledger sync at 02:00 UTC
/// (sync_all_account_transactions_job, "0 2 * * *"), its balance sync at 02:30 (sync_all_account_balances_job,
/// "30 2 * * *"), and the ledger again whenever the engine records an order (Transaction's after_create_commit). Each
/// run is recorded in the key's own `rust_job.<name>:<api_key_id>` row.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn under_the_scheduler_the_ledger_runs_at_two_the_balances_at_half_past_and_an_order_wakes_the_ledger() {
    let (dir, _db, s) = install();
    ran_at(dir.path(), s.api_key_id, "2026-09-19T02:00:05Z", "2026-09-19T02:30:05Z"); // last night, by 2.x: nothing is due at the start
    let clock = tokio_clock("2026-09-19T12:00:00Z");
    let venue = Timed::new(&night_script(), clock);
    let registered = jobs::register(&Connection::open(dir.path().join("production.sqlite3")).unwrap(), &venue, Rc::new(NoPrices)).unwrap();
    let order = EngineEvent::OrderRecorded { bot_id: 1, transaction_id: 1 };
    schedule(dir.path(), registered, &clock, vec![(HOUR, order)], 15 * HOUR).await; // 12:00 to 03:00 the next day
    let p = |path: &str, at: &str| (path.to_string(), at.to_string());
    assert_eq!(venue.sent(), vec![p(ACTIVITIES_PATH, "13:00"), p(ACTIVITIES_PATH, "02:00"),
                                  p("/v2/account", "02:30"), p("/v2/positions", "02:30"), p("/v2/stocks/snapshots", "02:30")]);
    assert_eq!(record(dir.path(), jobs::LEDGER_SYNC, s.api_key_id), ["2026-09-20T02:00", "2026-09-20T02:00", "none", "never"].map(String::from));
    assert_eq!(record(dir.path(), jobs::BALANCE_SYNC, s.api_key_id), ["2026-09-20T02:30", "2026-09-20T02:30", "none", "never"].map(String::from));
}

/// 1,050 activities a minute apart, as `Paged` serves them.
fn long_history() -> Vec<Value> {
    let start: chrono::DateTime<chrono::Utc> = "2026-03-01T00:00:00Z".parse().unwrap();
    (0..1_050i64).map(|i| json!({ "id": format!("a-{i:04}"), "activity_type": "INT", "net_amount": "0.07", "transaction_time": (start + chrono::Duration::minutes(i)).to_rfc3339() })).collect()
}

/// Plan 2f S-7.7: a ledger import longer than one run (three pages a run here; 500 for the jobs) wakes itself and goes on
/// as soon as the runner is free, as 2.x's one job reads the whole history at once, instead of waiting for the next
/// order or the next night.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn under_the_scheduler_an_import_longer_than_one_run_goes_on_at_once_until_it_is_whole() {
    let (dir, db, s) = install();
    let server = Paged::new(long_history());
    let job = LedgerSync::new(PagedVenues(server.clone()), s.api_key_id).within(ledger::Limits { pages: 3, runs: 100 });
    let clock = tokio_clock("2026-09-20T02:00:00Z"); // never ran here: due at once
    schedule(dir.path(), vec![Box::new(job)], &clock, vec![], 10 * MINUTE).await;
    assert_eq!((server.asked().len(), one::<i64>(&db, "SELECT count(*) FROM account_transactions").await), (11, 1_050), "four runs: 3, 3, 3 and 2 pages");
    let [run, success, error, incomplete] = record(dir.path(), jobs::LEDGER_SYNC, s.api_key_id);
    assert!(run == success && success.starts_with("2026-09-20T02:0") && error == "none" && incomplete == "never", "{run} {success} {error} {incomplete}");
}

/// A restart under the scheduler, three ways. Nothing is stored about a run but its record, so each follows from the
/// key's `rust_job` rows:
/// - after a completed night, a start at 03:00 runs nothing until the next 02:00;
/// - after a missed night, the start runs the ledger, then the balances, at once (2f's catch-up of a missed fire);
/// - after a stop between two runs of a long import (its record: a run after the fire, `incomplete_since` set, and the
///   self-wake lost with the process), the start goes on with the import at once, not at the next 02:00.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_restart_runs_what_a_stop_left_due_and_nothing_twice() {
    let (dir, _db, s) = install();
    let p = |path: &str, at: &str| (path.to_string(), at.to_string());
    ran_at(dir.path(), s.api_key_id, "2026-09-20T02:00:05Z", "2026-09-20T02:30:05Z");
    let clock = tokio_clock("2026-09-20T03:00:00Z");
    let venue = Timed::new(&night_script(), clock);
    let registered = jobs::register(&Connection::open(dir.path().join("production.sqlite3")).unwrap(), &venue, Rc::new(NoPrices)).unwrap();
    schedule(dir.path(), registered, &clock, vec![], 22 * HOUR).await; // to 01:00 the next day
    assert_eq!(venue.sent(), vec![], "tonight's runs are done");
    assert_eq!(record(dir.path(), jobs::LEDGER_SYNC, s.api_key_id)[1], "2026-09-20T02:00");

    let clock = tokio_clock("2026-09-22T09:00:00Z"); // the night of the 21st and the 22nd missed
    let venue = Timed::new(&night_script(), clock);
    let registered = jobs::register(&Connection::open(dir.path().join("production.sqlite3")).unwrap(), &venue, Rc::new(NoPrices)).unwrap();
    schedule(dir.path(), registered, &clock, vec![], 10 * MINUTE).await;
    assert_eq!(venue.sent(), vec![p(ACTIVITIES_PATH, "09:00"), p("/v2/account", "09:00"), p("/v2/positions", "09:00"), p("/v2/stocks/snapshots", "09:00")],
               "each once, the ledger first");
    assert_eq!(record(dir.path(), jobs::BALANCE_SYNC, s.api_key_id)[1], "2026-09-22T09:00");

    // A long import, stopped after its first run at 02:00 (the record the runner writes for it).
    let (dir, db, s) = install();
    let server = Paged::new(long_history());
    let three_pages = ledger::Limits { pages: 3, runs: 100 };
    let first = tokio_clock("2026-09-20T02:00:00Z");
    assert_eq!(LedgerSync::new(PagedVenues(server.clone()), s.api_key_id).within(three_pages).run(cx(&db, &first), vec![Wake::Schedule]).await, Outcome::NothingNew);
    deltabadger::jobs::state::record_run(&Connection::open(dir.path().join("production.sqlite3")).unwrap(), jobs::LEDGER_SYNC, Some(&s.api_key_id.to_string()),
                                         "2026-09-20T02:00:10Z".parse().unwrap()).unwrap();
    let clock = tokio_clock("2026-09-20T03:00:00Z");
    let job = LedgerSync::new(PagedVenues(server.clone()), s.api_key_id).within(three_pages);
    schedule(dir.path(), vec![Box::new(job)], &clock, vec![], 10 * MINUTE).await;
    assert_eq!((server.asked().len(), one::<i64>(&db, "SELECT count(*) FROM account_transactions").await), (11, 1_050), "the import went on from its third page");
    let [_, success, _, incomplete] = record(dir.path(), jobs::LEDGER_SYNC, s.api_key_id);
    assert!(success.starts_with("2026-09-20T03:0") && incomplete == "never", "{success} {incomplete}");
}

/// Codex round 1: the balances, too, are marked incomplete before their write. #710 7b rule 14 (D-BALANCE-SET-ATOMIC):
/// the set is one transaction, so a hand run stopped after the mark and before its write leaves the previous set whole;
/// the next start still runs the balance sync at once (the mark keeps its crash meaning) instead of tomorrow at 02:30.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_restart_repairs_balances_a_stopped_run_left_half_written_after_a_same_day_success() {
    let (dir, db, s) = install();
    let night = FixedClock("2026-09-20T02:30:05Z".parse().unwrap());
    let (_, v) = venue(balances_script());
    balances::sync(&db, &v, &NoPrices, s.api_key_id, &paper(), &night).await.unwrap().unwrap();
    ran_at(dir.path(), s.api_key_id, "2026-09-20T02:00:05Z", "2026-09-20T02:30:05Z");
    let mut script = balances_script();
    script["GET /v2/account"] = json!([ok(json!({ "cash": "200" }))]);
    script["GET /v2/positions"] = json!([ok(json!([{ "symbol": "AAPL", "asset_class": "us_equity", "qty": "3", "qty_available": "3" }]))]);
    // Observe through another connection: the run is stopped once its incomplete mark is committed, before its write.
    let observer = Connection::open(dir.path().join("production.sqlite3")).unwrap();
    let marked = || deltabadger::jobs::state::read(&observer, jobs::BALANCE_SYNC, Some(&s.api_key_id.to_string())).unwrap().incomplete_since.is_some();
    let rows = || {
        observer.prepare("SELECT assets.symbol, b.free, b.locked, b.usd_value, b.synced_at FROM exchange_account_balances b \
                          JOIN assets ON assets.id = b.asset_id ORDER BY assets.symbol").unwrap()
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?, r.get::<_, f64>(2)?, r.get::<_, Option<f64>>(3)?, r.get::<_, String>(4)?)))
            .unwrap().collect::<Result<Vec<_>, _>>().unwrap()
    };
    let morning = tokio_clock("2026-09-20T11:00:00Z");
    let stopped = BalanceSync::new(Scripted(ScriptedTransport::from_script(&script)), Rc::new(NoPrices), s.api_key_id);
    {
        let before = rows();
        let committed_mark = async {
            loop {
                if marked() { break; }
                tokio::task::yield_now().await;
            }
        };
        // Biased: the mark is looked for at every wake, before the run goes on.
        tokio::select! {
            biased;
            result = tokio::time::timeout(MINUTE, committed_mark) => result.expect("the incomplete mark committed before interruption"),
            result = stopped.run(cx(&db, &morning), vec![Wake::Manual(None)]) => panic!("run ended before interruption: {result:?}"),
        }
        assert_eq!(rows(), before, "the previous complete set stays whole after the stop");
    }
    assert!(rows().iter().any(|(symbol, free, _, _, _)| symbol == "BTC" && *free == 0.5), "the old set, the obsolete holding included");
    assert_eq!(one::<String>(&db, "SELECT balances_synced_at FROM api_keys").await, "2026-09-20 02:30:05", "the interrupted run did not advance the watermark");
    assert!(write_lock_is_free(dir.path()), "no transaction is left open");
    let clock = tokio_clock("2026-09-20T15:00:00Z");
    let venue = Timed::new(&script, clock);
    // The ledger read covers the restart's balance read: no history-gap catch-up read (D-GAP-LEDGER-FIRST), which this
    // venue has no answer for.
    let key = s.api_key_id.to_string();
    db.run(move |c, _| deltabadger::jobs::state::record_success(c, jobs::LEDGER_READ, Some(&key), "2026-09-20T16:00:00Z".parse().unwrap())).await.unwrap();
    schedule(dir.path(), vec![Box::new(BalanceSync::new(venue.clone(), Rc::new(NoPrices), s.api_key_id))], &clock, vec![], 10 * MINUTE).await;
    let p = |path: &str, at: &str| (path.to_string(), at.to_string());
    assert_eq!(venue.sent(), vec![p("/v2/account", "15:00"), p("/v2/positions", "15:00"), p("/v2/stocks/snapshots", "15:00")], "repaired at the start");
    assert_eq!(rows(), vec![
        ("AAPL".into(), 3.0, 0.0, Some(682.56), "2026-09-20 15:00:00".into()),
        ("USD".into(), 200.0, 0.0, Some(200.0), "2026-09-20 15:00:00".into()),
    ], "the restart refreshed the balances and removed the obsolete holding");
    assert_eq!(one::<String>(&db, "SELECT balances_synced_at FROM api_keys").await, "2026-09-20 15:00:00");
    let [_, success, _, incomplete] = record(dir.path(), jobs::BALANCE_SYNC, s.api_key_id);
    assert_eq!((success.as_str(), incomplete.as_str()), ("2026-09-20T15:00", "never"));
}

#[tokio::test(flavor = "current_thread")]
async fn collision_positions_preserve_class_in_both_orders_and_availability_states() {
    for coin_first in [true, false] {
        for available in [true, false] {
            let (_dir, db, s) = install();
            let stock = db.run(move |c, _| {
                c.execute("INSERT INTO assets (external_id,symbol,name,category,created_at,updated_at) VALUES ('BTC.US','BTC','Bitcoin Trust','Stock','2026-01-01','2026-01-01')", []).unwrap();
                let stock = c.last_insert_rowid();
                c.execute("INSERT INTO tickers (id,exchange_id,ticker,base,quote,base_asset_id,quote_asset_id,available,base_decimals,quote_decimals,price_decimals,minimum_base_size,minimum_quote_size,created_at,updated_at) VALUES (?1,?2,'BTC','BTC','USD',?3,?4,?5,9,2,2,'0.000000001','1','2026-01-01','2026-01-01')", rusqlite::params![if coin_first {s.ticker_id+1000} else {s.ticker_id-1},s.exchange_id,stock,s.quote,available]).unwrap();
                c.execute("UPDATE tickers SET available=?1 WHERE id=?2", rusqlite::params![available,s.ticker_id]).unwrap();
                c.execute("INSERT INTO exchange_assets (asset_id,exchange_id,available,created_at,updated_at) VALUES (?1,?2,1,'2026-01-01','2026-01-01')", [stock,s.exchange_id]).unwrap();
                c.execute("INSERT INTO assets (external_id,symbol,name,category,created_at,updated_at) VALUES ('USD.US','USD','USD Trust','Stock','2026-01-01','2026-01-01')",[]).unwrap();
                c.execute("INSERT INTO exchange_assets (asset_id,exchange_id,available,created_at,updated_at) VALUES (?1,?2,1,'2026-01-01','2026-01-01')",[c.last_insert_rowid(),s.exchange_id]).unwrap();
                Ok(stock)
            }).await.unwrap();
            for qty in ["0", "2"] {
                let (_, v) = venue(json!({"GET /v2/account":[ok(json!({"cash":"100"}))],
                    "GET /v2/positions":[ok(json!([{"symbol":"BTC","asset_class":"us_equity","qty":"10","qty_available":"10"}, {"symbol":"BTCUSD","asset_class":"crypto","qty":qty,"qty_available":qty}]))],
                    "GET /v2/stocks/snapshots":[ok(json!({"BTC":{"latestTrade":{"p":30}}}))]}));
                balances::sync(&db,&v,&NoPrices,s.api_key_id,&paper(),&clock()).await.unwrap().unwrap();
                let held: Vec<(i64,f64)> = db.run(move |c,_| Ok(c.prepare("SELECT asset_id,free FROM exchange_account_balances WHERE asset_id IN (?1,?2) ORDER BY asset_id").unwrap().query_map([stock,s.btc], |r| Ok((r.get(0)?,r.get(1)?))).unwrap().collect::<Result<_,_>>().unwrap())).await.unwrap();
                assert_eq!(held.iter().find(|(id,_)| *id==stock).map(|(_,q)| *q),Some(10.0));
                assert_eq!(held.iter().find(|(id,_)| *id==s.btc).map_or(0.0,|(_,q)| *q),qty.parse::<f64>().unwrap());
            }
            // Restoring a bug tombstone changes neither live identity nor stored balance ids.
            let stable: String = one(&db,"SELECT group_concat(id || ':' || asset_id || ':' || free) FROM exchange_account_balances").await;
            for tombstoned in [true, false] {
                db.run(move |c,_| {
                    c.execute("UPDATE tickers SET ticker=?1,base=?2,available=?3 WHERE id=?4",rusqlite::params![if tombstoned {"__stale_7_BTC/USD"} else {"BTC/USD"},if tombstoned {"__stale_7_BTC"} else {"BTC"},!tombstoned,s.ticker_id]).unwrap();
                    Ok(())
                }).await.unwrap();
                let (_,v) = venue(json!({"GET /v2/account":[ok(json!({"cash":"100"}))],"GET /v2/positions":[ok(json!([{"symbol":"BTC","asset_class":"us_equity","qty":"10","qty_available":"10"},{"symbol":"BTC/USD","asset_class":"crypto","qty":"2","qty_available":"2"}]))],"GET /v2/stocks/snapshots":[ok(json!({"BTC":{"latestTrade":{"p":30}}}))]}));
                balances::sync(&db,&v,&NoPrices,s.api_key_id,&paper(),&clock()).await.unwrap().unwrap();
                assert_eq!(stable,one::<String>(&db,"SELECT group_concat(id || ':' || asset_id || ':' || free) FROM exchange_account_balances").await);
            }

            for (kind,qty) in [Value::Null,json!("future_class"),json!("crypto")].into_iter().flat_map(|kind| ["10","unreadable"].map(|qty| (kind.clone(),qty))) {
                let (_,v) = venue(json!({"GET /v2/account":[ok(json!({"cash":"100"}))],"GET /v2/positions":[ok(json!([{"symbol":"BTC","asset_class":kind,"qty":qty,"qty_available":qty}]))]}));
                balances::sync(&db,&v,&NoPrices,s.api_key_id,&paper(),&clock()).await.unwrap().unwrap();
                assert_eq!(one::<i64>(&db,"SELECT count(*) FROM exchange_account_balances").await,1);
                assert_eq!(one::<i64>(&db,"SELECT asset_id FROM exchange_account_balances").await,s.quote);
            }
            db.run(move |c,_| {
                // 6b T8: an Alpaca basket rebalances here, so the rule adds no refusal, with both BTC classes held.
                let id = seed::insert_bot(c,&s.seeded(),&BotSpec::weekly(60.0,"2026-09-01 10:00:00"));
                let mine = |c: &rusqlite::Connection| deltabadger::engine::eligibility::check_install(c).unwrap().problems.into_iter().filter(|p| p.starts_with(&format!("bot {id} "))).collect::<Vec<_>>();
                let off = mine(c);
                c.execute("UPDATE bots SET settings=json_set(settings,'$.rebalance_enabled',json('true')) WHERE id=?1",[id]).unwrap();
                assert_eq!(mine(c),off,"rebalancing adds no refusal with both BTC classes");
                assert!(!off.iter().any(|p| p.contains("rebalanc")),"{off:?}");
                Ok(())
            }).await.unwrap();
        }
    }
}

#[test]
fn collision_order_parsing_retains_class_without_blocking_stored_fills() {
    for (symbol, kind, other) in [("BTC","us_equity","crypto"),("BTC/USD","crypto","us_equity")] {
        let mut row = json!({"symbol":symbol,"asset_class":kind,"filled_qty":"2","filled_avg_price":"30","status":"filled"});
        let parsed = deltabadger::venue::alpaca::parse_order("o",&row).unwrap();
        assert_eq!(parsed.amount_exec.to_s_f(),"2.0");
        assert_eq!(parsed.quote_amount_exec.as_ref().unwrap().to_s_f(),"60.0");
        assert_eq!(parsed.pair.as_deref(),Some(symbol));
        row["asset_class"] = json!(other);
        assert_eq!(deltabadger::venue::alpaca::parse_order("o",&row).unwrap().amount_exec.to_s_f(),"2.0");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn collision_tracker_treats_both_cash_categories_as_one_class() {
    let (_dir,db,s)=install();
    db.run(move |c,_| {
        for (ext,cat) in [("usd-fiat","Fiat"),("usd-currency","Currency")] {
            c.execute("INSERT INTO assets (external_id,symbol,name,category,created_at,updated_at) VALUES (?1,'USD','US Dollar',?2,'2026-01-01','2026-01-01')",rusqlite::params![ext,cat]).unwrap();
            let asset=c.last_insert_rowid();
            c.execute("INSERT INTO exchange_account_balances (user_id,exchange_id,asset_id,free,locked,usd_price,usd_value,synced_at,created_at,updated_at,account_id) VALUES (?1,?2,?3,10,0,1,10,'2026-01-01 00:00:00','2026-01-01','2026-01-01',?4)",rusqlite::params![s.user_id,s.exchange_id,asset,common::number_one(c,s.user_id,s.exchange_id)]).unwrap();
        }
        let balances=deltabadger::tracker::figures::balances(c,s.user_id,&deltabadger::tracker::Scope::of_exchange(c,s.user_id,Some(s.exchange_id)).unwrap()).unwrap();
        let result=deltabadger::tracker::figures::compute(c,s.user_id,&deltabadger::tracker::walk::Summary::empty(),&balances,&[]);
        let figures=result.unwrap_or_else(|e| panic!("USD as Fiat and as Currency is one class: {e:?}"));
        assert_eq!(figures.value.to_s_f(),"20.0","both USD rows are counted as one cash holding");
        Ok(())
    }).await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn collision_tracker_treats_a_stock_and_its_tokenized_share_as_one_class() {
    let (_dir,db,s)=install();
    db.run(move |c,_| {
        for (ext,cat) in [("amzn-stock","Stock"),("amzn-token","Tokenized Stock")] {
            c.execute("INSERT INTO assets (external_id,symbol,name,category,created_at,updated_at) VALUES (?1,'AMZN','Amazon',?2,'2026-01-01','2026-01-01')",rusqlite::params![ext,cat]).unwrap();
            let asset=c.last_insert_rowid();
            c.execute("INSERT INTO exchange_account_balances (user_id,exchange_id,asset_id,free,locked,usd_price,usd_value,synced_at,created_at,updated_at,account_id) VALUES (?1,?2,?3,2,0,200,400,'2026-01-01 00:00:00','2026-01-01','2026-01-01',?4)",rusqlite::params![s.user_id,s.exchange_id,asset,common::number_one(c,s.user_id,s.exchange_id)]).unwrap();
        }
        let balances=deltabadger::tracker::figures::balances(c,s.user_id,&deltabadger::tracker::Scope::of_exchange(c,s.user_id,Some(s.exchange_id)).unwrap()).unwrap();
        let result=deltabadger::tracker::figures::compute(c,s.user_id,&deltabadger::tracker::walk::Summary::empty(),&balances,&[]);
        let figures=result.unwrap_or_else(|e| panic!("a stock and its tokenized share are one class: {e:?}"));
        assert_eq!(figures.value.to_s_f(),"800.0","both AMZN rows are counted");
        Ok(())
    }).await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn collision_tracker_refuses_to_merge_stock_and_crypto_quantities() {
    let (_dir,db,s)=install();
    db.run(move |c,_| {
        c.execute("INSERT INTO assets (external_id,symbol,name,category,created_at,updated_at) VALUES ('BTC.US','BTC','Trust','Stock','2026-01-01','2026-01-01')",[]).unwrap();
        let stock=c.last_insert_rowid();
        for (asset,qty,price) in [(s.btc,2,60000),(stock,10,30)] {
            c.execute("INSERT INTO exchange_account_balances (user_id,exchange_id,asset_id,free,locked,usd_price,usd_value,synced_at,created_at,updated_at,account_id) VALUES (?1,?2,?3,?4,0,?5,?4*?5,'2026-01-01 00:00:00','2026-01-01','2026-01-01',?6)",rusqlite::params![s.user_id,s.exchange_id,asset,qty,price,common::number_one(c,s.user_id,s.exchange_id)]).unwrap();
        }
        let balances=deltabadger::tracker::figures::balances(c,s.user_id,&deltabadger::tracker::Scope::of_exchange(c,s.user_id,Some(s.exchange_id)).unwrap()).unwrap();
        let result=deltabadger::tracker::figures::compute(c,s.user_id,&deltabadger::tracker::walk::Summary::empty(),&balances,&[]);
        assert!(result.is_err(),"a tracker must not publish 12 BTC by adding ten stock shares to two bitcoins");
        Ok(())
    }).await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn collision_tracker_ignores_a_same_symbol_class_the_user_never_touched() {
    let (_dir,db,s)=install();
    db.run(move |c,_| {
        c.execute("INSERT INTO assets (external_id,symbol,name,category,created_at,updated_at) VALUES ('BTC.US','BTC','Trust','Stock','2026-01-01','2026-01-01')",[]).unwrap();
        c.execute("INSERT INTO exchange_account_balances (user_id,exchange_id,asset_id,free,locked,usd_price,usd_value,synced_at,created_at,updated_at,account_id) VALUES (?1,?2,?3,2,0,60000,120000,'2026-01-01 00:00:00','2026-01-01','2026-01-01',?4)",rusqlite::params![s.user_id,s.exchange_id,s.btc,common::number_one(c,s.user_id,s.exchange_id)]).unwrap();
        c.execute("INSERT INTO account_transactions (user_id,exchange_id,entry_type,base_currency,base_asset_id,base_amount,transacted_at,created_at,updated_at) VALUES (?1,?2,0,'BTC',?3,1,'2026-01-02 00:00:00','2026-01-02','2026-01-02')",rusqlite::params![s.user_id,s.exchange_id,s.btc]).unwrap();
        let balances=deltabadger::tracker::figures::balances(c,s.user_id,&deltabadger::tracker::Scope::of_exchange(c,s.user_id,Some(s.exchange_id)).unwrap()).unwrap();
        let pending=vec![("BTC".to_string(),deltabadger::figures::dec::Dec::one())];
        let result=deltabadger::tracker::figures::compute(c,s.user_id,&deltabadger::tracker::walk::Summary::empty(),&balances,&pending);
        assert!(!matches!(result,Err(ref e) if format!("{e:?}").contains("ambiguous")),"a catalogue BTC stock the user never touched is not ambiguity: {result:?}");
        Ok(())
    }).await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn collision_positions_identify_before_decoding_bare_numbers() {
    let (_dir, db, s) = install();
    for (symbol, class) in [("UNKNOWN", "future"), ("UNKNOWN", "us_equity"), ("", "crypto")] {
        let raw = format!(r#"[{{"symbol":"{symbol}","asset_class":"{class}","qty":1e400}},{{"symbol":"AAPL","asset_class":"us_equity","qty":"2","qty_available":"2"}}]"#);
        let (_, v) = venue(json!({"GET /v2/account":[ok(json!({"cash":"100.5"}))],"GET /v2/positions":[ok(json!(raw))],"GET /v2/stocks/snapshots":[ok(json!({"AAPL":{"latestTrade":{"p":30}}}))]}));
        let result = balances::sync(&db, &v, &NoPrices, s.api_key_id, &paper(), &clock()).await.unwrap();
        // A supported class with no symbol fails the sync on the identity, never on the number.
        if symbol.is_empty() { assert_eq!(result.as_ref().err().map(|f| f.error.as_str()), Some("a position without a symbol"), "unidentified {symbol}/{class} must not decode qty: {result:?}"); }
        else { assert!(result.is_ok(), "unidentified {symbol}/{class} must not decode qty: {result:?}"); }
        assert_eq!(one::<f64>(&db,"SELECT free FROM exchange_account_balances JOIN assets ON assets.id=asset_id WHERE assets.symbol='AAPL'").await,2.0);
    }
    let (_, v) = venue(json!({"GET /v2/account":[ok(json!({"cash":"100.5"}))],"GET /v2/positions":[ok(json!(r#"[{"symbol":"AAPL","asset_class":"us_equity","qty":1e400,"qty_available":1e400}]"#))]}));
    assert!(balances::sync(&db,&v,&NoPrices,s.api_key_id,&paper(),&clock()).await.unwrap().is_err(), "identified numbers remain strict");
    assert_eq!(one::<f64>(&db,"SELECT free FROM exchange_account_balances JOIN assets ON assets.id=asset_id WHERE assets.symbol='AAPL'").await,2.0);
}

/// Binance reached at a local server (the host `Connect::binance_base` names), with no proxy.
#[derive(Clone)]
struct LocalBinance(String);
impl Connect for LocalBinance {
    type T = ScriptedTransport;
    fn connect(&self, _: &Credentials) -> AlpacaVenue<Self::T> { unreachable!("a Binance key only") }
    fn binance_transport(&self, c: &Credentials, _proxy: Option<&str>) -> deltabadger::venue::http::ReqwestTransport {
        deltabadger::venue::http::ReqwestTransport::binance(deltabadger::venue::http::client(), c.key.clone(), c.secret.clone())
    }
    fn binance_base(&self, _: &str) -> Option<String> { Some(self.0.clone()) }
    fn binance_pacing(&self) -> deltabadger::sync::binance_ledger::Pacing { deltabadger::sync::binance_ledger::Pacing::NONE }
}

/// Binance answers a trade list with its rate limit (429, -1003, Retry-After). The read stops there, and nothing more
/// goes to Binance from this process before the Retry-After, whichever job asks. A short one is waited out inside the
/// run, which then reads again and completes: no sync error, no "Sync failed". A ban too long to wait out is the key's
/// sync error.
#[tokio::test(flavor = "current_thread")]
async fn a_rate_limited_binance_sync_reads_again_after_the_retry_after() {
    use wiremock::{matchers::{method, path, path_regex}, Mock, MockServer, ResponseTemplate};
    for (retry_after, completes) in [("1", true), ("7200", false)] {
        let (dir, o, s) = common::install();
        let c = o.primary;
        c.execute("UPDATE exchanges SET type = 'Exchanges::Binance', name = 'Binance' WHERE id = ?1", [s.exchange_id]).unwrap();
        let lock = deltabadger::lease::lock(&deltabadger::store::Paths::from_env(&|_|None,dir.path()),chrono::Utc::now()).unwrap();
        deltabadger::lease::claim(&lock,&c,&seed::cipher(),"binance-throttle-test",chrono::Utc::now()).unwrap();
        // A server of its own, not the pool's: its address stays quiet in this process's gate after the test.
        let server = MockServer::builder().start().await;
        let reply = |body: Value| ResponseTemplate::new(200).set_body_json(body);
        Mock::given(method("GET")).and(path("/api/v3/exchangeInfo")).respond_with(reply(json!({ "symbols": [
            { "symbol": "BTCUSDT", "status": "TRADING", "baseAsset": "BTC", "quoteAsset": "USDT" }, { "symbol": "BTCEUR", "status": "TRADING", "baseAsset": "BTC", "quoteAsset": "EUR" }] }))).mount(&server).await;
        Mock::given(method("GET")).and(path("/api/v3/account")).respond_with(reply(json!({ "balances": [{ "asset": "BTC", "free": "0.1", "locked": "0" }] }))).mount(&server).await;
        Mock::given(method("GET")).and(path("/sapi/v1/convert/tradeFlow")).respond_with(reply(json!({ "list": [], "moreData": false }))).mount(&server).await;
        Mock::given(method("GET")).and(path("/sapi/v1/fiat/payments")).respond_with(reply(json!({ "data": [], "total": 0 }))).mount(&server).await;
        Mock::given(method("GET")).and(path("/sapi/v1/asset/dribblet")).respond_with(reply(json!({ "total": 0, "userAssetDribblets": [] }))).mount(&server).await;
        Mock::given(method("GET")).and(path_regex("^/sapi/v1/(asset/assetDividend|simple-earn/.*)$")).respond_with(reply(json!({ "rows": [], "total": 0 }))).mount(&server).await;
        Mock::given(method("GET")).and(path_regex("^/sapi/v1/capital/(deposit/hisrec|withdraw/history)$")).respond_with(reply(json!([]))).mount(&server).await;
        // The first trade list only. The limit is told by its status: the waited-out one has no body, as a proxy's own 429.
        let limit = r#"{"code":-1003,"msg":"Too much request weight used; current limit is 6000 request weight per 1 MINUTE."}"#;
        let throttle = ResponseTemplate::new(429).insert_header("Retry-After", retry_after).insert_header("x-mbx-used-weight-1m", "6020");
        Mock::given(method("GET")).and(path("/api/v3/myTrades")).respond_with(if completes { throttle } else { throttle.set_body_string(limit) }).up_to_n_times(1).mount(&server).await;
        Mock::given(method("GET")).and(path("/api/v3/myTrades")).respond_with(reply(json!([]))).mount(&server).await;
        drop(c);
        ran_at(dir.path(), s.api_key_id, "2026-09-19T02:00:05Z", "2026-09-19T02:30:05Z");
        let db = Db::new(Connection::open(dir.path().join("production.sqlite3")).unwrap(), seed::cipher());
        let job = LedgerSync::new(LocalBinance(server.uri()), s.api_key_id);
        let clock = FixedClock("2026-09-20T02:00:00Z".parse().unwrap());
        let outcome = jobs::run_within_deadline(&job, cx(&db, &clock), vec![Wake::Manual(None)]).await;
        let key = s.api_key_id;
        let error: Option<String> = db.run(move |c, _| c.query_row("SELECT last_sync_error FROM api_keys WHERE id = ?1", [key], |r| r.get(0)).map_err(|e| e.to_string())).await.unwrap();
        let trades = server.received_requests().await.unwrap().iter().filter(|r| r.url.path() == "/api/v3/myTrades").count();
        if completes {
            assert_eq!((outcome, error, trades), (Outcome::Done, None, 3), "the limit is waited out and both pairs are read");
        } else {
            assert_eq!(error.as_deref(), Some(limit), "a ban is the key's sync error, in Binance's words as 2.x records them");
            assert_eq!((matches!(outcome, Outcome::Failed(_)), trades), (true, 1), "the second pair is not asked");
            let before = server.received_requests().await.unwrap().len();
            let transport = deltabadger::venue::http::ReqwestTransport::binance(deltabadger::venue::http::client(), String::new(), String::new());
            let request = deltabadger::venue::http::HttpRequest { method: "GET", base: server.uri(), path: "/api/v3/exchangeInfo".into(), query: vec![], body: None, not_after: None };
            let refused = deltabadger::venue::http::Transport::send(&transport, &request).await.unwrap_err();
            assert!(matches!(&refused, deltabadger::venue::http::TransportError::NotSent(m) if m.starts_with(deltabadger::venue::gate::REFUSED)), "{refused:?}");
            assert_eq!(server.received_requests().await.unwrap().len(), before, "nothing reaches Binance before its Retry-After");
        }
    }
}

/// A Binance (and a Binance.US) key's ledger job, through the scheduler's own job: the run stamps its producer and
/// completes, so the tracker reads the venue's ledger as current (`ledger_is_current`) and publishes its cache. Every
/// source is asked; margin and futures never are. A Binance.US key asks only Exchanges::BinanceUs's sources (deposits,
/// withdrawals, trades and dividends).
#[tokio::test(flavor = "current_thread")]
async fn a_binance_ledger_job_leaves_the_tracker_ledger_current() {
    use wiremock::{matchers::{method, path, path_regex}, Mock, MockServer, ResponseTemplate};
    for (venue, sources) in [("Exchanges::Binance", 15), ("Exchanges::BinanceUs", 6)] {
        let (dir, o, s) = common::install();
        let c = o.primary;
        c.execute("UPDATE exchanges SET type = ?1, name = 'Binance' WHERE id = ?2", rusqlite::params![venue, s.exchange_id]).unwrap();
        // Last night's failure, as the owner's key holds it: the tracker shows "Sync failed" until a run completes.
        c.execute("UPDATE api_keys SET last_sync_error = ?1 WHERE id = ?2",
                  rusqlite::params![r#"{"code":-1102,"msg":"Mandatory parameter 'type' was not sent, was empty/null, or malformed."}"#, s.api_key_id]).unwrap();
        let lock = deltabadger::lease::lock(&deltabadger::store::Paths::from_env(&|_|None,dir.path()),chrono::Utc::now()).unwrap();
        deltabadger::lease::claim(&lock,&c,&seed::cipher(),"binance-job-test",chrono::Utc::now()).unwrap();
        let server = MockServer::start().await;
        let reply = |body: Value| ResponseTemplate::new(200).set_body_json(body);
        Mock::given(method("GET")).and(path("/sapi/v1/capital/deposit/hisrec")).respond_with(reply(json!([
            { "id":"d1", "network":"BTC", "address":"addr", "addressTag":"", "coin": "BTC", "amount": "0.1", "status": 1, "txId": "0xd1", "insertTime": 1_785_578_400_123_i64 }]))).mount(&server).await;
        Mock::given(method("GET")).and(path("/api/v3/exchangeInfo")).respond_with(reply(json!({ "symbols": [{ "symbol": "BTCUSDT", "status": "TRADING", "baseAsset": "BTC", "quoteAsset": "USDT" }] }))).mount(&server).await;
        Mock::given(method("GET")).and(path("/api/v3/account")).respond_with(reply(json!({ "balances": [{ "asset": "BTC", "free": "0.1", "locked": "0" }] }))).mount(&server).await;
        Mock::given(method("GET")).and(path("/sapi/v1/convert/tradeFlow")).respond_with(reply(json!({ "list": [], "moreData": false }))).mount(&server).await;
        Mock::given(method("GET")).and(path("/sapi/v1/fiat/payments")).respond_with(reply(json!({ "data": [], "total": 0 }))).mount(&server).await;
        Mock::given(method("GET")).and(path("/sapi/v1/asset/dribblet")).respond_with(reply(json!({ "total": 0, "userAssetDribblets": [] }))).mount(&server).await;
        // Binance refuses flexible rewards without a `type`: answered only when one is sent.
        Mock::given(method("GET")).and(path("/sapi/v1/simple-earn/flexible/history/rewardsRecord")).and(|r: &wiremock::Request| r.url.query_pairs().any(|(k, _)| k == "type"))
            .respond_with(reply(json!({ "rows": [], "total": 0 }))).mount(&server).await;
        Mock::given(method("GET")).and(path_regex("^/sapi/v1/(asset/assetDividend|simple-earn/(locked/.*|flexible/history/(subscription|redemption)Record))$"))
            .respond_with(reply(json!({ "rows": [], "total": 0 }))).mount(&server).await;
        Mock::given(method("GET")).and(path_regex("^/(sapi/v1/capital/withdraw/history|api/v3/myTrades)$")).respond_with(reply(json!([]))).mount(&server).await;
        drop(c);
        // The scheduler's own run: it records the outcome, as it does every night.
        ran_at(dir.path(), s.api_key_id, "2026-09-19T02:00:05Z", "2026-09-19T02:30:05Z");
        let job = LedgerSync::new(LocalBinance(server.uri()), s.api_key_id);
        let mut engine = deltabadger::engine::events::EngineEvents::default();
        let rx = engine.subscribe();
        let sched = deltabadger::jobs::Scheduler::new(Connection::open(dir.path().join("production.sqlite3")).unwrap(), seed::cipher(), vec![Box::new(job)], Some(rx))
            .with_resolver(deltabadger::jobs::resolve::all(LocalBinance(server.uri()), Rc::new(None::<deltabadger::jobs::data_api::DataApi<deltabadger::venue::http::ReqwestTransport>>), deltabadger::tracker::jobs::system_wall()));
        let clock = FixedClock("2026-09-20T02:00:00Z".parse().unwrap());
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let (ended, ()) = tokio::join!(sched.run(stopped, &clock), async {
            engine.send(EngineEvent::OrderRecorded { bot_id: 1, transaction_id: 1 });
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            stop.send(true).unwrap();
        });
        ended.unwrap();
        let db = Db::new(Connection::open(dir.path().join("production.sqlite3")).unwrap(), seed::cipher());
        let user = s.user_id;
        let (rows, error, current): (i64, Option<String>, bool) = db.run(move |c, _| {
            let origin = deltabadger::sync::cache::capture_read(c, user,&deltabadger::tracker::Scope::All).map_err(|e| format!("{e:?}"))?;
            Ok((c.query_row("SELECT count(*) FROM account_transactions WHERE tx_id = '0xd1'", [], |r| r.get(0)).map_err(|e| e.to_string())?,
                c.query_row("SELECT last_sync_error FROM api_keys WHERE id = ?1", [s.api_key_id], |r| r.get(0)).map_err(|e| e.to_string())?,
                origin.ledger_is_current(c).map_err(|e| format!("{e:?}"))?))
        }).await.unwrap();
        assert!(current, "{venue}: the tracker reads this venue's ledger as current: {:?}", record(dir.path(), jobs::LEDGER_SYNC, s.api_key_id));
        let requests = server.received_requests().await.unwrap();
        assert_eq!((rows, error.as_deref()), (1, None), "{venue}: a completed run leaves no error on the key (the tracker's \"Sync failed\")");
        let paths: std::collections::BTreeSet<String> = requests.iter().map(|r| r.url.path().to_string()).collect();
        assert!(paths.iter().all(|p| !p.contains("margin") && !p.contains("income")), "margin and futures are not read: {paths:?}");
        assert_eq!(paths.len(), sources, "{venue}: every source it has is read: {paths:?}");
        if sources == 6 { assert!(paths.contains("/sapi/v1/asset/assetDividend") && !paths.iter().any(|p| p.contains("convert") || p.contains("simple-earn")), "{paths:?}"); }
    }
}

/// Binance answers at most 500 dividends a call. A full answer may be cut short, so its window is read again as two
/// disjoint halves ([start, mid], [mid + 1, end]) until each answer is short: 600 dividends are all stored, once each. 500 in one millisecond cannot be split: the run refuses and stores nothing.
#[tokio::test(flavor = "current_thread")]
async fn a_full_dividend_window_is_split_until_whole_and_one_millisecond_full_refuses() {
    use wiremock::{matchers::{method, path, path_regex}, Mock, MockServer, ResponseTemplate};
    let at = 1_789_000_000_000_i64; // 2026-09-09
    for (times, stored) in [((0..600).map(|i| at + i * 60_000).collect::<Vec<i64>>(), true), (vec![at; 500], false)] {
        let (dir, o, s) = common::install();
        let c = o.primary;
        c.execute("UPDATE exchanges SET type = 'Exchanges::Binance', name = 'Binance' WHERE id = ?1", [s.exchange_id]).unwrap();
        let lock = deltabadger::lease::lock(&deltabadger::store::Paths::from_env(&|_|None,dir.path()),chrono::Utc::now()).unwrap();
        deltabadger::lease::claim(&lock,&c,&seed::cipher(),"binance-dividend-test",chrono::Utc::now()).unwrap();
        let server = MockServer::builder().start().await;
        let reply = |body: Value| ResponseTemplate::new(200).set_body_json(body);
        Mock::given(method("GET")).and(path("/api/v3/exchangeInfo")).respond_with(reply(json!({ "symbols": [{ "symbol": "BTCUSDT", "status": "TRADING", "baseAsset": "BTC", "quoteAsset": "USDT" }] }))).mount(&server).await;
        Mock::given(method("GET")).and(path("/api/v3/account")).respond_with(reply(json!({ "balances": [{ "asset": "BTC", "free": "0.1", "locked": "0" }] }))).mount(&server).await;
        Mock::given(method("GET")).and(path("/sapi/v1/convert/tradeFlow")).respond_with(reply(json!({ "list": [], "moreData": false }))).mount(&server).await;
        Mock::given(method("GET")).and(path("/sapi/v1/fiat/payments")).respond_with(reply(json!({ "data": [], "total": 0 }))).mount(&server).await;
        Mock::given(method("GET")).and(path("/sapi/v1/asset/dribblet")).respond_with(reply(json!({ "total": 0, "userAssetDribblets": [] }))).mount(&server).await;
        Mock::given(method("GET")).and(path_regex("^/sapi/v1/simple-earn/.*$")).respond_with(reply(json!({ "rows": [], "total": 0 }))).mount(&server).await;
        Mock::given(method("GET")).and(path_regex("^/(sapi/v1/capital/(deposit/hisrec|withdraw/history)|api/v3/myTrades)$")).respond_with(reply(json!([]))).mount(&server).await;
        // As Binance: startTime and endTime inclusive, the newest `limit` first.
        let dividends = times.clone();
        Mock::given(method("GET")).and(path("/sapi/v1/asset/assetDividend")).respond_with(move |r: &wiremock::Request| {
            let q = |k: &str| r.url.query_pairs().find(|(n, _)| n == k).unwrap().1.parse::<i64>().unwrap();
            let (start, end, limit) = (q("startTime"), q("endTime"), q("limit") as usize);
            let rows: Vec<Value> = dividends.iter().enumerate().rev().filter(|(_, t)| (start..=end).contains(*t)).take(limit)
                .map(|(i, t)| json!({ "id": i, "asset": "BNB", "amount": "0.001", "divTime": t, "enInfo": "Launchpool", "tranId": i })).collect();
            ResponseTemplate::new(200).set_body_json(json!({ "rows": rows, "total": rows.len() }))
        }).mount(&server).await;
        drop(c);
        ran_at(dir.path(), s.api_key_id, "2026-09-19T02:00:05Z", "2026-09-19T02:30:05Z");
        let db = Db::new(Connection::open(dir.path().join("production.sqlite3")).unwrap(), seed::cipher());
        let job = LedgerSync::new(LocalBinance(server.uri()), s.api_key_id);
        let clock = FixedClock("2026-09-20T02:00:00Z".parse().unwrap());
        jobs::run_within_deadline(&job, cx(&db, &clock), vec![Wake::Manual(None)]).await;
        let key = s.api_key_id;
        let (rows, distinct, error): (i64, i64, Option<String>) = db.run(move |c, _| Ok((
            c.query_row("SELECT count(*) FROM account_transactions WHERE tx_id LIKE 'dividend-%'", [], |r| r.get(0)).map_err(|e| e.to_string())?,
            c.query_row("SELECT count(DISTINCT tx_id) FROM account_transactions WHERE tx_id LIKE 'dividend-%'", [], |r| r.get(0)).map_err(|e| e.to_string())?,
            c.query_row("SELECT last_sync_error FROM api_keys WHERE id = ?1", [key], |r| r.get(0)).map_err(|e| e.to_string())?))).await.unwrap();
        if stored {
            assert_eq!((rows, distinct, error.as_deref()), (600, 600, None), "every dividend is stored once");
        } else {
            assert_eq!((rows, error.as_deref()), (0, Some("more dividends in one millisecond than Binance answers at once: nothing was stored")));
        }
    }
}

// ---- an order-woken Binance sync reads only the account's traded pairs (item 3) ----

/// A Binance key with a stored AUSDT trade (id 5), a bot order on CUSDT (no trade of it stored) and a held coin X whose
/// XUSDT was never traded. `synced`: a watermark this credential produced and a healthy ledger_sync.
struct Traded { dir: tempfile::TempDir, server: wiremock::MockServer, key: i64, seen: Cell<usize>, _lock: deltabadger::lease::EngineLock }

async fn traded(synced: bool) -> Traded {
    use wiremock::{matchers::{method, path, path_regex}, Mock, MockServer, ResponseTemplate};
    let (dir, o, s) = common::install();
    let c = o.primary;
    c.execute("UPDATE exchanges SET type = 'Exchanges::Binance', name = 'Binance' WHERE id = ?1", [s.exchange_id]).unwrap();
    let lock = deltabadger::lease::lock(&deltabadger::store::Paths::from_env(&|_| None, dir.path()), chrono::Utc::now()).unwrap();
    deltabadger::lease::claim(&lock, &c, &seed::cipher(), "binance-traded-test", chrono::Utc::now()).unwrap();
    let asset = |symbol: &str| {
        c.execute("INSERT INTO assets (external_id, symbol, name, category, created_at, updated_at) VALUES (?1, ?1, ?1, 'Cryptocurrency', '2026-01-01', '2026-01-01')", [symbol]).unwrap();
        c.last_insert_rowid()
    };
    let (coin, usdt) = (asset("C"), asset("USDT"));
    c.execute("INSERT INTO tickers (exchange_id, ticker, base, quote, base_asset_id, quote_asset_id, base_decimals, quote_decimals, price_decimals, minimum_base_size, \
               minimum_quote_size, trading_enabled, available, created_at, updated_at) VALUES (?1, 'CUSDT', 'C', 'USDT', ?2, ?3, 8, 2, 2, '0.00000001', '1', 1, 1, '2026-01-01', '2026-01-01')",
              rusqlite::params![s.exchange_id, coin, usdt]).unwrap();
    c.execute("INSERT INTO bots (user_id, exchange_id, type, status, settings, transient_data, created_at, updated_at) VALUES (?1, ?2, 'Bots::DcaSingleAsset', 1, '{}', '{}', '2026-01-01', '2026-01-01')",
              [s.user_id, s.exchange_id]).unwrap();
    let bot = c.last_insert_rowid();
    c.execute("INSERT INTO transactions (bot_id, exchange_id, base, quote, base_asset_id, quote_asset_id, external_id, status, side, created_at, updated_at) \
               VALUES (?1, ?2, 'C', 'USDT', ?3, ?4, 'o-1', 0, 0, '2026-09-19 12:00:00', '2026-09-19 12:00:00')", rusqlite::params![bot, s.exchange_id, coin, usdt]).unwrap();
    c.execute("INSERT INTO account_transactions (user_id, exchange_id, api_key_id, tx_id, entry_type, base_currency, base_amount, quote_currency, quote_amount, transacted_at, created_at, updated_at) \
               VALUES (?1, ?2, ?3, 'AUSDT-1-5', 0, 'A', 1, 'USDT', 10, '2026-09-01 00:00:00', '2026-09-01', '2026-09-01')", rusqlite::params![s.user_id, s.exchange_id, s.api_key_id]).unwrap();
    if synced {
        let producer = deltabadger::engine::model::credential_version_by_id(&c, s.api_key_id).unwrap().unwrap();
        let tx = c.unchecked_transaction().unwrap();
        sync::cache::record_ledger(&deltabadger::engine::model::check_credential_result(&tx, &Some(producer.clone())).unwrap(), s.api_key_id, &producer, clock().now()).unwrap();
        tx.commit().unwrap();
        c.execute("UPDATE api_keys SET last_synced_at = '2026-09-19 00:00:00' WHERE id = ?1", [s.api_key_id]).unwrap();
        deltabadger::jobs::state::record_success(&c, jobs::LEDGER_SYNC, Some(&s.api_key_id.to_string()), "2026-09-19T02:00:00Z".parse().unwrap()).unwrap();
    }
    let server = MockServer::start().await;
    let reply = |body: Value| ResponseTemplate::new(200).set_body_json(body);
    let pair = |name: &str, base: &str| json!({ "symbol": name, "status": "TRADING", "baseAsset": base, "quoteAsset": "USDT" });
    Mock::given(method("GET")).and(path("/api/v3/exchangeInfo")).respond_with(reply(json!({ "symbols": [pair("AUSDT", "A"), pair("CUSDT", "C"), pair("XUSDT", "X")] }))).mount(&server).await;
    Mock::given(method("GET")).and(path("/api/v3/account")).respond_with(reply(json!({ "balances": [{ "asset": "X", "free": "1", "locked": "0" }] }))).mount(&server).await;
    Mock::given(method("GET")).and(path("/sapi/v1/convert/tradeFlow")).respond_with(reply(json!({ "list": [], "moreData": false }))).mount(&server).await;
    Mock::given(method("GET")).and(path("/sapi/v1/fiat/payments")).respond_with(reply(json!({ "data": [], "total": 0 }))).mount(&server).await;
    Mock::given(method("GET")).and(path("/sapi/v1/asset/dribblet")).respond_with(reply(json!({ "total": 0, "userAssetDribblets": [] }))).mount(&server).await;
    Mock::given(method("GET")).and(path_regex("^/sapi/v1/(asset/assetDividend|simple-earn/.*)$")).respond_with(reply(json!({ "rows": [], "total": 0 }))).mount(&server).await;
    Mock::given(method("GET")).and(path_regex("^/(sapi/v1/capital/(deposit/hisrec|withdraw/history)|api/v3/myTrades)$")).respond_with(reply(json!([]))).mount(&server).await;
    Traded { dir, server, key: s.api_key_id, seen: Cell::new(0), _lock: lock }
}

fn order() -> Wake { Wake::Event(EngineEvent::OrderRecorded { bot_id: 1, transaction_id: 1 }) }

impl Traded {
    /// One run of the key's ledger job on `wakes`, its success recorded as the runner records it: the outcome, and the pairs
    /// whose trades it read with the id each read from.
    async fn run(&self, wakes: Vec<Wake>) -> (Outcome, Vec<(String, String)>) {
        let db = Db::new(Connection::open(self.dir.path().join("production.sqlite3")).unwrap(), seed::cipher());
        let fixed = clock();
        let outcome = jobs::run_within_deadline(&LedgerSync::new(LocalBinance(self.server.uri()), self.key), cx(&db, &fixed), wakes).await;
        if outcome == Outcome::Done {
            let key = self.key.to_string();
            db.run(move |c, _| deltabadger::jobs::state::record_success(c, jobs::LEDGER_SYNC, Some(&key), clock().now())).await.unwrap();
        }
        let requests = self.server.received_requests().await.unwrap();
        let mut read: Vec<(String, String)> = requests[self.seen.replace(requests.len())..].iter().filter(|r| r.url.path() == "/api/v3/myTrades").map(|r| {
            let q = |k: &str| r.url.query_pairs().find(|(n, _)| n == k).map(|(_, v)| v.to_string()).unwrap_or_default();
            (q("symbol"), q("fromId"))
        }).collect();
        read.sort();
        (outcome, read)
    }
    fn state(&self, job: &str) -> deltabadger::jobs::state::JobState {
        deltabadger::jobs::state::read(&Connection::open(self.dir.path().join("production.sqlite3")).unwrap(), job, Some(&self.key.to_string())).unwrap()
    }
}

fn pairs(read: &[(&str, &str)]) -> Vec<(String, String)> { read.iter().map(|(s, f)| (s.to_string(), f.to_string())).collect() }
const NARROW: [(&str, &str); 2] = [("AUSDT", "6"), ("CUSDT", "0")];
const WIDE: [(&str, &str); 3] = [("AUSDT", "6"), ("CUSDT", "0"), ("XUSDT", "0")];

/// An order wakes the sync: it reads the pairs with stored trades (from past the largest id stored) and the pairs of the
/// account's bot orders, never a held coin's untraded pair; its Done leaves the wide record alone. The nightly run reads
/// that pair too, and records a wide completion.
#[tokio::test(flavor = "current_thread")]
async fn an_order_woken_binance_sync_reads_only_the_traded_pairs_and_the_nightly_one_reads_every_held_coins() {
    let t = traded(true).await;
    assert_eq!(t.run(vec![order()]).await, (Outcome::Done, pairs(&NARROW)));
    assert_eq!(t.state(jobs::LEDGER_SYNC).last_success_at, Some(clock().now()));
    assert_eq!(t.state("ledger_sync_wide").last_success_at, None, "a narrow Done is no wide completion");
    assert_eq!(t.run(vec![Wake::Schedule]).await, (Outcome::Done, pairs(&WIDE)));
    assert_eq!(t.state("ledger_sync_wide").last_success_at, Some(clock().now()), "a wide Done is");
}

/// A sold position's settlement wakes the sync as an order does: narrow.
#[tokio::test(flavor = "current_thread")]
async fn a_settled_sale_wakes_a_narrow_binance_sync() {
    let t = traded(true).await;
    assert_eq!(t.run(vec![Wake::Event(EngineEvent::SaleSettled { bot_id: 1 })]).await, (Outcome::Done, pairs(&NARROW)));
}

/// A run any other wake joined (the button, a key save, a Merge) reads wide, as does a first import an order woke.
#[tokio::test(flavor = "current_thread")]
async fn a_mixed_wake_or_a_first_import_reads_every_held_coins_pairs() {
    let t = traded(true).await;
    assert_eq!(t.run(vec![order(), Wake::Manual(None)]).await, (Outcome::Done, pairs(&WIDE)), "a mixed batch is wide");
    assert!(t.state("ledger_sync_wide").last_success_at.is_some());
    let t = traded(false).await;
    let (outcome, read) = t.run(vec![order()]).await;
    assert_eq!(outcome, Outcome::Done);
    assert!(read.iter().any(|(s, _)| s == "XUSDT"), "a first import never narrows: {read:?}");
    assert!(t.state("ledger_sync_wide").last_success_at.is_some(), "and is a wide completion");
}

/// A wide import that failed, or never finished, is retried wide even when an order is what wakes it.
#[tokio::test(flavor = "current_thread")]
async fn an_order_after_a_failed_or_unfinished_sync_reads_wide() {
    let t = traded(true).await;
    let key = t.key.to_string();
    deltabadger::jobs::state::record_error(&Connection::open(t.dir.path().join("production.sqlite3")).unwrap(), jobs::LEDGER_SYNC, Some(&key), "2026-09-19T03:00:00Z".parse().unwrap(), "boom").unwrap();
    assert_eq!(t.run(vec![order()]).await, (Outcome::Done, pairs(&WIDE)), "an error after the last success");
    let t = traded(true).await;
    deltabadger::jobs::state::mark_incomplete(&Connection::open(t.dir.path().join("production.sqlite3")).unwrap(), jobs::LEDGER_SYNC, Some(&t.key.to_string()), "2026-09-19T03:00:00Z".parse().unwrap()).unwrap();
    assert_eq!(t.run(vec![order()]).await, (Outcome::Done, pairs(&WIDE)), "an import left incomplete");
}

// ---- between two wide reads a Binance key asks only the pairs that can have a new trade (PLAN-binance-fewer-pairs) ----

/// `Traded` with a Binance of its own: pairs (name, base, quote, trading), spot balances, trades per pair (id, time) and a
/// withdrawal, all changed between runs. Each trade buys 1 of the base for 1 of the quote.
#[derive(Default)]
struct Venue { pairs: Vec<(&'static str, &'static str, &'static str, bool)>, spot: Vec<(&'static str, &'static str)>, trades: Vec<(&'static str, i64, &'static str)>, withdrawn: Vec<(&'static str, &'static str)>, refuse: bool }
struct Fewer { t: Traded, venue: Arc<std::sync::Mutex<Venue>> }
const NIGHTS: [&str; 8] = ["2026-09-20T02:00:00Z", "2026-09-21T02:00:00Z", "2026-09-22T02:00:00Z", "2026-09-23T02:00:00Z", "2026-09-24T02:00:00Z", "2026-09-25T02:00:00Z", "2026-09-26T02:00:00Z", "2026-09-27T02:00:00Z"];

async fn fewer() -> Fewer {
    use wiremock::{matchers::{method, path}, Mock, ResponseTemplate};
    let t = traded(true).await;
    let venue = Arc::new(std::sync::Mutex::new(Venue {
        pairs: vec![("AUSDT", "A", "USDT", true), ("CUSDT", "C", "USDT", true), ("XUSDT", "X", "USDT", true), ("YUSDT", "Y", "USDT", true), ("XY", "X", "Y", true), ("HUSDT", "H", "USDT", false), ("YZ", "Y", "Z", true)],
        spot: vec![("X", "1"), ("USDT", "100")], ..Default::default() }));
    let on = |p: &str| Mock::given(method("GET")).and(path(p.to_string()));
    let ok = |body: Value| ResponseTemplate::new(200).set_body_json(body);
    let ms = |t: &str| t.parse::<chrono::DateTime<chrono::Utc>>().unwrap().timestamp_millis();
    let v = venue.clone();
    on("/api/v3/exchangeInfo").respond_with(move |_: &wiremock::Request| ok(json!({ "symbols": v.lock().unwrap().pairs.iter().map(|(n, b, q, on)| json!({ "symbol": n, "status": if *on { "TRADING" } else { "BREAK" }, "baseAsset": b, "quoteAsset": q })).collect::<Vec<_>>() }))).with_priority(1).mount(&t.server).await;
    let v = venue.clone();
    on("/api/v3/account").respond_with(move |_: &wiremock::Request| ok(json!({ "balances": v.lock().unwrap().spot.iter().map(|(a, n)| json!({ "asset": a, "free": n, "locked": "0" })).collect::<Vec<_>>() }))).with_priority(1).mount(&t.server).await;
    let v = venue.clone();
    on("/sapi/v1/capital/withdraw/history").respond_with(move |r: &wiremock::Request| {
        let q = |k: &str| r.url.query_pairs().find(|(n, _)| n == k).unwrap().1.parse::<i64>().unwrap();
        ok(json!(v.lock().unwrap().withdrawn.iter().filter(|(_, at)| (q("startTime")..=q("endTime")).contains(&ms(at))).map(|(coin, at)| json!({ "id": format!("w{coin}"), "amount": "1", "transactionFee": "0", "coin": coin, "status": 6,
            "address": "a", "txId": format!("0x{coin}"), "applyTime": at.replace('T', " ").replace('Z', ""), "network": "N", "transferType": 0 })).collect::<Vec<_>>()))
    }).with_priority(1).mount(&t.server).await;
    let v = venue.clone();
    on("/api/v3/myTrades").respond_with(move |r: &wiremock::Request| {
        let q = |k: &str| r.url.query_pairs().find(|(n, _)| n == k).unwrap().1.to_string();
        let (v, symbol, from) = (v.lock().unwrap(), q("symbol"), q("fromId").parse::<i64>().unwrap());
        if v.refuse { return ResponseTemplate::new(400).set_body_json(json!({ "code": -1100, "msg": "no" })); }
        ok(json!(v.trades.iter().filter(|(s, id, _)| *s == symbol && *id >= from).map(|(s, id, at)| json!({ "symbol": s, "id": id, "orderId": id, "price": "1", "qty": "1", "quoteQty": "1", "commission": "0", "commissionAsset": "BNB",
            "time": ms(at), "isBuyer": true, "isMaker": false, "isBestMatch": true })).collect::<Vec<_>>()))
    }).with_priority(1).mount(&t.server).await;
    Fewer { t, venue }
}

impl Fewer {
    fn db(&self) -> Connection { Connection::open(self.t.dir.path().join("production.sqlite3")).unwrap() }
    fn set(&self, change: impl FnOnce(&mut Venue)) { change(&mut self.venue.lock().unwrap()) }
    /// One run at `at`, recorded as the runner records it: the pairs it asked.
    async fn at(&self, at: &str, wakes: Vec<Wake>) -> Vec<String> {
        let (db, clock) = (Db::new(self.db(), seed::cipher()), FixedClock(at.parse().unwrap()));
        let outcome = jobs::run_within_deadline(&LedgerSync::new(LocalBinance(self.t.server.uri()), self.t.key), cx(&db, &clock), wakes).await;
        let key = self.t.key.to_string();
        match &outcome {
            Outcome::Done => deltabadger::jobs::state::record_success(&self.db(), jobs::LEDGER_SYNC, Some(&key), clock.0).unwrap(),
            Outcome::Failed(e) => deltabadger::jobs::state::record_error(&self.db(), jobs::LEDGER_SYNC, Some(&key), clock.0, e).unwrap(),
            other => panic!("{other:?}"),
        }
        let requests = self.t.server.received_requests().await.unwrap();
        let mut asked: Vec<String> = requests[self.t.seen.replace(requests.len())..].iter().filter(|r| r.url.path() == "/api/v3/myTrades")
            .map(|r| r.url.query_pairs().find(|(n, _)| n == "symbol").unwrap().1.to_string()).collect();
        asked.sort();
        asked
    }
    async fn press(&self, at: &str) -> Vec<String> { self.at(at, vec![Wake::Manual(None)]).await }
    fn wide(&self) -> Option<chrono::DateTime<chrono::Utc>> { self.t.state("ledger_sync_wide").last_success_at }
    fn stored(&self, pair: &str) -> i64 { self.db().query_row("SELECT count(*) FROM account_transactions WHERE tx_id LIKE ?1", [format!("{pair}-%")], |r| r.get(0)).unwrap() }
    /// The first wide read, then the runs up to the night before the next one: that night's index.
    async fn until_wide(&self) -> usize {
        assert!(self.press(NIGHTS[0]).await.contains(&"XUSDT".to_string()), "no snapshot: wide");
        let first = self.wide();
        (1..=5).find(|n| deltabadger::sync::binance_pairs::due(&self.version(), first, NIGHTS[*n].parse().unwrap())).expect("within five nights")
    }
    fn version(&self) -> deltabadger::engine::model::CredentialVersion { deltabadger::engine::model::credential_version_by_id(&self.db(), self.t.key).unwrap().unwrap() }
}
fn at_hour(night: usize, hour: u32) -> String { NIGHTS[night].replace("T02:", &format!("T{hour:02}:")) }

/// The first read is wide and leaves a snapshot; the next asks only the traded and bot pairs, and is no wide completion.
/// A pair whose two coins both moved is asked too, a halted one included; one with a single moved coin is not.
#[tokio::test(flavor = "current_thread")]
async fn a_binance_sync_asks_the_traded_pairs_and_those_whose_both_coins_moved() {
    let f = fewer().await;
    assert_eq!(f.press(NIGHTS[0]).await, ["AUSDT", "CUSDT", "XUSDT", "XY", "YUSDT"], "wide: every trading pair of USDT or X");
    let wide = f.wide();
    assert_eq!(wide, Some(NIGHTS[0].parse().unwrap()));
    assert_eq!(f.press("2026-09-20T03:00:00Z").await, ["AUSDT", "CUSDT"], "nothing moved");
    f.set(|v| { v.spot = vec![("X", "1"), ("USDT", "90"), ("Y", "10")]; v.trades = vec![("YUSDT", 7, "2026-09-20T03:30:00Z")]; });
    assert_eq!(f.press("2026-09-20T04:00:00Z").await, ["AUSDT", "CUSDT", "YUSDT"], "Y and USDT moved; X did not");
    assert_eq!(f.stored("YUSDT"), 1);
    f.set(|v| v.spot = vec![("X", "1"), ("USDT", "80"), ("H", "10")]);
    let asked = f.press("2026-09-20T05:00:00Z").await;
    assert!(asked.contains(&"HUSDT".into()) && !asked.contains(&"XUSDT".into()), "a halted pair, and Y gone to nothing moved: {asked:?}");
    assert_eq!(f.wide(), wide, "only a wide read is a wide completion");
}

/// A coin bought and withdrawn between two runs leaves no balance change: the withdrawal names it, also when an order-woken
/// run imported it first.
#[tokio::test(flavor = "current_thread")]
async fn a_coin_bought_and_withdrawn_between_two_syncs_is_asked() {
    for order_first in [false, true] {
        let f = fewer().await;
        f.press(NIGHTS[0]).await;
        f.set(|v| { v.spot = vec![("X", "1"), ("USDT", "90")]; v.trades = vec![("YUSDT", 7, "2026-09-20T03:30:00Z")]; v.withdrawn = vec![("Y", "2026-09-20T04:00:00Z")]; });
        if order_first { assert_eq!(f.at("2026-09-20T04:30:00Z", vec![order()]).await, ["AUSDT", "CUSDT"]); }
        assert!(f.press("2026-09-20T05:00:00Z").await.contains(&"YUSDT".into()), "order first: {order_first}");
        assert_eq!(f.stored("YUSDT"), 1);
    }
}

/// What a selective read cannot see, the wide read within five nights finds, whole and once: a round trip on a new pair, a
/// pair halted since, one listed and halted since, one that reopened for a night, and a chain of coins never held.
#[tokio::test(flavor = "current_thread")]
async fn the_wide_night_finds_what_the_selective_ones_missed() {
    let f = fewer().await;
    let night = f.until_wide().await;
    f.set(|v| {
        v.trades = vec![("YUSDT", 7, "2026-09-20T02:30:00Z"), ("YUSDT", 8, "2026-09-20T02:31:00Z"), ("XY", 3, "2026-09-20T02:30:00Z"), ("LUSDT", 4, "2026-09-20T02:40:00Z"), ("HUSDT", 5, "2026-09-20T02:45:00Z"),
                        ("YZ", 6, "2026-09-20T02:50:00Z")];
        v.pairs.push(("LUSDT", "L", "USDT", false));
        v.pairs.iter_mut().find(|p| p.0 == "XY").unwrap().3 = false; // traded, then halted
        v.pairs.iter_mut().find(|p| p.0 == "HUSDT").unwrap().3 = true; // reopened for one run
    });
    assert_eq!(f.press(&at_hour(0, 3)).await, ["AUSDT", "CUSDT"]);
    f.set(|v| v.pairs.iter_mut().find(|p| p.0 == "HUSDT").unwrap().3 = false);
    let asked = f.at(NIGHTS[night], vec![Wake::Schedule]).await;
    assert_eq!(asked, ["AUSDT", "CUSDT", "HUSDT", "LUSDT", "XUSDT", "XY", "YUSDT", "YZ"], "YZ follows from YUSDT's trades");
    assert_eq!(["YUSDT", "XY", "LUSDT", "HUSDT", "YZ"].map(|p| f.stored(p)), [2, 2, 1, 1, 2], "a crypto pair's trade is two legs");
    assert_eq!(f.wide(), Some(NIGHTS[night].parse().unwrap()));
}

/// A coin in spot for one run only, gone before the wide night with no row naming it: its pairs are asked that night.
#[tokio::test(flavor = "current_thread")]
async fn a_coin_seen_between_two_wide_reads_is_not_forgotten() {
    let f = fewer().await;
    let night = f.until_wide().await;
    f.set(|v| { v.pairs.push(("QW", "Q", "W", true)); v.spot.push(("Q", "1")); });
    assert_eq!(f.press(&at_hour(0, 3)).await, ["AUSDT", "CUSDT"], "only Q moved");
    f.set(|v| v.spot.retain(|(c, _)| *c != "Q"));
    assert!(f.at(NIGHTS[night], vec![Wake::Schedule]).await.contains(&"QW".into()));
}

/// What an order-woken run alone saw counts too: a pair that traded on only while it ran, and a coin in spot only then, are
/// asked by the next wide read. It takes nothing away: what moved is still seen by the next selective run.
#[tokio::test(flavor = "current_thread")]
async fn an_order_woken_read_leaves_what_it_saw() {
    let f = fewer().await;
    let night = f.until_wide().await;
    f.set(|v| { v.pairs.push(("QW", "Q", "W", true)); v.spot = vec![("X", "1"), ("USDT", "90"), ("Y", "10"), ("Q", "1")]; v.pairs.iter_mut().find(|p| p.0 == "HUSDT").unwrap().3 = true; });
    assert_eq!(f.at(&at_hour(0, 3), vec![order()]).await, ["AUSDT", "CUSDT"]);
    f.set(|v| { v.spot.retain(|(c, _)| *c != "Q"); v.pairs.iter_mut().find(|p| p.0 == "HUSDT").unwrap().3 = false; });
    assert_eq!(f.press(&at_hour(0, 4)).await, ["AUSDT", "CUSDT", "YUSDT"]);
    let asked = f.at(NIGHTS[night], vec![Wake::Schedule]).await;
    assert!(asked.contains(&"HUSDT".into()) && asked.contains(&"QW".into()), "{asked:?}");
}

/// A transfer Binance lists only after the snapshot, dated hours before it, names its coin in the run that first reads it;
/// read again in the overlap it names nothing.
#[tokio::test(flavor = "current_thread")]
async fn a_transfer_settled_late_names_its_coin_once() {
    let f = fewer().await;
    f.press(NIGHTS[0]).await;
    f.set(|v| { v.spot = vec![("X", "1"), ("USDT", "90")]; v.withdrawn = vec![("Y", "2026-09-19T20:00:00Z")]; });
    assert_eq!(f.press(&at_hour(0, 3)).await, ["AUSDT", "CUSDT", "YUSDT"], "USDT moved, and the row names Y");
    f.set(|v| v.spot = vec![("X", "1"), ("USDT", "80")]);
    f.press(&at_hour(0, 4)).await; // the row this key stored last run still counts
    f.set(|v| v.spot = vec![("X", "1"), ("USDT", "70")]);
    assert_eq!(f.press(&at_hour(0, 5)).await, ["AUSDT", "CUSDT"], "an old row read again");
}

/// An account whose import found no row has no watermark, so its next run is a first import again: it too asks the pairs of a
/// coin only the last read saw in spot.
#[tokio::test(flavor = "current_thread")]
async fn a_full_read_asks_the_coins_the_last_one_held() {
    let f = fewer().await;
    f.set(|v| { v.pairs.push(("QW", "Q", "W", true)); v.spot.push(("Q", "1")); });
    f.press(NIGHTS[0]).await;
    f.db().execute("UPDATE api_keys SET last_synced_at = NULL", []).unwrap();
    f.set(|v| v.spot.retain(|(c, _)| *c != "Q"));
    let asked = f.press(&at_hour(0, 3)).await;
    assert!(asked.contains(&"QW".into()) && asked.contains(&"HUSDT".into()), "a full import: {asked:?}");
}

/// A wide read is due once in every five nights, at a night the key's credential draws; one that fails stays due, a failed
/// selective one is followed by a selective one that still sees the movement.
#[tokio::test(flavor = "current_thread")]
async fn a_failed_binance_read_keeps_what_was_due_and_what_moved() {
    let f = fewer().await;
    let night = f.until_wide().await;
    f.set(|v| { v.spot = vec![("X", "1"), ("USDT", "90"), ("Y", "10")]; v.refuse = true; });
    f.press(&at_hour(0, 3)).await;
    f.set(|v| v.refuse = false);
    assert_eq!(f.press(&at_hour(0, 4)).await, ["AUSDT", "CUSDT", "YUSDT"], "selective after a failure, the movement still seen");
    f.set(|v| v.refuse = true);
    f.at(NIGHTS[night], vec![Wake::Schedule]).await;
    f.set(|v| v.refuse = false);
    assert!(f.at(NIGHTS[night + 1], vec![Wake::Schedule]).await.contains(&"XUSDT".into()), "the failed wide night is made up for");
    let (version, wide) = (f.version(), f.wide());
    let days: Vec<bool> = (1..=5).map(|d| deltabadger::sync::binance_pairs::due(&version, wide, NIGHTS[night + 1].parse::<chrono::DateTime<chrono::Utc>>().unwrap() + chrono::Duration::days(d))).collect();
    assert!(days[4] && days.is_sorted(), "due within five nights, then until it is read: {days:?}");
}

/// A Merge asks for a wide read: the next one is, once, and records when it began. A request that arrives after a read
/// began outlives it. Another credential's or an unreadable snapshot is none.
#[tokio::test(flavor = "current_thread")]
async fn a_wanted_wide_read_is_made_once() {
    use deltabadger::sync::binance_pairs;
    let f = fewer().await;
    f.press(NIGHTS[0]).await;
    binance_pairs::want_wide(&f.db(), f.t.key, at_hour(0, 3).parse().unwrap()).unwrap();
    assert!(f.press(&at_hour(0, 4)).await.contains(&"XUSDT".into()));
    assert_eq!(f.wide(), Some(at_hour(0, 4).parse().unwrap()));
    assert_eq!(f.press(&at_hour(0, 5)).await, ["AUSDT", "CUSDT"], "asked for once");
    // Asked for at 07:00, while a read that began at 06:00 is under way: that one does not answer it.
    binance_pairs::want_wide(&f.db(), f.t.key, at_hour(0, 7).parse().unwrap()).unwrap();
    f.press(&at_hour(0, 6)).await;
    assert!(f.press(&at_hour(0, 8)).await.contains(&"XUSDT".into()), "still wanted");
    assert_eq!(f.press(&at_hour(0, 9)).await, ["AUSDT", "CUSDT"]);
    f.db().execute("UPDATE app_configs SET value = 'x' WHERE key = ?1", [format!("rust_sync.binance_pairs:{}", f.t.key)]).unwrap();
    assert!(f.press(&at_hour(0, 10)).await.contains(&"XUSDT".into()), "an unreadable snapshot is none");
}

/// A store stopped between two write units never leaves one leg of a crypto trade: the cursor would pass its mate.
#[tokio::test(flavor = "current_thread")]
async fn a_stopped_store_never_splits_the_legs_of_a_trade() {
    let f = fewer().await;
    f.set(|v| v.trades = std::iter::once(("XUSDT", 1, "2026-09-20T01:00:00Z")).chain((0..80).map(|n| ("XY", n, "2026-09-20T01:30:00Z"))).collect());
    f.db().execute_batch("CREATE TRIGGER stop BEFORE INSERT ON account_transactions WHEN NEW.tx_id LIKE 'XY-60-%' BEGIN SELECT RAISE(ABORT, 'stop'); END").unwrap();
    f.press(NIGHTS[0]).await;
    let half: i64 = f.db().query_row("SELECT count(*) FROM (SELECT 1 FROM account_transactions WHERE tx_id LIKE 'XY-%' GROUP BY replace(replace(tx_id, '-in', ''), '-out', '') HAVING count(*) = 1)", [], |r| r.get(0)).unwrap();
    assert!(f.stored("XY") > 0 && half == 0, "{} legs, {half} alone", f.stored("XY"));
    f.db().execute_batch("DROP TRIGGER stop").unwrap();
    f.press(&at_hour(0, 3)).await;
    assert_eq!(f.stored("XY"), 160);
}

/// Utilities::Currency.exchange_rate holds a fiat rate 12 hours for every later reader. Through the live scheduler's own
/// path (each run builds its market-data client afresh), a balance sync a minute after another uses the first run's rate
/// and does not ask for the rates again.
#[tokio::test(flavor = "current_thread")]
async fn a_fiat_rate_outlives_the_run_that_asked_for_it() {
    use wiremock::{matchers::{method, path}, Mock, MockServer, ResponseTemplate};
    use deltabadger::jobs::{data_api::{DataApi, RateCache}, resolve};
    let (_dir, o, s) = common::install(); // Kraken's BTC, EUR (Currency) and XBT/EUR: made Binance's below
    let c = o.primary;
    c.execute("UPDATE exchanges SET type = 'Exchanges::Binance', name = 'Binance' WHERE id = ?1", [s.exchange_id]).unwrap();
    c.execute("UPDATE tickers SET ticker = 'BTCEUR', base = 'BTC' WHERE id = ?1", [s.ticker_id]).unwrap();
    for asset in [s.btc, s.quote] {
        c.execute("INSERT INTO exchange_assets (exchange_id, asset_id, available, created_at, updated_at) VALUES (?1, ?2, 1, '2026-01-01 00:00:00', '2026-01-01 00:00:00')",
                  [s.exchange_id, asset]).unwrap();
    }
    let server = MockServer::start().await;
    let reply = |body: Value| ResponseTemplate::new(200).set_body_json(body);
    Mock::given(method("GET")).and(path("/api/v3/account")).respond_with(reply(json!({ "balances": [
        { "asset": "BTC", "free": "0.1", "locked": "0" }, { "asset": "EUR", "free": "50", "locked": "0" }] }))).mount(&server).await;
    Mock::given(method("GET")).and(path("/api/v1/exchange_rates")).respond_with(reply(json!({ "data": { "usd": { "value": 1.1 }, "eur": { "value": 1 } } }))).mount(&server).await;
    Mock::given(method("GET")).and(path("/api/v1/prices")).respond_with(reply(json!({ "data": { "bitcoin": { "usd": 60000 } } }))).mount(&server).await;
    let at = |t: &str| t.parse::<chrono::DateTime<chrono::Utc>>().unwrap();
    for (key, value) in [("market_data_provider", "deltabadger".to_string()), ("market_data_url", server.uri()), ("market_data_token", "t".into())] {
        deltabadger::app_config::set(&c, &seed::cipher(), key, &value, at("2026-09-20T02:00:00Z")).unwrap();
    }
    let venues = LocalBinance(server.uri());
    let resolve = resolve::all(venues.clone(), Rc::new(None::<DataApi<deltabadger::venue::http::ReqwestTransport>>), deltabadger::tracker::jobs::system_wall());
    let job = resolve::configured_with(resolve(jobs::BALANCE_SYNC, Some(&s.api_key_id.to_string())).unwrap(), &|_| None, std::sync::Arc::new(RateCache::default()), venues);
    let db = Db::new(c, seed::cipher());
    for t in ["2026-09-20T02:30:00Z", "2026-09-20T02:31:00Z"] {
        assert_eq!(job.run(cx(&db, &FixedClock(at(t))), vec![Wake::Schedule]).await, Outcome::Done, "{t}");
    }
    let requests = server.received_requests().await.unwrap();
    let asked = |p: &str| requests.iter().filter(|r| r.url.path() == p).count();
    assert_eq!(asked("/api/v3/account"), 2, "both runs synced");
    let eur: f64 = db.run(move |c, _| c.query_row("SELECT usd_price FROM exchange_account_balances WHERE asset_id = ?1", [s.quote], |r| r.get(0)).map_err(|e| e.to_string())).await.unwrap();
    assert_eq!(eur, 1.1, "EUR at the first run's rate");
    let paths: Vec<String> = requests.iter().map(|r| r.url.path().to_string()).collect();
    assert_eq!(asked("/api/v1/exchange_rates"), 1, "the second run used the first run's rate: {paths:?}");
}

/// A tick refused because this key's ledger needed a refresh hands its checkpoint back and stays due (engine::tick::unclaim).
/// The scheduler wakes the engine once a ledger sync's success is recorded, so that bot is sized again at once from the
/// refreshed ledger. A failed sync wakes nothing: the bot stays refused until a sync completes.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_recorded_ledger_success_wakes_the_engine_and_a_failure_does_not() {
    for (reply, wakes) in [(ok(json!([])), true), (json!({ "status": 401, "body": { "code": 40_110_000, "message": "unauthorized." } }), false)] {
        let (dir, _db, s) = install();
        let clock = tokio_clock("2026-09-19T13:30:00Z");
        ran_at(dir.path(), s.api_key_id, "2026-09-19T02:00:05Z", "2026-09-19T02:30:05Z");
        let job = LedgerSync::new(Scripted(ScriptedTransport::from_script(&json!({ ACTIVITIES: [reply] }))), s.api_key_id);
        let mut engine = deltabadger::engine::events::EngineEvents::default();
        let rx = engine.subscribe();
        let sched = deltabadger::jobs::Scheduler::new(Connection::open(dir.path().join("production.sqlite3")).unwrap(), seed::cipher(), vec![Box::new(job)], Some(rx))
            .with_resolver(deltabadger::jobs::resolve::all(Scripted(ScriptedTransport::from_script(&json!({}))), Rc::new(None::<deltabadger::jobs::data_api::DataApi<ScriptedTransport>>), deltabadger::tracker::jobs::system_wall()));
        let wake = Arc::new(tokio::sync::Notify::new());
        sched.wakers().attach_engine(wake.clone());
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let (ended, ()) = tokio::join!(sched.run(stopped, &clock), async {
            engine.send(EngineEvent::OrderRecorded { bot_id: 1, transaction_id: 1 });
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            stop.send(true).unwrap();
        });
        ended.unwrap();
        let woken = tokio::time::timeout(std::time::Duration::ZERO, wake.notified()).await.is_ok();
        assert_eq!(woken, wakes, "{:?}", record(dir.path(), jobs::LEDGER_SYNC, s.api_key_id));
    }
}

/// D-ALPACA-SPLIT-GROUPING: sync real activities, then walk the stored adjustments through
/// the tracker quantity rules and the FIFO engine shared with tax. Half the final position
/// must still carry half the original $900 basis and the original acquisition date.
async fn split_grouping_case(batches: Vec<Vec<Value>>, expected: &str, expected_rows: i64) {
    use deltabadger::{figures::{at::At, dec::Dec}, tracker::{rows::Kind, walk::{self, Engine, Row}}};
    let (_dir, db, s) = install();
    for batch in &batches {
        let (_, v) = venue(json!({ACTIVITIES: [ok(json!(batch))]}));
        ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    }
    let mut expected_legs = std::collections::BTreeMap::new();
    for leg in batches.iter().flatten().filter(|a|a["activity_type"]=="SPLIT") {
        let mut normalized=leg.clone(); normalized["corporate_action"]=json!("split");
        expected_legs.insert(leg["id"].as_str().unwrap().to_string(),normalized);
    }
    let retained=one::<String>(&db,"SELECT json_group_array(raw_data) FROM account_transactions WHERE entry_type=15").await;
    let mut actual_legs=std::collections::BTreeMap::new();
    for raw in serde_json::from_str::<Vec<String>>(&retained).unwrap() {
        let raw:Value=serde_json::from_str(&raw).unwrap();
        for text in raw["rust_split_legs"].as_array().unwrap() {
            let leg:Value=serde_json::from_str(text.as_str().unwrap()).unwrap();
            assert!(actual_legs.insert(leg["id"].as_str().unwrap().to_string(),leg).is_none());
        }
    }
    assert_eq!(actual_legs,expected_legs,"every leg's latest complete payload survives");
    let snapshot = one::<String>(&db, "SELECT json_group_array(json_array(id,base_amount,raw_data,updated_at)) FROM account_transactions WHERE entry_type=15 ORDER BY id").await;
    let (_, v) = venue(json!({ACTIVITIES: [ok(json!(batches.last().unwrap()))]}));
    let repeat = ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    assert_eq!(repeat.imported, 0, "an identical replay changes nothing");
    assert_eq!(snapshot, one::<String>(&db, "SELECT json_group_array(json_array(id,base_amount,raw_data,updated_at)) FROM account_transactions WHERE entry_type=15 ORDER BY id").await);
    assert_eq!(one::<i64>(&db, "SELECT count(*) FROM account_transactions WHERE entry_type=15").await, expected_rows);
    let amounts = db.run(|c, _| {
        let mut q = c.prepare("SELECT CAST(base_amount AS TEXT) FROM account_transactions WHERE entry_type=15 ORDER BY transacted_at,id").map_err(|e|e.to_string())?;
        let amounts = q.query_map([], |r| r.get::<_,String>(0)).map_err(|e|e.to_string())?.collect::<Result<Vec<_>,_>>().map_err(|e|e.to_string());
        amounts
    }).await.unwrap();
    let dec = |s: &str| Dec::parse(s).unwrap();
    let acquired = At::from_sql("2026-09-01T12:00:00Z").unwrap();
    let row = |uid, kind, amount: Dec, fiat_value: Dec, at| Row {
        uid, kind, base:deltabadger::tracker::spellings::Label::spelled("AAPL"), amount, fiat_value, at, quote:Some(deltabadger::tracker::spellings::Label::spelled("USD")), quote_amount:None,
        fee_fiat_value:Dec::zero(), fee_currency:None, fee_amount:None, group:None, price_missing:false,
        value_missing:Some(false), exchange:"alpaca".into(), linked:false, transfer_fee:None, swap_fiat_cost:None,
        swap_stable_cost:None, per_share:None, to_exchange:None, account:1, to_account:None, to_base: None, orphan:false, opening:false, stated_value:false, fee_missing:false, class:None,
    };
    let mut rows = vec![row(0,Kind::Buy,dec("10"),dec("900"),acquired)];
    let mut held = dec("10");
    for amount in amounts {
        let amount = dec(&amount);
        let moves = walk::quantity_moves(Kind::Adjustment,&deltabadger::tracker::spellings::Label::spelled("AAPL"),&amount,None,None,false,None).unwrap();
        held = (&held + &moves[0].1).unwrap();
        rows.push(row(rows.len(),Kind::Adjustment,amount,Dec::zero(),At::from_sql("2026-09-15T00:00:00Z").unwrap()));
    }
    assert_eq!(held,dec(expected),"holdings from the stored ledger");
    let half = held.div(&dec("2")).unwrap();
    rows.push(row(rows.len(),Kind::Sell,half.clone(),dec("700"),At::from_sql("2026-09-19T12:00:00Z").unwrap()));
    let mut engine = Engine::new(true);
    engine.calculate(&rows).unwrap();
    assert_eq!(engine.disposals.len(),1);
    let disposal = &engine.disposals[0];
    assert_eq!(disposal.amount,half);
    assert_eq!(disposal.cost_basis,dec("450"));
    assert_eq!(disposal.acquired,Some(acquired));
    assert!(!engine.uncovered);
    // Opening inference must see the same daily net as FIFO, in both account scopes.
    use deltabadger::tracker::{fx::FxTable, prices::{Reference, PriceService, Unfetched}};
    let reference = Reference::default();
    let fx = FxTable::default();
    let mut fetcher = Unfetched;
    let mut ps = PriceService::new(&reference, &fx, acquired.utc().date_naive(), &mut fetcher);
    for located in [false, true] {
        let mut next_uid = rows.len();
        let opened = walk::open_with_held(rows.clone(), &mut ps, located, &mut next_uid, &Default::default()).unwrap();
        assert!(!opened.iter().any(|row| row.opening), "split ordering must not invent an opening balance");
        let mut engine = Engine::new(located);
        engine.calculate(&opened).unwrap();
        assert_eq!(engine.disposals[0].cost_basis,dec("450"));
        assert_eq!(engine.disposals[0].acquired,Some(acquired));
        assert!(!engine.uncovered);
    }
}
fn event_split(id: &str, qty: &str, event: &str) -> Value {
    let mut leg = split(id,qty);
    leg["corporate_action_id"] = json!(event);
    leg
}
#[tokio::test(flavor="current_thread")]
async fn split_grouping_reverse_arrival_preserves_fifo_basis() {
    split_grouping_case(vec![vec![event_split("c","-20","two"),event_split("d","5","two")],
        vec![event_split("a","-10","one"),event_split("b","20","one")]],"5",2).await;
}
#[tokio::test(flavor="current_thread")]
async fn split_grouping_forward_arrival_preserves_fifo_basis() {
    split_grouping_case(vec![vec![event_split("a","-10","one"),event_split("b","20","one")],
        vec![event_split("c","-20","two"),event_split("d","5","two")]],"5",2).await;
}
#[tokio::test(flavor="current_thread")]
async fn split_grouping_same_date_double_split() {
    split_grouping_case(vec![vec![event_split("a","-10","one"),event_split("b","20","one"),
        event_split("c","-20","two"),event_split("d","60","two")]],"60",2).await;
}
#[tokio::test(flavor="current_thread")]
async fn split_grouping_late_third_leg() {
    split_grouping_case(vec![vec![split("a","-10"),split("b","15")],vec![split("c","15")]],"30",1).await;
}
#[tokio::test(flavor="current_thread")]
async fn split_grouping_interleaved_legs() {
    split_grouping_case(vec![vec![split("a","-10"),interest("between","2026-09-15"),split("b","20")]],"20",1).await;
}
#[tokio::test(flavor="current_thread")]
async fn split_grouping_corrected_leg() {
    split_grouping_case(vec![vec![split("a","-10"),split("b","20")],vec![split("b","30")]],"30",1).await;
}

#[tokio::test(flavor="current_thread")]
async fn split_grouping_unidentified_events_keep_net_without_inventing_a_ratio() {
    split_grouping_case(vec![vec![split("a","-10"),split("b","20"),split("c","-20"),split("d","60")]],"60",1).await;
    let (_dir, db, s) = install();
    let (_, v) = venue(json!({ACTIVITIES:[ok(json!([split("a","-10"),split("b","20"),split("c","-20"),split("d","60")]))]}));
    ledger::sync(&db,&v,s.api_key_id,&paper(),&clock()).await.unwrap().unwrap();
    assert_eq!(one::<i64>(&db,"SELECT count(*) FROM account_transactions WHERE json_extract(raw_data,'$.split_ratio') IS NOT NULL").await,0);
}

#[tokio::test(flavor="current_thread")]
async fn split_grouping_group_id_and_interleaved_events_survive_separate_syncs() {
    let leg = |id,qty,event| { let mut v=split(id,qty); v["group_id"]=json!(event); v };
    split_grouping_case(vec![vec![leg("a","-10","one"),leg("c","-20","two"),leg("b","20","one")],
        vec![leg("d","60","two"),leg("b","20","one"),leg("a","-10","one")]],"60",2).await;
}

/// A split row as 2.x stored it: the first leg's raw with the ids it merged, and no legs.
fn legacy_split(mut raw: Value, ids: &[&str], ratio: Option<&str>) -> Value {
    raw["corporate_action"] = json!("split");
    if !ids.is_empty() { raw["merged_activity_ids"] = json!(ids); }
    if let Some(r) = ratio { raw["split_ratio"] = json!(r); }
    raw
}
async fn store_split(db: &Db, s: Ids, tx_id: Option<&'static str>, amount: &'static str, raw: Value) {
    db.run(move |c, _| c.execute("INSERT INTO account_transactions (user_id, api_key_id, exchange_id, entry_type, base_currency, base_amount, tx_id, description, transacted_at, raw_data, created_at, updated_at) \
                                  VALUES (?1, ?2, ?3, 15, 'AAPL', ?4, ?5, 'Split (AAPL)', '2026-09-15 00:00:00', ?6, '2026-09-16 00:00:00', '2026-09-16 00:00:00')",
                                 rusqlite::params![s.user_id, s.api_key_id, s.exchange_id, amount, tx_id, raw.to_string()]).map(|_| ()).map_err(|e| e.to_string())).await.unwrap();
}
const SPLIT_ROWS: &str = "SELECT json_group_array(json_array(id, base_amount, tx_id, description, transacted_at, raw_data, updated_at)) FROM account_transactions WHERE entry_type = 15";
/// id, venue id, amount, ratio, raw id, merged ids, and the ids of the retained legs.
const SPLIT_SHAPE: &str = "SELECT group_concat(id || ' ' || tx_id || ' ' || base_amount || ' ' || json_extract(raw_data, '$.split_ratio') || ' ' || json_extract(raw_data, '$.id') || ' ' || json_extract(raw_data, '$.merged_activity_ids') \
                           || ' ' || (SELECT group_concat(json_extract(value, '$.id')) FROM json_each(raw_data, '$.rust_split_legs')), '|') FROM account_transactions WHERE entry_type = 15";

/// The first sync after a takeover reads the whole history: a split row 2.x stored is rebuilt in place from its legs,
/// whatever order the venue returns them in.
#[tokio::test(flavor="current_thread")]
async fn a_full_read_rebuilds_a_legacy_split_row_in_place() {
    let fee = json!({ "id": "fee", "activity_type": "FEE", "net_amount": "-0.02", "date": "2026-09-15" });
    let (add, remove) = (split("s-add", "21"), split("s-remove", "-7"));
    let orders = [json!([add, fee, remove]), json!([remove, fee, add])];
    for read in &orders {
        let (_dir, db, s) = install();
        store_split(&db, s, Some("s-add"), "14", legacy_split(add.clone(), &["s-add", "s-remove"], Some("3:1"))).await;
        db.run(move |c, _| {
            let bot = bot_that_traded_aapl(c, s);
            c.execute("INSERT INTO bot_activity_logs (bot_id, event, level, details, created_at) VALUES (?1, 'asset_split', 0, '{\"base\":\"AAPL\",\"ratio\":\"3:1\"}', '2026-09-15 00:00:00')", [bot]).unwrap();
            c.execute("DELETE FROM app_configs WHERE key LIKE '%ledger_origin%'", []).map(|_| ()).map_err(|e| e.to_string())
        }).await.unwrap();
        let id = one::<i64>(&db, "SELECT id FROM account_transactions WHERE entry_type = 15").await;
        let (t, v) = venue(json!({ ACTIVITIES: [ok(read.clone())] }));
        let out = ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
        assert!(t.requests()[0].query.iter().all(|(k, _)| *k != "after"), "the whole history is read");
        assert_eq!((out.complete, out.imported, out.splits.len()), (true, 2, 1));
        assert_eq!(one::<String>(&db, SPLIT_SHAPE).await, format!(r#"{id} s-add 14 3:1 s-add ["s-add","s-remove"] s-add,s-remove"#));
        assert_eq!(one::<i64>(&db, "SELECT restatement_generation FROM bots").await, 1);
        assert_eq!(one::<String>(&db, "SELECT group_concat(details, '|') FROM bot_activity_logs WHERE event = 'asset_split'").await, r#"{"base":"AAPL","ratio":"3:1"}"#);
        assert_eq!(one::<String>(&db, "SELECT last_synced_at FROM api_keys").await, "2026-09-15 00:00:00");
        assert_eq!(one::<i64>(&db, "SELECT count(*) FROM app_configs WHERE key LIKE '%ledger_origin%'").await, 1);
        let before = one::<String>(&db, SPLIT_ROWS).await;
        for replay in &orders {
            let (_, v) = venue(json!({ ACTIVITIES: [ok(replay.clone())] }));
            let out = ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
            assert_eq!((out.imported, out.splits.len()), (0, 0));
            assert_eq!(one::<String>(&db, SPLIT_ROWS).await, before);
            assert_eq!(one::<i64>(&db, "SELECT restatement_generation FROM bots").await, 1);
        }
    }
}

#[tokio::test(flavor="current_thread")]
async fn a_legacy_split_row_with_a_wrong_amount_takes_the_venues_net_and_ratio() {
    let (add, remove) = (split("s-add", "21"), split("s-remove", "-7"));
    let pair = || ("14", legacy_split(add.clone(), &["s-add", "s-remove"], Some("3:1")));
    let cases = [
        ("a later third leg", pair(), json!([remove, add, split("s-add-2", "7")]), r#"21 4:1 s-add ["s-add","s-remove","s-add-2"] s-add,s-remove,s-add-2"#),
        ("a corrected leg", pair(), json!([remove, split("s-add", "28")]), r#"21 4:1 s-add ["s-add","s-remove"] s-add,s-remove"#),
        ("a lone leg", ("21", legacy_split(add.clone(), &[], None)), json!([remove, add]), r#"14 3:1 s-add ["s-add","s-remove"] s-add,s-remove"#),
    ];
    for (name, (amount, raw), read, expected) in cases {
        let (_dir, db, s) = install();
        store_split(&db, s, Some("s-add"), amount, raw).await;
        let (_, v) = venue(json!({ ACTIVITIES: [ok(read)] }));
        ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
        assert_eq!(one::<String>(&db, SPLIT_SHAPE).await, format!("1 s-add {expected}"), "{name}");
    }
}

/// Anything else about a legacy row is refused, and nothing is written.
#[tokio::test(flavor="current_thread")]
async fn a_legacy_split_row_its_legs_do_not_prove_is_refused_unchanged() {
    const SHAPE: &str = "stored Alpaca split requires historical repair";
    const LEGS: &str = "stored Alpaca split has legs this read did not return together";
    let (add, remove) = (split("s-add", "21"), split("s-remove", "-7"));
    let with = |leg: &Value, key: &str, value: Value| { let mut leg = leg.clone(); leg[key] = value; leg };
    let without = |leg: &Value, key: &str| { let mut leg = leg.clone(); leg.as_object_mut().unwrap().remove(key); leg };
    let undated = |leg: &Value, time: &str| with(&without(leg, "date"), "transaction_time", json!(time));
    let legacy = legacy_split(add.clone(), &["s-add", "s-remove"], Some("3:1"));
    let lone = legacy_split(add.clone(), &[], None);
    let row = |raw: &Value| vec![(Some("s-add"), raw.clone())];
    let ids = |ids: Value| row(&with(&legacy, "merged_activity_ids", ids));
    let both = json!([remove, add]);
    let other = legacy_split(event_split("o-add", "5", "other"), &[], None);
    let rust = with(&other, "rust_split_legs", json!([other.to_string()]));
    let cases = vec![
        ("a leg not returned", row(&legacy), json!([add]), LEGS),
        ("another event of the day", row(&legacy), json!([event_split("o-remove", "-5", "other"), event_split("o-add", "10", "other")]), LEGS),
        ("legs under two event ids", row(&legacy), json!([event_split("s-add", "21", "one"), event_split("s-remove", "-7", "two")]), LEGS),
        ("a leg without a quantity", row(&legacy), json!([without(&remove, "qty"), add]), LEGS),
        ("a leg with a null quantity", row(&legacy), json!([with(&remove, "qty", Value::Null), add]), LEGS),
        ("a leg with a blank quantity", row(&legacy), json!([with(&remove, "qty", json!(" ")), add]), LEGS),
        ("a leg at another instant", row(&legacy), json!([undated(&add, "2026-09-15T00:00:00Z"), undated(&remove, "2026-09-15T00:00:05Z")]), LEGS),
        ("a second legacy row", vec![(Some("s-add"), legacy.clone()), (Some("o-add"), other.clone())], both.clone(), SHAPE),
        ("a row with legs after it", vec![(Some("s-add"), legacy.clone()), (Some("o-add"), rust.clone())], both.clone(), SHAPE),
        ("a row with legs before it", vec![(Some("o-add"), rust), (Some("s-add"), legacy.clone())], both.clone(), SHAPE),
        ("legs that are no array", row(&with(&legacy, "rust_split_legs", json!("s-add"))), both.clone(), SHAPE),
        ("ids that are no array", ids(json!("s-add")), both.clone(), SHAPE),
        ("null ids", ids(Value::Null), both.clone(), SHAPE),
        ("no ids", ids(json!([])), both.clone(), SHAPE),
        ("a null id", ids(json!(["s-add", null])), both.clone(), SHAPE),
        ("a blank id", ids(json!(["s-add", " "])), both.clone(), SHAPE),
        ("a number id", ids(json!(["s-add", 7])), both.clone(), SHAPE),
        ("another id first", ids(json!(["s-remove", "s-add"])), both.clone(), SHAPE),
        ("a venue id that is not the first", vec![(Some("s-remove"), legacy.clone())], both.clone(), SHAPE),
        ("no venue id", vec![(None, legacy.clone())], both.clone(), SHAPE),
        ("a lone leg under another venue id", vec![(Some("s-remove"), lone.clone())], both.clone(), SHAPE),
        ("a lone leg without a venue id", vec![(None, lone.clone())], both.clone(), SHAPE),
        ("a lone leg without an id", row(&without(&lone, "id")), both, SHAPE),
    ];
    for (name, rows, read, why) in cases {
        let (_dir, db, s) = install();
        for (tx_id, raw) in rows { store_split(&db, s, tx_id, "14", raw).await; }
        let before = one::<String>(&db, SPLIT_ROWS).await;
        let (_, v) = venue(json!({ ACTIVITIES: [ok(read)] }));
        assert_eq!(ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap_err().0, why, "{name}");
        assert_eq!(one::<String>(&db, SPLIT_ROWS).await, before, "{name}");
        assert_eq!(one::<Option<String>>(&db, "SELECT last_synced_at FROM api_keys").await, None, "{name}");
    }
}

/// A leg another stored row already counts, at whatever instant, is never counted again by a rebuild.
#[tokio::test(flavor="current_thread")]
async fn a_legacy_split_row_whose_leg_another_row_holds_is_refused_unchanged() {
    let (add, remove) = (split("s-add", "21"), split("s-remove", "-7"));
    for (tx_id, raw) in [("s-remove", legacy_split(remove.clone(), &[], None)), ("o-add", legacy_split(split("o-add", "5"), &["o-add", "s-remove"], None))] {
        let (_dir, db, s) = install();
        store_split(&db, s, Some(tx_id), "-7", raw).await;
        db.run(|c, _| c.execute("UPDATE account_transactions SET transacted_at = '2026-09-15 00:00:05' WHERE entry_type = 15", []).map(|_| ()).map_err(|e| e.to_string())).await.unwrap();
        store_split(&db, s, Some("s-add"), "21", legacy_split(add.clone(), &[], None)).await;
        let before = one::<String>(&db, SPLIT_ROWS).await;
        let (_, v) = venue(json!({ ACTIVITIES: [ok(json!([remove, add]))] }));
        assert_eq!(ledger::sync(&db, &v, s.api_key_id, &paper(), &clock()).await.unwrap_err().0, "stored Alpaca split requires historical repair", "{tx_id}");
        assert_eq!(one::<String>(&db, SPLIT_ROWS).await, before, "{tx_id}");
    }
}

// ---- PLAN-A17 A17-3: the balance sync's market source on CoinGecko, and 2.x's fallback (Rust-only halves; the 2.x
// half is the recorded `cg-*` scenarios in sync_parity.rs) ----

mod coingecko_prices {
    use super::*;
    use deltabadger::jobs::coingecko::{CoinGecko, Throttle};
    use deltabadger::jobs::data_api::{ApiError, Config, DataApi, RateCache};
    use deltabadger::jobs::market::Feed;
    use deltabadger::market_data::{Provider, Settings};

    const CG_PRICES: &str = "GET /api/v3/simple/price";
    const CG_RATES: &str = "GET /api/v3/exchange_rates";
    const HOSTED_PRICES: &str = "GET /api/v1/prices";

    fn settings(provider: Provider, key: Option<&str>) -> Settings { Settings { provider, configured: true, fallback_key: key.map(str::to_string) } }
    fn hosted() -> Provider { Provider::DataApi(Config { url: "http://data-api:3000".into(), token: "t".into() }) }
    /// The source `settings` name over two scripted hosts (CoinGecko's ping answers 401: a demo key).
    fn source(s: &Settings, data: &ScriptedTransport, cg: &ScriptedTransport, rates: Arc<RateCache>) -> balances::MarketPrices<ScriptedTransport> {
        cg.reply("GET /api/v3/ping", 401, json!({}));
        let client = |key: &str| CoinGecko::new(key, cg.clone()).with_throttle(Arc::new(Throttle::new(10_000)));
        let feed = Feed::from_settings(s, |c| DataApi::new(c, data.clone(), data.clone()), client);
        balances::MarketPrices::new(s, feed, client, rates)
    }
    fn asked(t: &ScriptedTransport, path: &str) -> usize { t.requests().iter().filter(|r| format!("{} {}", r.method, r.path) == path).count() }
    fn ids() -> Vec<String> { vec!["bitcoin".into(), "ethereum".into(), "bitcoin".into()] }

    /// The fallback is asked once on a data-api Failure, and only then: not after a transient failure, not after a partial
    /// answer, not without a key; with no provider it is asked directly; the coingecko provider asks one batched request.
    #[tokio::test(flavor = "current_thread")]
    async fn the_fallback_asks_coingecko_only_on_a_failure() {
        let case = |s: Settings, hosted_reply: Option<Value>| async move {
            let data = ScriptedTransport::from_script(&json!({ HOSTED_PRICES: hosted_reply.into_iter().collect::<Vec<_>>() }));
            let cg = ScriptedTransport::default();
            cg.reply(CG_PRICES, 200, json!({ "bitcoin": { "usd": 60000.5 }, "ethereum": { "usd": 2500.25 } }));
            let out = PriceSource::prices(&source(&s, &data, &cg, Arc::default()), &ids(), "usd").await;
            (out, asked(&data, HOSTED_PRICES), asked(&cg, CG_PRICES), cg.requests())
        };
        let failure = json!({ "status": 500, "body": { "error": "boom" } });
        let (out, hosted_n, cg_n, cg_requests) = case(settings(hosted(), Some("CG-k")), Some(failure.clone())).await;
        assert_eq!((out.unwrap().len(), hosted_n, cg_n), (2, 1, 1), "a Failure is asked once of CoinGecko");
        let q = &cg_requests.iter().find(|r| r.path == "/api/v3/simple/price").unwrap().query;
        assert_eq!(q, &vec![("ids", "bitcoin,ethereum".to_string()), ("include_24hr_change", "false".into()), ("include_24hr_vol", "false".into()),
                            ("include_last_updated_at", "false".into()), ("include_market_cap", "false".into()), ("precision", "full".into()), ("vs_currencies", "usd".into())]);
        let (out, _, cg_n, _) = case(settings(hosted(), None), Some(failure)).await;
        assert_eq!((out.unwrap_err().message(), cg_n), ("{\"error\":\"boom\"}".to_string(), 0), "no key: no fallback");
        let (out, _, cg_n, _) = case(settings(hosted(), Some("CG-k")), Some(json!({ "network": "post_send", "message": "timeout" }))).await;
        assert!(matches!(out, Err(ApiError::Transient(_))) && cg_n == 0, "a transient failure is not a Failure: {out:?}");
        let (out, _, cg_n, _) = case(settings(hosted(), Some("CG-k")), Some(json!({ "status": 200, "body": { "data": { "bitcoin": { "usd": 1.5 } } } }))).await;
        assert_eq!((out.unwrap().len(), cg_n), (1, 0), "a partial answer is an answer");
        let (out, _, cg_n, _) = case(settings(Provider::None, Some("CG-k")), None).await;
        assert_eq!((out.unwrap().len(), cg_n), (2, 1), "no provider: CoinGecko directly");
        let (out, _, cg_n, _) = case(settings(Provider::None, None), None).await;
        assert_eq!((out.unwrap_err().message(), cg_n), (balances::NO_PROVIDER.to_string(), 0));
        let (out, _, cg_n, _) = case(settings(Provider::CoinGecko { key: Some("CG-k".into()) }, Some("CG-k")), None).await;
        assert_eq!((out.unwrap().len(), cg_n), (2, 1), "the provider: one batched request");
        let (out, _, _, cg_requests) = case(settings(Provider::CoinGecko { key: None }, None), None).await;
        assert!(out.is_err() && cg_requests.is_empty(), "a blank key asks nothing");
    }

    /// The exchange rates have no fallback; CoinGecko's answer is held 60 s (one answer for every cash currency of every
    /// sync in that minute); a failure is not held.
    #[tokio::test(flavor = "current_thread")]
    async fn coingecko_rates_are_held_a_minute_and_never_fall_back() {
        let t0: chrono::DateTime<chrono::Utc> = NOW.parse().unwrap();
        let rates = json!({ "rates": { "usd": { "value": 60000.5 }, "eur": { "value": 55000.25 } } });
        let (data, cg) = (ScriptedTransport::default(), ScriptedTransport::default());
        data.reply("GET /api/v1/exchange_rates", 500, json!({}));
        let out = source(&settings(hosted(), Some("CG-k")), &data, &cg, Arc::default()).exchange_rates(t0).await;
        assert!(out.is_err() && cg.requests().is_empty(), "no fallback on the exchange rates");

        let cache: Arc<RateCache> = Arc::default();
        let (data, cg) = (ScriptedTransport::default(), ScriptedTransport::default());
        cg.reply(CG_RATES, 500, json!({})).reply(CG_RATES, 200, rates.clone());
        let s = source(&settings(Provider::CoinGecko { key: Some("CG-k".into()) }, Some("CG-k")), &data, &cg, cache.clone());
        assert!(s.exchange_rates(t0).await.is_err());
        assert_eq!(s.exchange_rates(t0).await.unwrap(), rates["rates"], "a failure is not held: asked again");
        let later = |secs| t0 + chrono::TimeDelta::seconds(secs);
        assert_eq!(s.exchange_rates(later(59)).await.unwrap(), rates["rates"]);
        assert_eq!(asked(&cg, CG_RATES), 2, "held for the minute");
        // A later run's source shares the engine's cache.
        let next = source(&settings(Provider::CoinGecko { key: Some("CG-k".into()) }, Some("CG-k")), &data, &cg, cache);
        next.exchange_rates(later(59)).await.unwrap();
        assert_eq!(asked(&cg, CG_RATES), 2);
        next.exchange_rates(later(60)).await.unwrap();
        assert_eq!(asked(&cg, CG_RATES), 3, "asked again once the minute is over");
    }
}

/// A provider (or none) with the venue's own prices behind it (D-VENUE-PRICE-FALLBACK): `wire` answers the venue's
/// market data and records what was asked.
struct WithVenue { inner: Box<dyn PriceSource>, venue: deltabadger::sync::venue_quotes::Quotes<ScriptedTransport> }
impl WithVenue {
    fn new(inner: Box<dyn PriceSource>, wire: &ScriptedTransport) -> Self {
        let wire = wire.clone();
        WithVenue { inner, venue: deltabadger::sync::venue_quotes::Quotes::new(Box::new(move |_, _| wire.clone()), None) }
    }
}
impl PriceSource for WithVenue {
    fn prices<'a>(&'a self, ids: &'a [String], currency: &'a str) -> PriceFuture<'a> { self.inner.prices(ids, currency) }
    fn venue_quotes(&self) -> Option<&dyn deltabadger::sync::venue_quotes::VenueQuotes> { Some(&self.venue) }
}

fn btc_row(c: &Connection) -> (Option<f64>, Option<f64>) {
    c.query_row("SELECT b.usd_price, b.usd_value FROM exchange_account_balances b JOIN assets a ON a.id = b.asset_id WHERE a.symbol = 'BTC'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
}

/// PLAN-venue-prices S2: with no provider, Alpaca's bitcoin is priced from Alpaca's own crypto trades (BTC/USD), its
/// stocks from their snapshots as before; with a provider pricing it, the venue is never asked; a venue that does not
/// answer leaves it unpriced and the sync still succeeds.
#[tokio::test(flavor = "current_thread")]
async fn a_holding_the_provider_cannot_price_is_priced_from_the_venue() {
    let trades = "GET /v1beta3/crypto/us/latest/trades";
    let (_dir, db, s) = install();
    let wire = ScriptedTransport::from_script(&json!({ trades: [ok(json!({ "trades": { "BTC/USD": { "p": 64000.0 } } }))] }));
    let (_, v) = venue(balances_script());
    let summary = balances::sync(&db, &v, &WithVenue::new(Box::new(NoPrices), &wire), s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    assert_eq!((summary.synced, summary.priced_fresh, summary.unpriced), (3, 3, 0));
    assert_eq!(db.run(|c, _| Ok(btc_row(c))).await.unwrap(), (Some(64000.0), Some(32000.0)));
    assert_eq!(wire.requests().iter().map(|r| (r.path.clone(), r.query.clone())).collect::<Vec<_>>(), vec![(trades[4..].to_string(), vec![("symbols", "BTC/USD".to_string())])]);

    let (_dir, db, s) = install();
    let unasked = ScriptedTransport::default();
    let provider = ScriptedPrices::from_script(&json!({ "GET /api/v1/prices": [ok(json!({ "data": { "bitcoin": { "usd": 65000.0 } } }))] }));
    let (_, v) = venue(balances_script());
    balances::sync(&db, &v, &WithVenue::new(Box::new(provider), &unasked), s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    assert_eq!(db.run(|c, _| Ok(btc_row(c))).await.unwrap().0, Some(65000.0), "the provider's price");
    assert!(unasked.requests().is_empty(), "the venue is not asked for what the provider priced");

    let (_dir, db, s) = install();
    let down = ScriptedTransport::from_script(&json!({ trades: [{ "status": 503, "body": "down" }] }));
    let (_, v) = venue(balances_script());
    let summary = balances::sync(&db, &v, &WithVenue::new(Box::new(NoPrices), &down), s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    assert_eq!((summary.synced, summary.unpriced), (3, 1));
    assert_eq!(db.run(|c, _| Ok(btc_row(c))).await.unwrap(), (None, None));
}

/// PLAN-venue-prices S2 on a venue quoted in a stablecoin: Binance's whole-market prices, BTC through BTCUSDT and
/// EURUSDT to the euro and the ECB's rate (USDT never taken at par), a token quoted only in bitcoin through BTC, and
/// euro cash at the ECB's rate with no venue read needed for it.
#[tokio::test(flavor = "current_thread")]
async fn a_venue_quoted_in_a_stablecoin_prices_through_a_fiat_pair_and_the_ecb() {
    let (_dir, db, s) = install();
    let (binance, ids) = db.run(|c, _| {
        let t = "2026-01-01";
        c.execute("INSERT INTO exchanges (type, name, maker_fee, taker_fee, created_at, updated_at) VALUES ('Exchanges::Binance', 'Binance', '0.1', '0.1', ?1, ?1)", [t]).unwrap();
        let binance = c.last_insert_rowid();
        let asset = |external: &str, symbol: &str, category: &str| {
            c.execute("INSERT INTO assets (external_id, symbol, name, category, created_at, updated_at) VALUES (?1, ?2, ?2, ?3, ?4, ?4)", rusqlite::params![external, symbol, category, t]).unwrap();
            c.last_insert_rowid()
        };
        let btc: i64 = c.query_row("SELECT id FROM assets WHERE symbol = 'BTC' ORDER BY id LIMIT 1", [], |r| r.get(0)).unwrap();
        let (usdt, eur, tok) = (asset("tether", "USDT", "Cryptocurrency"), asset("eur", "EUR", "Currency"), asset("tok", "TOK", "Cryptocurrency"));
        for (code, base, quote) in [("BTCUSDT", btc, usdt), ("EURUSDT", eur, usdt), ("TOKBTC", tok, btc)] {
            c.execute("INSERT INTO tickers (exchange_id, ticker, base, quote, base_asset_id, quote_asset_id, base_decimals, quote_decimals, price_decimals, minimum_base_size, \
                       minimum_quote_size, trading_enabled, available, created_at, updated_at) VALUES (?1, ?2, '', '', ?3, ?4, 8, 8, 8, '0', '0', 1, 1, ?5, ?5)",
                      rusqlite::params![binance, code, base, quote, t]).unwrap();
        }
        c.execute("INSERT INTO fx_rates (currency, date, rate) VALUES ('USD', ?1, 1.1)", [clock().now().date_naive().to_string()]).unwrap();
        Ok((binance, (btc, eur, tok)))
    }).await.unwrap();
    let wire = ScriptedTransport::from_script(&json!({ "GET /api/v3/ticker/price": [ok(json!([
        { "symbol": "BTCUSDT", "price": "55000" }, { "symbol": "EURUSDT", "price": "1.1" }, { "symbol": "TOKBTC", "price": "0.0001" }]))] }));
    let quotes = deltabadger::sync::venue_quotes::Quotes::new(Box::new({ let wire = wire.clone(); move |_, _| wire.clone() }), None);
    let wanted = |external: &str, asset: i64, cash: bool| deltabadger::sync::venue_quotes::Wanted { external_id: external.into(), asset, cash, total: deltabadger::v2::BigDec::one() };
    let found = deltabadger::sync::venue_quotes::VenueQuotes::prices(&quotes, &db, s.api_key_id, binance,
        vec![wanted("bitcoin", ids.0, false), wanted("eur", ids.1, true), wanted("tok", ids.2, false)], clock().now()).await;
    let mut found: Vec<(String, String)> = found.into_iter().map(|(k, v)| (k, v.round(8).to_s_f())).collect();
    found.sort();
    assert_eq!(found, [("bitcoin".to_string(), "55000.0".to_string()), ("eur".to_string(), "1.1".to_string()), ("tok".to_string(), "5.5".to_string())]);
    assert_eq!(wire.requests().len(), 1, "one whole-market read");
}

/// Kraken's bulk Ticker prices bitcoin but lacks forty other held pairs, whose one-pair reads all fail: bitcoin is
/// priced all the same, and no pass sends more than its share of one-pair reads.
#[tokio::test(flavor = "current_thread")]
async fn kraken_pairs_missing_from_its_bulk_ticker_never_cost_the_ones_it_priced() {
    let (_dir, db, s) = install();
    let (kraken, btc, others) = db.run(|c, _| {
        let t = "2026-01-01";
        c.execute("INSERT INTO exchanges (type, name, maker_fee, taker_fee, created_at, updated_at) VALUES ('Exchanges::Kraken', 'Kraken', '0.25', '0.4', ?1, ?1)", [t]).unwrap();
        let kraken = c.last_insert_rowid();
        let usd: i64 = c.query_row("SELECT id FROM assets WHERE symbol = 'USD' ORDER BY id LIMIT 1", [], |r| r.get(0)).unwrap();
        let btc: i64 = c.query_row("SELECT id FROM assets WHERE symbol = 'BTC' ORDER BY id LIMIT 1", [], |r| r.get(0)).unwrap();
        let pair = |code: &str, base: i64| c.execute("INSERT INTO tickers (exchange_id, ticker, base, quote, base_asset_id, quote_asset_id, base_decimals, quote_decimals, price_decimals, \
            minimum_base_size, minimum_quote_size, trading_enabled, available, created_at, updated_at) VALUES (?1, ?2, '', '', ?3, ?4, 8, 8, 8, '0', '0', 1, 1, ?5, ?5)",
            rusqlite::params![kraken, code, base, usd, t]).unwrap();
        pair("XBTUSD", btc);
        let mut others = vec![];
        for i in 0..40 {
            c.execute("INSERT INTO assets (external_id, symbol, name, category, created_at, updated_at) VALUES (?1, ?1, ?1, 'Cryptocurrency', ?2, ?2)", rusqlite::params![format!("s{i}"), t]).unwrap();
            let id = c.last_insert_rowid();
            pair(&format!("A{i:02}USD"), id);
            others.push(id);
        }
        Ok((kraken, btc, others))
    }).await.unwrap();
    let wire = ScriptedTransport::from_script(&json!({ "GET /0/public/Ticker": [ok(json!({ "error": [], "result": { "XBTUSD": { "c": ["64000", "1"] } } })), { "status": 500, "body": "down" }] }));
    let quotes = deltabadger::sync::venue_quotes::Quotes::new(Box::new({ let wire = wire.clone(); move |_, _| wire.clone() }), None);
    let wanted = |external: String, asset: i64| deltabadger::sync::venue_quotes::Wanted { external_id: external, asset, cash: false, total: deltabadger::v2::BigDec::one() };
    let mut asked = vec![wanted("bitcoin".into(), btc)];
    asked.extend(others.iter().enumerate().map(|(i, id)| wanted(format!("s{i}"), *id)));
    let found = deltabadger::sync::venue_quotes::VenueQuotes::prices(&quotes, &db, s.api_key_id, kraken, asked, clock().now()).await;
    assert_eq!(found.get("bitcoin").map(|p| p.to_s_f()), Some("64000.0".to_string()));
    assert_eq!(found.len(), 1, "the forty never priced");
    assert!(wire.requests().len() <= 1 + 3 * 32, "{} requests", wire.requests().len());
}

/// PLAN-venue-prices S3: a coin's days from the venue's daily candles: Alpaca's BTC/USD bars, each day's price the open of
/// the bar opening at that day's midnight UTC; a bar opening at another hour is no day's price; days already stored are
/// not asked for; a throttled venue says to ask again.
#[tokio::test(flavor = "current_thread")]
async fn a_coins_days_come_from_the_venues_daily_candles() {
    use deltabadger::sync::venue_history::Segment;
    let (_dir, db, s) = install();
    let btc: i64 = db.run(|c, _| Ok(c.query_row("SELECT id FROM assets WHERE symbol = 'BTC' ORDER BY id LIMIT 1", [], |r| r.get(0)).unwrap())).await.unwrap();
    let day = |d: &str| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").unwrap();
    let bars = json!({ "bars": { "BTC/USD": [
        { "t": "2026-11-10T00:00:00Z", "o": 75260.83, "c": 73698.0 }, { "t": "2026-11-11T05:00:00Z", "o": 1.0, "c": 1.0 },
        { "t": "2026-11-12T00:00:00Z", "o": 73921.239, "c": 71372.674 }] }, "next_page_token": null });
    let wire = ScriptedTransport::from_script(&json!({ "GET /v1beta3/crypto/us/bars": [ok(bars)] }));
    let quotes = deltabadger::sync::venue_quotes::Quotes::new(Box::new({ let wire = wire.clone(); move |_, _| wire.clone() }), None);
    let segments = vec![Segment { from: day("2026-11-10"), to: day("2026-11-12"), asset: btc }];
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let q: &dyn deltabadger::sync::venue_quotes::VenueQuotes = &quotes;
    let days = q.history(&db, s.exchange_id, Some(s.api_key_id), segments.clone(), Default::default(), deadline).await;
    assert_eq!(days.prices.iter().map(|(d, p)| (d.to_string(), p.to_s_f())).collect::<Vec<_>>(),
               [("2026-11-10".to_string(), "75260.83".to_string()), ("2026-11-12".to_string(), "73921.239".to_string())]);
    assert!(!days.retry);
    assert!(days.version.is_some(), "read with the account's key: stored fenced on it");
    // A throttled venue: no days, and the sweep is to ask again.
    let throttled = ScriptedTransport::from_script(&json!({ "GET /v1beta3/crypto/us/bars": [{ "status": 429, "body": "slow down" }] }));
    let quotes = deltabadger::sync::venue_quotes::Quotes::new(Box::new({ let wire = throttled.clone(); move |_, _| wire.clone() }), None);
    let q: &dyn deltabadger::sync::venue_quotes::VenueQuotes = &quotes;
    let days = q.history(&db, s.exchange_id, Some(s.api_key_id), segments, Default::default(), deadline).await;
    assert!(days.prices.is_empty() && days.retry);
}

/// Delisted coins (Codex r1, plan r10 step 4): a pair code the venue rebound to another listing (a tombstone carries it)
/// may hold the old coin's candles: no route takes it, so nothing is asked and no day is stored under the coin.
#[tokio::test(flavor = "current_thread")]
async fn a_rebound_pair_code_is_no_venue_history_route() {
    use deltabadger::sync::venue_history::Segment;
    let (_dir, db, s) = install();
    let exchange = s.exchange_id;
    let btc: i64 = db.run(move |c, _| {
        // The coin the code named before: a copy of BTC's asset under another id, as the replaced listing's.
        c.execute_batch(&format!("CREATE TEMP TABLE was AS SELECT * FROM assets WHERE symbol = 'BTC' ORDER BY id LIMIT 1;
                                  UPDATE was SET id = (SELECT max(id) + 1 FROM assets), external_id = 'the-old-btc';
                                  INSERT INTO assets SELECT * FROM was;
                                  CREATE TEMP TABLE old AS SELECT * FROM tickers WHERE exchange_id = {exchange} AND ticker = 'BTC/USD';
                                  UPDATE old SET id = (SELECT max(id) + 1 FROM tickers), ticker = '__stale_9_BTC/USD', base = '__stale_9_BTC', base_asset_id = (SELECT id FROM was);
                                  INSERT INTO tickers SELECT * FROM old;")).unwrap();
        Ok(c.query_row("SELECT id FROM assets WHERE symbol = 'BTC' ORDER BY id LIMIT 1", [], |r| r.get(0)).unwrap())
    }).await.unwrap();
    let day = |d: &str| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").unwrap();
    let wire = ScriptedTransport::from_script(&json!({ "GET /v1beta3/crypto/us/bars": [ok(json!({ "bars": { "BTC/USD": [{ "t": "2026-11-12T00:00:00Z", "o": 70000.0 }] }, "next_page_token": null }))] }));
    let quotes = deltabadger::sync::venue_quotes::Quotes::new(Box::new({ let wire = wire.clone(); move |_, _| wire.clone() }), None);
    let q: &dyn deltabadger::sync::venue_quotes::VenueQuotes = &quotes;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let segments = vec![Segment { from: day("2026-11-10"), to: day("2026-11-12"), asset: btc }];
    let days = q.history(&db, s.exchange_id, Some(s.api_key_id), segments, Default::default(), deadline).await;
    assert!(days.prices.is_empty(), "{:?}", days.prices);
    assert!(wire.requests().is_empty(), "no candles asked of a rebound code");
}

/// A coin's days already stored are not asked for again: the candles start at the first day missing, and a span stored
/// whole asks nothing.
#[tokio::test(flavor = "current_thread")]
async fn a_venue_history_read_starts_at_the_first_missing_day() {
    use deltabadger::sync::venue_history::Segment;
    let (_dir, db, s) = install();
    let btc: i64 = db.run(|c, _| Ok(c.query_row("SELECT id FROM assets WHERE symbol = 'BTC' ORDER BY id LIMIT 1", [], |r| r.get(0)).unwrap())).await.unwrap();
    let day = |d: &str| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").unwrap();
    let wire = ScriptedTransport::from_script(&json!({ "GET /v1beta3/crypto/us/bars": [ok(json!({ "bars": { "BTC/USD": [{ "t": "2026-11-12T00:00:00Z", "o": 70000.0 }] }, "next_page_token": null }))] }));
    let quotes = deltabadger::sync::venue_quotes::Quotes::new(Box::new({ let wire = wire.clone(); move |_, _| wire.clone() }), None);
    let q: &dyn deltabadger::sync::venue_quotes::VenueQuotes = &quotes;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let segments = vec![Segment { from: day("2026-11-01"), to: day("2026-11-12"), asset: btc }];
    let stored: std::collections::HashSet<_> = (1..=11).map(|d| day(&format!("2026-11-{d:02}"))).collect();
    let days = q.history(&db, s.exchange_id, Some(s.api_key_id), segments.clone(), stored, deadline).await;
    assert_eq!(days.prices.keys().map(|d| d.to_string()).collect::<Vec<_>>(), ["2026-11-12"]);
    assert!(wire.requests()[0].query.iter().any(|(k, v)| *k == "start" && v.starts_with("2026-11-12")), "{:?}", wire.requests()[0].query);
    let all: std::collections::HashSet<_> = (1..=12).map(|d| day(&format!("2026-11-{d:02}"))).collect();
    let before = wire.requests().len();
    assert!(q.history(&db, s.exchange_id, Some(s.api_key_id), segments, all, deadline).await.prices.is_empty());
    assert_eq!(wire.requests().len(), before, "a span stored whole asks nothing");
}

/// #710 R8: a balance read that skipped a position it cannot name (unmapped or ambiguous) records the symbols with the
/// read (`rust_sync.skipped:<key>`), so the identity and Merge's live checks do not take it as complete; a read
/// that skipped none clears them.
#[tokio::test(flavor = "current_thread")]
async fn an_alpaca_read_that_skips_a_position_records_it() {
    let (dir, db, s) = install();
    let prices = || ScriptedPrices::from_script(&json!({ "GET /api/v1/prices": [ok(json!({ "data": { "bitcoin": { "usd": 64000.5 } } }))] }));
    let mut script = balances_script();
    script["GET /v2/positions"] = json!([ok(json!([{ "symbol": "AAPL", "asset_class": "us_equity", "qty": "2", "qty_available": "2" },
                                                   { "symbol": "ZZZZ", "asset_class": "us_equity", "qty": "1", "qty_available": "1" }]))]);
    let (_, v) = venue(script);
    balances::sync(&db, &v, &prices(), s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    let c = Connection::open(dir.path().join("production.sqlite3")).unwrap();
    let key = format!("rust_sync.skipped:{}", s.api_key_id);
    let recorded: Value = serde_json::from_str(&deltabadger::app_config::get_plain(&c, &key).unwrap().expect("recorded")).unwrap();
    assert_eq!(recorded["codes"], json!(["ZZZZ"]));
    let (_, v) = venue(balances_script());
    balances::sync(&db, &v, &prices(), s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    assert!(deltabadger::app_config::get_plain(&c, &key).unwrap().is_none());
}

/// #710 R10 #4: a balance read by a key that is no longer its account's reading key (another key of the account reads)
/// commits nothing.
#[tokio::test(flavor = "current_thread")]
async fn a_superseded_reader_commits_nothing() {
    let (dir, db, s) = install();
    let c = Connection::open(dir.path().join("production.sqlite3")).unwrap();
    c.execute("INSERT INTO api_keys (user_id, exchange_id, key, secret, passphrase, status, key_type, created_at, updated_at) SELECT user_id, exchange_id, key, secret, passphrase, 1, 2, created_at, updated_at FROM api_keys WHERE id = ?1",
              [s.api_key_id]).unwrap();
    let reader = c.last_insert_rowid();
    let before: i64 = c.query_row("SELECT count(*) FROM exchange_account_balances", [], |r| r.get(0)).unwrap();
    let prices = ScriptedPrices::from_script(&json!({ "GET /api/v1/prices": [ok(json!({ "data": { "bitcoin": { "usd": 64000.5 } } }))] }));
    let (_, v) = venue(balances_script());
    let out = balances::sync(&db, &v, &prices, reader, &paper(), &clock()).await;
    assert!(matches!(&out, Err(SyncError(e)) if e == deltabadger::sync::jobs::SUPERSEDED), "{out:?}");
    let after: i64 = c.query_row("SELECT count(*) FROM exchange_account_balances", [], |r| r.get(0)).unwrap();
    assert_eq!(after, before, "nothing committed");
}

/// #710 R10 #7: an unsupported Alpaca position (a short option) is the balance read's skipped holding only: the trading
/// readers' positions are the supported ones, as before, so a stock trade's reconciliation reads them unchanged.
#[tokio::test(flavor = "current_thread")]
async fn an_unsupported_alpaca_position_stays_out_of_the_trading_positions() {
    let script = json!({ "GET /v2/positions": [ok(json!([{ "symbol": "AAPL", "asset_class": "us_equity", "qty": "2", "qty_available": "2" },
                                                          { "symbol": "AAPL250117C00150000", "asset_class": "us_option", "qty": "-1", "qty_available": "-1" }]))] });
    let (_, v) = venue(script);
    let held = deltabadger::venue::Venue::positions(&v).await.unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held.get("AAPL").map(|q| q.to_s_f()), Some("2.0".to_string()));
}

/// #710 R11 #2: an Alpaca short (a mapped position below zero) is recorded as skipped with the read.
#[tokio::test(flavor = "current_thread")]
async fn an_alpaca_short_is_recorded_as_skipped() {
    let (dir, db, s) = install();
    let prices = ScriptedPrices::from_script(&json!({ "GET /api/v1/prices": [ok(json!({ "data": { "bitcoin": { "usd": 64000.5 } } }))] }));
    let mut script = balances_script();
    script["GET /v2/positions"] = json!([ok(json!([{ "symbol": "AAPL", "asset_class": "us_equity", "qty": "-5", "qty_available": "-5" }]))]);
    script.as_object_mut().unwrap().remove("GET /v2/stocks/snapshots");
    let (_, v) = venue(script);
    balances::sync(&db, &v, &prices, s.api_key_id, &paper(), &clock()).await.unwrap().unwrap();
    let c = Connection::open(dir.path().join("production.sqlite3")).unwrap();
    let recorded = deltabadger::app_config::get_plain(&c, &format!("rust_sync.skipped:{}", s.api_key_id)).unwrap().expect("recorded");
    assert!(recorded.contains("asset "), "{recorded}");
}

/// #710 R11 #5: a superseded reader's failure writes nothing either (no sync error, no key marked incorrect).
#[tokio::test(flavor = "current_thread")]
async fn a_superseded_readers_failure_writes_nothing() {
    let (dir, db, s) = install();
    let c = Connection::open(dir.path().join("production.sqlite3")).unwrap();
    c.execute("INSERT INTO api_keys (user_id, exchange_id, key, secret, passphrase, status, key_type, created_at, updated_at) SELECT user_id, exchange_id, key, secret, passphrase, 1, 2, created_at, updated_at FROM api_keys WHERE id = ?1",
              [s.api_key_id]).unwrap();
    let reader = c.last_insert_rowid();
    let script = json!({ "GET /v2/account": [{ "status": 401, "body": { "message": "unauthorized." } }] });
    let (_, v) = venue(script);
    let out = balances::sync(&db, &v, &NoPrices, reader, &paper(), &clock()).await;
    assert!(matches!(&out, Err(SyncError(e)) if e == deltabadger::sync::jobs::SUPERSEDED), "{out:?}");
    let (status, error): (i64, Option<String>) = c.query_row("SELECT status, last_sync_error FROM api_keys WHERE id = ?1", [reader], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!((status, error), (1, None));
}

/// A clock a test moves by hand.
struct HandClock(Rc<Cell<chrono::DateTime<chrono::Utc>>>);
impl Clock for HandClock { fn now(&self) -> chrono::DateTime<chrono::Utc> { self.0.get() } }
/// Prices that take twenty minutes to answer (a desktop asleep between the balances and the commit).
struct SlowPrices { inner: ScriptedPrices, clock: Rc<Cell<chrono::DateTime<chrono::Utc>>> }
impl PriceSource for SlowPrices {
    fn prices<'a>(&'a self, ids: &'a [String], currency: &'a str) -> PriceFuture<'a> {
        self.clock.set(self.clock.get() + chrono::Duration::minutes(20));
        self.inner.prices(ids, currency)
    }
}

/// #710 R17 #3: a balance read's time is when the venue's answer arrived, before its prices: an answer that came twenty
/// minutes before its commit counts as twenty minutes old.
#[tokio::test(flavor = "current_thread")]
async fn a_balance_reads_time_is_when_its_answer_arrived() {
    let (dir, db, s) = install();
    let start: chrono::DateTime<chrono::Utc> = "2026-09-20T02:00:00Z".parse().unwrap();
    let time = Rc::new(Cell::new(start));
    let prices = SlowPrices { inner: ScriptedPrices::from_script(&json!({ "GET /api/v1/prices": [ok(json!({ "data": { "bitcoin": { "usd": 64000.5 } } }))] })), clock: time.clone() };
    let (_, v) = venue(balances_script());
    balances::sync(&db, &v, &prices, s.api_key_id, &paper(), &HandClock(time.clone())).await.unwrap().unwrap();
    assert!(time.get() > start, "the prices took their time");
    let c = Connection::open(dir.path().join("production.sqlite3")).unwrap();
    // R19: the portfolio watermark is main's (the commit's time); the identity read time is kept apart.
    let at: String = c.query_row("SELECT balances_synced_at FROM api_keys WHERE id = ?1", [s.api_key_id], |r| r.get(0)).unwrap();
    assert_eq!(at, "2026-09-20 02:20:00", "the portfolio watermark, as on main");
    assert_eq!(deltabadger::app_config::get_plain(&c, &format!("rust_sync.read_at:{}", s.api_key_id)).unwrap().as_deref(), Some("2026-09-20 02:00:00"));
}

/// A transport whose answers after the first take five minutes each (the clock moves before each later reply).
#[derive(Clone)]
struct Slow { inner: ScriptedTransport, clock: Rc<Cell<chrono::DateTime<chrono::Utc>>>, sent: Rc<Cell<usize>> }
impl Transport for Slow {
    async fn send(&self, r: &HttpRequest) -> Result<HttpResponse, TransportError> {
        if self.sent.get() > 0 { self.clock.set(self.clock.get() + chrono::Duration::minutes(5)); }
        self.sent.set(self.sent.get() + 1);
        self.inner.send(r).await
    }
}

/// #710 R18 #5: a read of several requests is as old as its first answer (Alpaca's cash), not its last.
#[tokio::test(flavor = "current_thread")]
async fn a_multi_request_reads_time_is_its_first_answer() {
    let (dir, db, s) = install();
    let start: chrono::DateTime<chrono::Utc> = "2026-09-20T02:00:00Z".parse().unwrap();
    let time = Rc::new(Cell::new(start));
    let slow = Slow { inner: ScriptedTransport::from_script(&balances_script()), clock: time.clone(), sent: Rc::new(Cell::new(0)) };
    let prices = ScriptedPrices::from_script(&json!({ "GET /api/v1/prices": [ok(json!({ "data": { "bitcoin": { "usd": 64000.5 } } }))] }));
    balances::sync(&db, &AlpacaVenue::new(slow, Urls::for_passphrase(None)), &prices, s.api_key_id, &paper(), &HandClock(time.clone())).await.unwrap().unwrap();
    let c = Connection::open(dir.path().join("production.sqlite3")).unwrap();
    // R19: the portfolio watermark is main's (the commit's time, after the cash, positions and snapshot answers: a fill
    // between the cash and the positions replies is in the positions and not pending again); the identity read time is
    // the first answer's, kept apart.
    let at: String = c.query_row("SELECT balances_synced_at FROM api_keys WHERE id = ?1", [s.api_key_id], |r| r.get(0)).unwrap();
    assert_eq!(at, "2026-09-20 02:10:00", "the portfolio watermark, as on main");
    assert_eq!(deltabadger::app_config::get_plain(&c, &format!("rust_sync.read_at:{}", s.api_key_id)).unwrap().as_deref(), Some("2026-09-20 02:00:00"));
}

/// #710 R19 #1: an Alpaca buy filled between the cash and the positions replies is in the positions read; brought
/// forward from the ledger too, it would count twice. Main's watermark (the commit's time) counts it once.
#[tokio::test(flavor = "current_thread")]
async fn a_buy_between_the_cash_and_positions_replies_counts_once() {
    let (dir, db, s) = install();
    let start: chrono::DateTime<chrono::Utc> = "2026-09-20T02:00:00Z".parse().unwrap();
    let time = Rc::new(Cell::new(start));
    let slow = Slow { inner: ScriptedTransport::from_script(&balances_script()), clock: time.clone(), sent: Rc::new(Cell::new(0)) };
    let prices = ScriptedPrices::from_script(&json!({ "GET /api/v1/prices": [ok(json!({ "data": { "bitcoin": { "usd": 64000.5 } } }))] }));
    balances::sync(&db, &AlpacaVenue::new(slow, Urls::for_passphrase(None)), &prices, s.api_key_id, &paper(), &HandClock(time.clone())).await.unwrap().unwrap();
    let c = Connection::open(dir.path().join("production.sqlite3")).unwrap();
    // The buy filled at 02:03: after the cash answer (02:00), before the positions answer (02:05) that holds it.
    c.execute("INSERT INTO account_transactions (user_id, api_key_id, exchange_id, entry_type, base_currency, base_amount, quote_currency, quote_amount, tx_id, \
               transacted_at, raw_data, manual_values, transfer_link_rejected, created_at, updated_at) \
               VALUES (?1, ?2, ?3, 0, 'AAPL', '1', 'USD', '227', 'fill-1', '2026-09-20 02:03:00', '{}', '{}', 0, '2026-09-20', '2026-09-20')",
              [s.user_id, s.api_key_id, s.exchange_id]).unwrap();
    let moved = deltabadger::tracker::figures::pending(&c, s.user_id, &deltabadger::tracker::Scope::All, &Default::default()).unwrap();
    assert!(moved.iter().all(|(symbol, _)| symbol != "AAPL" && symbol != "USD"), "{moved:?}");
}

// ---- #710 7a rules M4/N7: a reader handoff, end to end ----------------------------------------------------------------

/// The account's ledger freshness as the tracker reads it.
async fn ledger_current(db: &Db, user: i64) -> bool {
    db.run(move |c, _| sync::cache::capture_read(c, user, &deltabadger::tracker::Scope::All).map_err(|e| format!("{e:?}"))?.ledger_is_current(c).map_err(|e| format!("{e:?}"))).await.unwrap()
}

/// Rules M4 and N7's scenario, through the jobs' own entry and the scheduler. One Alpaca account, a trading key T and a read-only key
/// R. R read the ledger once (T was off), one page, and left a continuation; T came back and walked the whole history.
/// Then a deposit arrives at the venue, and T is found to open another account (its copy fenced, as a key save's read
/// records it): R takes over. The handoff drops R's continuation and stamps, so the tracker is not current; an order
/// wakes T's job, which syncs nothing and wakes R's; R walks from the start (no page token: the handoff time is covered),
/// the deposit reaches the ledger without a restart, and the tracker is current again.
async fn handoff() -> Handoff {
    let (dir, db, s) = install();
    let cipher = seed::cipher();
    let (t, user, exchange) = (s.api_key_id, s.user_id, s.exchange_id);
    let r = db.run(move |c, cipher| {
        c.execute("INSERT INTO api_keys (user_id, exchange_id, key_type, key, secret, passphrase, status, created_at, updated_at) VALUES (?1, ?2, 2, ?3, ?4, ?5, 1, '2026-01-01', '2026-01-01')",
                  rusqlite::params![user, exchange, cipher.encrypt("PKREAD"), cipher.encrypt("read-secret"), cipher.encrypt("paper")]).map_err(|e| e.to_string())?;
        let r = c.last_insert_rowid();
        // A key read proved the account's fingerprint.
        let account = deltabadger::identity::Account::first(c, user, exchange).map_err(|e| e.to_string())?.ensure(c, clock().now()).map_err(|e| e.to_string())?.id.unwrap();
        deltabadger::identity::key(c, cipher, clock().now())?;
        c.execute("UPDATE exchange_accounts SET fingerprint = 'fa', account_id_enc = x'01' WHERE id = ?1", [account]).map_err(|e| e.to_string())?;
        c.execute("INSERT INTO account_fingerprint_proofs (account_id, created_at) VALUES (?1, 'now')", [account]).map_err(|e| e.to_string())?;
        // T is off for a while: R is the reader.
        deltabadger::identity::write_status(c, t, 0, "2026-09-01 00:00:00", false, false).map_err(|e| e.to_string())?;
        Ok(r)
    }).await.unwrap();
    let continuation = format!("rust_sync.ledger:{r}");
    let has = |db: &Db, key: String| { let db = db.clone(); async move { db.run(move |c, _| deltabadger::app_config::exists(c, &key)).await.unwrap() } };
    let history = long_history();
    let first = Paged::new(history.clone());
    let one_page = LedgerSync::new(PagedVenues(first.clone()), r).within(ledger::Limits { pages: 1, runs: 100 });
    assert_eq!(one_page.run(cx(&db, &clock()), vec![Wake::Manual(None)]).await, Outcome::NothingNew, "R: one page, more to read");
    assert!(has(&db, continuation.clone()).await, "R left a continuation");
    // T is back: it reads the whole history.
    db.run(move |c, _| deltabadger::identity::write_status(c, t, 1, "2026-09-02 00:00:00", false, false).map(|_| ()).map_err(|e| e.to_string())).await.unwrap();
    assert_eq!(LedgerSync::new(PagedVenues(first.clone()), t).run(cx(&db, &clock()), vec![Wake::Manual(None)]).await, Outcome::Done);
    assert_eq!(one::<i64>(&db, "SELECT count(*) FROM account_transactions").await, 1_050);
    assert!(has(&db, continuation.clone()).await, "R's continuation waits while T reads");

    // The deposit, after T's walk; then T is found to open another account.
    let mut later = history;
    later.push(json!({ "id": "dep-1", "activity_type": "CSD", "net_amount": "500", "date": "2026-09-19" }));
    let second = Paged::new(later);
    db.run(move |c, cipher| {
        let material = sync::validation_material(c, cipher, t).map_err(|e| e.0)?.0;
        deltabadger::identity::fence_copies(c, cipher, user, exchange, sync::ALPACA, &material, &deltabadger::identity::AccountId::parse("999").unwrap(), None, clock().now())
    }).await.unwrap();
    let (dropped, current_at_handoff) = (!has(&db, continuation.clone()).await, ledger_current(&db, user).await);

    // An order wakes T's ledger job: it syncs nothing and wakes R's, which the scheduler spawns and runs.
    let order = EngineEvent::OrderRecorded { bot_id: 1, transaction_id: 1 };
    let jobs: Vec<Box<dyn Job>> = vec![Box::new(LedgerSync::new(PagedVenues(second.clone()), t))];
    let clock = tokio_clock("2026-09-20T12:00:00Z");
    let mut engine = deltabadger::engine::events::EngineEvents::default();
    let rx = engine.subscribe();
    let api: Rc<Option<deltabadger::jobs::data_api::DataApi<ScriptedTransport>>> = Rc::new(None);
    let resolver = deltabadger::jobs::resolve::all(PagedVenues(second.clone()), api, deltabadger::tracker::jobs::system_wall());
    let scheduler = deltabadger::jobs::Scheduler::new(Connection::open(dir.path().join("production.sqlite3")).unwrap(), cipher.clone(), jobs, Some(rx)).with_resolver(resolver);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let (ended, ()) = tokio::join!(scheduler.run(stopped, &clock), async {
        tokio::time::sleep(MINUTE).await;
        engine.send(order);
        tokio::time::sleep(10 * MINUTE).await;
        stop.send(true).unwrap();
    });
    ended.unwrap();
    let deposit = one::<i64>(&db, "SELECT count(*) FROM account_transactions WHERE tx_id = 'dep-1' OR raw_data LIKE '%dep-1%'").await;
    Handoff { asked: second.asked(), dropped, current_at_handoff, deposit, current_after: ledger_current(&db, user).await, _dir: dir }
}
/// What `handoff` saw: R's requests to the venue after the handoff, whether its continuation was gone and the tracker
/// current right after the handoff, the deposit's rows, and the tracker after the scheduler ran.
struct Handoff { asked: Vec<(Option<String>, Option<String>)>, dropped: bool, current_at_handoff: bool, deposit: i64, current_after: bool, _dir: tempfile::TempDir }

/// Rule M4: a deposit made between the old reader's walk and the handoff reaches the tracker without a restart, and the
/// tracker is not current between the handoff and the new reader's finished job.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn m4_a_deposit_made_before_a_handoff_reaches_the_tracker_through_the_new_reader() {
    let h = handoff().await;
    assert!(!h.current_at_handoff, "not current until R's own job has run");
    assert_eq!(h.deposit, 1, "the deposit reached the ledger, no restart");
    assert!(h.current_after, "R's finished walk is the watermark");
}

/// Rule N7: the handoff dropped the continuation the new reader would have resumed, so its walk starts from the
/// beginning and covers the handoff time.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn n7_the_new_readers_walk_covers_the_handoff_time() {
    let h = handoff().await;
    assert!(h.dropped, "the continuation R would have resumed was dropped");
    // T's job ran at the start (its import marked incomplete) and at the order: each run woke R, which walked whole.
    assert!(!h.asked.is_empty() && h.asked.len() % 11 == 0, "whole walks of R's, nothing through T: {:?}", h.asked);
    assert_eq!(h.asked[0], (None, None), "R walked from the start, not from its dropped page token");
}

/// A ledger slot that only hears: each run's wakes, kept. It ends failed, which the runner records without a credential.
struct Heard { key: i64, wakes: Arc<std::sync::Mutex<Vec<Vec<Wake>>>> }
impl Job for Heard {
    fn spec(&self) -> deltabadger::jobs::Spec {
        deltabadger::jobs::Spec { name: jobs::LEDGER_SYNC, scope: Some(self.key.to_string()), schedule: None, jitter: Jitter::NONE, retry: Retry::None, deadline: DEADLINE }
    }
    fn wants(&self, event: &EngineEvent) -> bool { matches!(event, EngineEvent::OrderRecorded { .. }) }
    fn run<'a>(&'a self, _cx: Cx<'a>, wakes: Vec<Wake>) -> deltabadger::jobs::JobFuture<'a> {
        Box::pin(async move { self.wakes.lock().unwrap().push(wakes); Outcome::Failed("heard".into()) })
    }
}

/// Item 3 (Codex r1 #2): a key whose account another key reads forwards an order's wake to that reader as the order, never
/// as a manual wake: with both slots registered (the reader hears the order itself too), the reader runs on orders alone,
/// so an order-woken Binance reader still reads only the traded pairs.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_key_that_is_not_the_reader_forwards_an_order_as_the_order() {
    let (dir, db, s) = install();
    let (t, user, exchange) = (s.api_key_id, s.user_id, s.exchange_id);
    let r = db.run(move |c, cipher| {
        c.execute("INSERT INTO api_keys (user_id, exchange_id, key_type, key, secret, passphrase, status, created_at, updated_at) VALUES (?1, ?2, 2, ?3, ?4, ?5, 1, '2026-01-01', '2026-01-01')",
                  rusqlite::params![user, exchange, cipher.encrypt("PKREAD"), cipher.encrypt("read-secret"), cipher.encrypt("paper")]).map_err(|e| e.to_string())?;
        let r = c.last_insert_rowid();
        let account = deltabadger::identity::Account::first(c, user, exchange).map_err(|e| e.to_string())?.ensure(c, clock().now()).map_err(|e| e.to_string())?.id.unwrap();
        deltabadger::identity::key(c, cipher, clock().now())?;
        c.execute("UPDATE exchange_accounts SET fingerprint = 'fa', account_id_enc = x'01' WHERE id = ?1", [account]).map_err(|e| e.to_string())?;
        c.execute("INSERT INTO account_fingerprint_proofs (account_id, created_at) VALUES (?1, 'now')", [account]).map_err(|e| e.to_string())?;
        // T is off: R reads the account.
        deltabadger::identity::write_status(c, t, 0, "2026-09-01 00:00:00", false, false).map_err(|e| e.to_string())?;
        Ok(r)
    }).await.unwrap();
    let heard = Arc::new(std::sync::Mutex::new(vec![]));
    let jobs: Vec<Box<dyn Job>> = vec![Box::new(LedgerSync::new(PagedVenues(Paged::new(vec![])), t)), Box::new(Heard { key: r, wakes: heard.clone() })];
    let clock = tokio_clock("2026-09-20T12:00:00Z");
    let mut engine = deltabadger::engine::events::EngineEvents::default();
    let rx = engine.subscribe();
    let scheduler = deltabadger::jobs::Scheduler::new(Connection::open(dir.path().join("production.sqlite3")).unwrap(), seed::cipher(), jobs, Some(rx));
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let (ended, ()) = tokio::join!(scheduler.run(stopped, &clock), async {
        tokio::time::sleep(MINUTE).await;
        engine.send(EngineEvent::OrderRecorded { bot_id: 1, transaction_id: 1 });
        tokio::time::sleep(10 * MINUTE).await;
        stop.send(true).unwrap();
    });
    ended.unwrap();
    let heard = heard.lock().unwrap();
    // T's own scheduled run at the start hands R a manual run; the order's runs are the order's alone.
    let order = |w: &Wake| matches!(w, Wake::Event(EngineEvent::OrderRecorded { .. }));
    let after: Vec<&Vec<Wake>> = heard.iter().skip_while(|run| !run.iter().any(order)).collect();
    assert!(after.iter().map(|run| run.len()).sum::<usize>() >= 2, "the reader heard the order and T's forward: {heard:?}");
    assert!(after.iter().all(|run| run.iter().all(order)), "{heard:?}");
}

// ---- a Binance key's wide read runs beside the runner (the scheduler's job) ----

/// A Binance key on an install of its own, and a local Binance with one deposit and the pairs `pairs` (all trading), whose
/// trade lists answer `trades`: the read waits on them as on the IP's request weight.
struct Beside { dir: tempfile::TempDir, server: wiremock::MockServer, s: seed::Seeded, _lock: deltabadger::lease::EngineLock }

async fn beside(pairs: &[&str], trades: wiremock::ResponseTemplate) -> Beside {
    use wiremock::{matchers::{method, path, path_regex}, Mock, MockServer, ResponseTemplate};
    let (dir, o, s) = common::install();
    let c = o.primary;
    c.execute("UPDATE exchanges SET type = 'Exchanges::Binance', name = 'Binance' WHERE id = ?1", [s.exchange_id]).unwrap();
    let lock = deltabadger::lease::lock(&deltabadger::store::Paths::from_env(&|_| None, dir.path()), chrono::Utc::now()).unwrap();
    deltabadger::lease::claim(&lock, &c, &seed::cipher(), "binance-beside-test", chrono::Utc::now()).unwrap();
    // A server of its own: a 429 leaves its address quiet in this process's gate.
    let server = MockServer::builder().start().await;
    let reply = |body: Value| ResponseTemplate::new(200).set_body_json(body);
    Mock::given(method("GET")).and(path("/sapi/v1/capital/deposit/hisrec")).respond_with(reply(json!([
        { "id":"d1", "network":"BTC", "address":"addr", "addressTag":"", "coin": "BTC", "amount": "0.1", "status": 1, "txId": "0xd1", "insertTime": 1_785_578_400_123_i64 }]))).mount(&server).await;
    let symbols: Vec<Value> = pairs.iter().map(|p| json!({ "symbol": p, "status": "TRADING", "baseAsset": "BTC", "quoteAsset": &p[3..] })).collect();
    Mock::given(method("GET")).and(path("/api/v3/exchangeInfo")).respond_with(reply(json!({ "symbols": symbols }))).mount(&server).await;
    Mock::given(method("GET")).and(path("/api/v3/account")).respond_with(reply(json!({ "balances": [{ "asset": "BTC", "free": "0.1", "locked": "0" }] }))).mount(&server).await;
    Mock::given(method("GET")).and(path("/sapi/v1/convert/tradeFlow")).respond_with(reply(json!({ "list": [], "moreData": false }))).mount(&server).await;
    Mock::given(method("GET")).and(path("/sapi/v1/fiat/payments")).respond_with(reply(json!({ "data": [], "total": 0 }))).mount(&server).await;
    Mock::given(method("GET")).and(path("/sapi/v1/asset/dribblet")).respond_with(reply(json!({ "total": 0, "userAssetDribblets": [] }))).mount(&server).await;
    Mock::given(method("GET")).and(path_regex("^/sapi/v1/(asset/assetDividend|simple-earn/.*)$")).respond_with(reply(json!({ "rows": [], "total": 0 }))).mount(&server).await;
    Mock::given(method("GET")).and(path("/sapi/v1/capital/withdraw/history")).respond_with(reply(json!([]))).mount(&server).await;
    Mock::given(method("GET")).and(path("/api/v3/myTrades")).respond_with(trades).mount(&server).await;
    drop(c);
    // Last night's run: nothing is due by the schedule at the test's clock.
    ran_at(dir.path(), s.api_key_id, "2026-09-20T02:00:05Z", "2026-09-20T02:30:05Z");
    Beside { dir, server, s, _lock: lock }
}

impl Beside {
    fn db(&self) -> Connection { Connection::open(self.dir.path().join("production.sqlite3")).unwrap() }
    fn stored(&self) -> i64 { self.db().query_row("SELECT count(*) FROM account_transactions WHERE tx_id = '0xd1'", [], |r| r.get(0)).unwrap() }
    async fn asked(&self, p: &str) -> usize { self.server.received_requests().await.unwrap().iter().filter(|r| r.url.path() == p).count() }
    /// The scheduler with this key's job as the scheduler builds it, and `more`.
    fn scheduler(&self, job: LedgerSync<LocalBinance>, more: Vec<Box<dyn deltabadger::jobs::Job>>, events: Option<tokio::sync::mpsc::UnboundedReceiver<EngineEvent>>) -> deltabadger::jobs::Scheduler {
        let mut all: Vec<Box<dyn deltabadger::jobs::Job>> = vec![Box::new(job)];
        all.extend(more);
        // The tracker walk an import wakes is resolved as the process resolves it.
        deltabadger::jobs::Scheduler::new(self.db(), seed::cipher(), all, events)
            .with_resolver(deltabadger::jobs::resolve::all(LocalBinance(self.server.uri()), Rc::new(None::<deltabadger::jobs::data_api::DataApi<deltabadger::venue::http::ReqwestTransport>>), deltabadger::tracker::jobs::system_wall()))
    }
    /// The import is stored and its run recorded.
    fn imported(&self) -> bool { self.stored() == 1 && record(self.dir.path(), jobs::LEDGER_SYNC, self.s.api_key_id)[3] == "never" }
    fn job(&self) -> LedgerSync<LocalBinance> { LedgerSync::new(LocalBinance(self.server.uri()), self.s.api_key_id).beside() }
}

/// Waits (real time, at most 120 s: a read after a 429 waits up to 20 s more than its Retry-After, and a full weight
/// to the next minute) until `done`.
async fn until<F: std::future::Future<Output = bool>>(mut done: impl FnMut() -> F) {
    for _ in 0..1200 { if done().await { return; } tokio::time::sleep(std::time::Duration::from_millis(100)).await; }
    panic!("not reached in 120 s");
}

/// A job that notes when it ran.
struct Probe(std::sync::Arc<std::sync::Mutex<Option<std::time::Instant>>>);
impl deltabadger::jobs::Job for Probe {
    fn spec(&self) -> deltabadger::jobs::Spec {
        deltabadger::jobs::Spec { name: "probe", scope: None, schedule: None, jitter: deltabadger::jobs::schedule::Jitter::NONE, retry: deltabadger::jobs::Retry::None,
                                  deadline: deltabadger::jobs::DEADLINE }
    }
    fn run<'a>(&'a self, _: deltabadger::jobs::Cx<'a>, _: Vec<Wake>) -> deltabadger::jobs::JobFuture<'a> {
        Box::pin(async move { *self.0.lock().unwrap() = Some(std::time::Instant::now()); Outcome::Done })
    }
}

/// The read waits on Binance's trade lists for seconds; meanwhile the runner is free: another job due runs and ends
/// before the read is stored. Once read, the next run stores it and records the import's success.
#[tokio::test(flavor = "current_thread")]
async fn a_due_job_runs_while_a_binance_read_waits() {
    let t = beside(&["BTCUSDT"], wiremock::ResponseTemplate::new(200).set_body_json(json!([])).set_delay(std::time::Duration::from_secs(3))).await;
    let probe = std::sync::Arc::new(std::sync::Mutex::new(None));
    let sched = t.scheduler(t.job(), vec![Box::new(Probe(probe.clone()))], None);
    let wakers = sched.wakers();
    let clock = FixedClock("2026-09-20T03:00:00Z".parse().unwrap());
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let key = t.s.api_key_id.to_string();
    let (ended, ()) = tokio::join!(sched.run(stopped, &clock), async {
        wakers.wake(jobs::LEDGER_SYNC, Some(&key), None);
        until(|| async { t.asked("/api/v3/myTrades").await > 0 }).await;
        wakers.wake("probe", None, None);
        until(|| async { probe.lock().unwrap().is_some() }).await;
        assert_eq!(t.stored(), 0, "the probe ran while the read was still waiting on Binance");
        until(|| async { t.imported() }).await;
        stop.send(true).unwrap();
    });
    ended.unwrap();
    assert_eq!(record(t.dir.path(), jobs::LEDGER_SYNC, t.s.api_key_id)[2], "none");
    // One instant: the transfer windows end where the wide completion's coverage does, the run's start by its clock.
    let ends: Vec<i64> = t.server.received_requests().await.unwrap().iter().filter(|r| r.url.path() == "/sapi/v1/capital/deposit/hisrec")
        .filter_map(|r| r.url.query_pairs().find(|(k, _)| k == "endTime").and_then(|(_, v)| v.parse().ok())).collect();
    assert!(!ends.is_empty() && ends.iter().all(|end| *end <= clock.0.timestamp_millis()), "{ends:?}");
}

/// The history repair reads the same history. It waits for an import that is being read, so the import is stored first, and
/// is woken once the import has ended, stored or failed.
#[tokio::test(flavor = "current_thread")]
async fn the_history_repair_waits_for_a_binance_read() {
    use deltabadger::sync::binance_repair::{HistoryRepair, JOB, REPAIR_VERSION};
    for fails in [false, true] {
        let delay = std::time::Duration::from_secs(3);
        let trades = if fails { wiremock::ResponseTemplate::new(400).set_body_json(json!({ "code": -1100, "msg": "no" })) } else { wiremock::ResponseTemplate::new(200).set_body_json(json!([])) };
        let t = beside(&["BTCUSDT"], trades.set_delay(delay)).await;
        let sched = t.scheduler(t.job(), vec![Box::new(HistoryRepair::new(LocalBinance(t.server.uri())))], None);
        let wakers = sched.wakers();
        let clock = FixedClock("2026-09-20T03:00:00Z".parse().unwrap());
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let (key, version) = (t.s.api_key_id.to_string(), REPAIR_VERSION.to_string());
        let repaired = || deltabadger::jobs::state::read(&t.db(), JOB, Some(&version)).unwrap().last_success_at.is_some();
        let (ended, ()) = tokio::join!(sched.run(stopped, &clock), async {
            wakers.wake(jobs::LEDGER_SYNC, Some(&key), None);
            until(|| async { t.asked("/api/v3/myTrades").await > 0 }).await;
            let asked = t.asked("/sapi/v1/capital/deposit/hisrec").await;
            wakers.wake(JOB, Some(&version), None);
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            assert_eq!((t.asked("/sapi/v1/capital/deposit/hisrec").await, repaired(), t.stored()), (asked, false, 0), "nothing read by the repair beside the import");
            until(|| async { repaired() }).await;
            stop.send(true).unwrap();
        });
        ended.unwrap();
        assert_eq!(t.stored(), 1, "failed import: {fails}");
        assert_eq!(record(t.dir.path(), jobs::LEDGER_SYNC, t.s.api_key_id)[2] != "none", fails, "the import's own outcome");
    }
}

/// The history repair downloads beside the runner: other jobs run meanwhile, wakes start no second download, a credential
/// that changes ends it, and what was downloaded is stored by a later run without another download.
#[tokio::test(flavor = "current_thread")]
async fn the_history_repair_downloads_beside_the_runner() {
    use deltabadger::sync::binance_repair::{HistoryRepair, JOB, REPAIR_VERSION};
    const DUST: &str = "/sapi/v1/asset/dribblet";
    for rotated in [false, true] {
        let t = beside(&["BTCUSDT"], wiremock::ResponseTemplate::new(200).set_body_json(json!([]))).await;
        // Each dust window answers late: the download takes a while, after its deposits are read.
        wiremock::Mock::given(wiremock::matchers::path(DUST)).respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({ "total": 0, "userAssetDribblets": [] }))
            .set_delay(std::time::Duration::from_millis(300))).with_priority(1).mount(&t.server).await;
        let sched = t.scheduler(t.job(), vec![Box::new(HistoryRepair::new(LocalBinance(t.server.uri())).beside())], None);
        let wakers = sched.wakers();
        let clock = FixedClock("2026-09-20T03:00:00Z".parse().unwrap());
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let version = REPAIR_VERSION.to_string();
        let state = || deltabadger::jobs::state::read(&t.db(), JOB, Some(&version)).unwrap();
        let (ended, ()) = tokio::join!(sched.run(stopped, &clock), async {
            wakers.wake(JOB, Some(&version), None);
            until(|| async { t.asked(DUST).await > 0 }).await;
            // The run that began the download has ended: the runner is free.
            until(|| async { state().last_run_at.is_some() }).await;
            assert!(state().last_success_at.is_none() && t.stored() == 0, "still downloading");
            let deposits = t.asked("/sapi/v1/capital/deposit/hisrec").await;
            wakers.wake(JOB, Some(&version), None);
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            assert_eq!(t.asked("/sapi/v1/capital/deposit/hisrec").await, deposits, "a wake meanwhile starts no second download");
            if rotated {
                t.db().execute("UPDATE api_keys SET key = ?1, secret = ?2 WHERE id = ?3", rusqlite::params![seed::cipher().encrypt("new-key"), seed::cipher().encrypt("new-secret"), t.s.api_key_id]).unwrap();
            }
            until(|| async { state().last_success_at.is_some() }).await;
            assert_eq!(t.asked("/sapi/v1/capital/deposit/hisrec").await, deposits * (1 + usize::from(rotated)), "rotated: {rotated}");
            stop.send(true).unwrap();
        });
        ended.unwrap();
        assert_eq!(t.stored(), 1);
    }
}

/// A download Binance keeps refusing is tried again beside the runner, then left to the next scheduled run; one that was
/// read but could not be stored stays in hand, and is stored by the next run without another download.
#[tokio::test(flavor = "current_thread")]
async fn a_repair_download_is_kept_until_it_is_stored() {
    use deltabadger::sync::binance_repair::{HistoryRepair, REPAIR_VERSION};
    let t = beside(&["BTCUSDT"], wiremock::ResponseTemplate::new(200).set_body_json(json!([]))).await;
    let clock = FixedClock("2026-09-20T03:00:00Z".parse().unwrap());
    let db = Db::new(t.db(), seed::cipher());
    let job = HistoryRepair::new(LocalBinance(t.server.uri())).beside();
    assert_eq!(job.run(cx(&db, &clock), vec![]).await, Outcome::NothingNew, "the download began");
    until(|| async { job.downloaded() }).await;
    let asked = t.server.received_requests().await.unwrap().len();
    t.db().execute_batch("CREATE TRIGGER no_rows BEFORE INSERT ON account_transactions BEGIN SELECT RAISE(ABORT, 'no'); END").unwrap();
    assert!(matches!(job.run(cx(&db, &clock), vec![]).await, Outcome::Transient(_)));
    t.db().execute_batch("DROP TRIGGER no_rows").unwrap();
    assert_eq!(job.run(cx(&db, &clock), vec![]).await, Outcome::Done);
    assert_eq!((t.stored(), t.server.received_requests().await.unwrap().len()), (1, asked), "stored without another download");
    assert!(!job.downloaded(), "nothing is kept once stored");

    // Every read refused: five tries in one download, then a plain failure (no quick retry that would begin another).
    let t = beside(&["BTCUSDT"], wiremock::ResponseTemplate::new(200).set_body_json(json!([]))).await;
    wiremock::Mock::given(wiremock::matchers::path("/sapi/v1/capital/deposit/hisrec")).respond_with(wiremock::ResponseTemplate::new(503)).with_priority(1).mount(&t.server).await;
    let db = Db::new(t.db(), seed::cipher());
    let job = HistoryRepair::new(LocalBinance(t.server.uri())).beside().retrying(deltabadger::jobs::Retry::Fixed { wait_secs: 0, attempts: 5 });
    assert_eq!(job.run(cx(&db, &clock), vec![]).await, Outcome::NothingNew);
    until(|| async { job.downloaded() }).await;
    let tries = t.asked("/sapi/v1/capital/deposit/hisrec").await;
    assert!(matches!(job.run(cx(&db, &clock), vec![]).await, Outcome::Failed(_)), "version {REPAIR_VERSION}");
    assert!(tries >= 5 && t.stored() == 0, "{tries} tries");
    assert!(!job.downloaded());
}

/// A download is its key's only while the key stays in the account it was read for: moved to another, it is dropped and
/// read again; a key no longer read leaves nothing in hand.
#[tokio::test(flavor = "current_thread")]
async fn a_repair_download_is_dropped_when_its_key_moves_or_goes() {
    use deltabadger::sync::binance_repair::HistoryRepair;
    for moved in [true, false] {
        let t = beside(&["BTCUSDT"], wiremock::ResponseTemplate::new(200).set_body_json(json!([]))).await;
        let clock = FixedClock("2026-09-20T03:00:00Z".parse().unwrap());
        let db = Db::new(t.db(), seed::cipher());
        let job = HistoryRepair::new(LocalBinance(t.server.uri())).beside();
        assert_eq!(job.run(cx(&db, &clock), vec![]).await, Outcome::NothingNew);
        until(|| async { job.downloaded() }).await;
        let (c, key) = (t.db(), t.s.api_key_id);
        if moved {
            let first = deltabadger::identity::Account::first(&c, t.s.user_id, t.s.exchange_id).unwrap().ensure(&c, chrono::Utc::now()).unwrap();
            c.execute("INSERT INTO exchange_accounts (user_id, exchange_id, number, created_at, updated_at) VALUES (?1, ?2, 2, 'now', 'now')", [first.user_id, first.exchange_id]).unwrap();
            let second = deltabadger::identity::Account::by_id(&c, c.last_insert_rowid()).unwrap().unwrap();
            c.execute("DELETE FROM exchange_account_keys WHERE api_key_id = ?1", [key]).unwrap();
            second.add_key(&c, key).unwrap();
            common::two_accounts::confirm(&c, first.id.unwrap(), Some("one"));
            common::two_accounts::confirm(&c, second.id.unwrap(), Some("two"));
        } else {
            c.execute("DELETE FROM api_keys WHERE id = ?1", [key]).unwrap();
        }
        assert_eq!(job.run(cx(&db, &clock), vec![]).await, Outcome::NothingNew, "moved: {moved}");
        assert!(!job.downloaded() && t.stored() == 0, "moved: {moved}: what was read for the old account is gone");
        if moved {
            until(|| async { job.downloaded() }).await;
            assert_eq!(job.run(cx(&db, &clock), vec![]).await, Outcome::Done, "read again for its new account");
        }
    }
}

/// Wakes while the read waits start no second read: an idle READ_DONE reads nothing more, and orders that arrived meanwhile
/// run once after the store, as orders: one narrow read (it asks no pair: none was traded, no bot order is stored).
#[tokio::test(flavor = "current_thread")]
async fn wakes_while_a_binance_read_waits_start_no_second_read() {
    for orders in [0i64, 3] {
        let t = beside(&["BTCUSDT"], wiremock::ResponseTemplate::new(200).set_body_json(json!([])).set_delay(std::time::Duration::from_secs(2))).await;
        let mut engine = deltabadger::engine::events::EngineEvents::default();
        let sched = t.scheduler(t.job(), vec![], Some(engine.subscribe()));
        let wakers = sched.wakers();
        let clock = FixedClock("2026-09-20T03:00:00Z".parse().unwrap());
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let key = t.s.api_key_id.to_string();
        let (ended, ()) = tokio::join!(sched.run(stopped, &clock), async {
            wakers.wake(jobs::LEDGER_SYNC, Some(&key), None);
            until(|| async { t.asked("/api/v3/myTrades").await > 0 }).await;
            for n in 0..orders { engine.send(EngineEvent::OrderRecorded { bot_id: 1, transaction_id: n }); tokio::time::sleep(std::time::Duration::from_millis(100)).await; }
            until(|| async { t.imported() }).await;
            // Time for any run the store would wake.
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            stop.send(true).unwrap();
        });
        ended.unwrap();
        assert_eq!((t.asked("/api/v3/exchangeInfo").await, t.asked("/api/v3/myTrades").await), (1 + usize::from(orders > 0), 1),
                   "{orders} orders: one wide read, then {} narrow one", if orders > 0 { "one" } else { "no" });
        assert_eq!(&record(t.dir.path(), jobs::LEDGER_SYNC, t.s.api_key_id)[2..], &["none".to_string(), "never".to_string()][..]);
    }
}

/// The key's credential changes, or the key is deleted, while its read waits: the read's result is never written. A new
/// credential reads again, under itself.
#[tokio::test(flavor = "current_thread")]
async fn a_binance_read_is_discarded_when_its_key_changes() {
    for deleted in [false, true] {
        let t = beside(&["BTCUSDT"], wiremock::ResponseTemplate::new(200).set_body_json(json!([])).set_delay(std::time::Duration::from_secs(2))).await;
        let sched = t.scheduler(t.job(), vec![], None);
        let wakers = sched.wakers();
        let clock = FixedClock("2026-09-20T03:00:00Z".parse().unwrap());
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let key = t.s.api_key_id;
        let (ended, ()) = tokio::join!(sched.run(stopped, &clock), async {
            wakers.wake(jobs::LEDGER_SYNC, Some(&key.to_string()), None);
            until(|| async { t.asked("/api/v3/myTrades").await > 0 }).await;
            let c = t.db();
            if deleted { c.execute("DELETE FROM api_keys WHERE id = ?1", [key]).unwrap(); }
            else { c.execute("UPDATE api_keys SET key = ?1, secret = ?2 WHERE id = ?3", rusqlite::params![seed::cipher().encrypt("new-key"), seed::cipher().encrypt("new-secret"), key]).unwrap(); }
            if deleted {
                until(|| async { record(t.dir.path(), jobs::LEDGER_SYNC, key)[2] != "none" }).await;
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            } else {
                until(|| async { t.imported() }).await;
            }
            stop.send(true).unwrap();
        });
        ended.unwrap();
        let reads = t.asked("/api/v3/exchangeInfo").await;
        if deleted { assert_eq!((t.stored(), reads), (0, 1), "a deleted key's read writes nothing"); }
        else {
            assert_eq!(reads, 2, "the old credential's read is dropped and the new one reads again");
            let c = t.db();
            let current = deltabadger::sync::cache::ledger_current_for(&c, key).unwrap();
            assert!(current, "what is stored is the new credential's");
        }
    }
}

/// A key deleted while its read waits on Binance ends the read within seconds: no more of its pairs are asked with the
/// removed credential, and nothing is written.
#[tokio::test(flavor = "current_thread")]
async fn a_deleted_keys_binance_read_stops_at_once() {
    let pairs = ["BTCUSDT", "BTCEUR", "BTCUSDC", "BTCTRY", "BTCBRL", "BTCJPY", "BTCPLN", "BTCARS", "BTCZAR", "BTCMXN"];
    let t = beside(&pairs, wiremock::ResponseTemplate::new(200).set_body_json(json!([])).set_delay(std::time::Duration::from_secs(2))).await;
    let sched = t.scheduler(t.job(), vec![], None);
    let wakers = sched.wakers();
    let clock = FixedClock("2026-09-20T03:00:00Z".parse().unwrap());
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let key = t.s.api_key_id;
    let (ended, ()) = tokio::join!(sched.run(stopped, &clock), async {
        wakers.wake(jobs::LEDGER_SYNC, Some(&key.to_string()), None);
        until(|| async { t.asked("/api/v3/myTrades").await > 0 }).await;
        t.db().execute("DELETE FROM api_keys WHERE id = ?1", [key]).unwrap();
        // Nothing wakes the deleted key's job: the read notices by itself.
        until(|| async { record(t.dir.path(), jobs::LEDGER_SYNC, key)[2] != "none" }).await;
        let asked = t.asked("/api/v3/myTrades").await;
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        assert_eq!(t.asked("/api/v3/myTrades").await, asked, "the read ended");
        stop.send(true).unwrap();
    });
    ended.unwrap();
    assert!(t.asked("/api/v3/myTrades").await < pairs.len(), "not every pair was read");
    assert_eq!(t.stored(), 0);
}

/// A watermark another run moved while this read waited is newer than this read's: the store keeps it (compare and set).
#[tokio::test(flavor = "current_thread")]
async fn a_binance_store_keeps_a_watermark_moved_meanwhile() {
    // One trade read: the read's own watermark is its time, older than the one stored meanwhile.
    let trade = json!([{ "symbol": "BTCUSDT", "id": 7, "orderId": 70, "price": "60000", "qty": "0.001", "quoteQty": "60", "commission": "0.06",
                         "commissionAsset": "USDT", "time": 1_788_220_800_000_i64, "isBuyer": true, "isMaker": false }]);
    let t = beside(&["BTCUSDT"], wiremock::ResponseTemplate::new(200).set_body_json(trade).set_delay(std::time::Duration::from_secs(2))).await;
    let db = Db::new(t.db(), seed::cipher());
    let clock = FixedClock("2026-09-20T03:00:00Z".parse().unwrap());
    let key = t.s.api_key_id;
    let newer = "2026-09-20 02:59:00";
    let job = LedgerSync::new(LocalBinance(t.server.uri()), key);
    let (outcome, ()) = tokio::join!(job.run(cx(&db, &clock), vec![]), async {
        until(|| async { t.asked("/api/v3/myTrades").await > 0 }).await;
        t.db().execute("UPDATE api_keys SET last_synced_at = ?1 WHERE id = ?2", rusqlite::params![newer, key]).unwrap();
    });
    assert_eq!(outcome, Outcome::Done);
    assert_eq!(t.stored(), 1);
    let kept: String = t.db().query_row("SELECT last_synced_at FROM api_keys WHERE id = ?1", [key], |r| r.get(0)).unwrap();
    assert_eq!(kept, newer, "the older read's watermark does not replace it");
}

/// The scheduler stops while the read waits: the read ends with it (the second pair is never asked) and nothing is
/// written. The next start reads again and stores it.
#[tokio::test(flavor = "current_thread")]
async fn a_stopped_scheduler_ends_the_binance_read() {
    let t = beside(&["BTCEUR", "BTCUSDT"], wiremock::ResponseTemplate::new(200).set_body_json(json!([])).set_delay(std::time::Duration::from_secs(2))).await;
    let clock = FixedClock("2026-09-20T03:00:00Z".parse().unwrap());
    let key = t.s.api_key_id.to_string();
    for round in 0..2 {
        let sched = t.scheduler(t.job(), vec![], None);
        let wakers = sched.wakers();
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let (ended, ()) = tokio::join!(sched.run(stopped, &clock), async {
            wakers.wake(jobs::LEDGER_SYNC, Some(&key), None);
            if round == 0 {
                until(|| async { t.asked("/api/v3/myTrades").await > 0 }).await;
            } else {
                until(|| async { t.imported() }).await;
            }
            stop.send(true).unwrap();
        });
        ended.unwrap();
        if round == 0 {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            assert_eq!((t.asked("/api/v3/myTrades").await, t.stored()), (1, 0), "the read ended with the scheduler");
        }
    }
    // (A wake that arrives once the import has begun runs after it and reads the pairs again: at least, not exactly, two.)
    assert!(t.asked("/api/v3/myTrades").await >= 3, "the next start read both pairs");
}

/// The read beside the runner meets Binance's rate limit: it reads again after the Retry-After (a fresh read, whatever the
/// first one met) and completes with no sync error. A Retry-After longer than the read may still take is the key's
/// sync error, the read's cap passing during the wait.
#[tokio::test(flavor = "current_thread")]
async fn a_rate_limited_binance_read_beside_the_runner_reads_again_within_its_cap() {
    use wiremock::{matchers::{method, path}, Mock, ResponseTemplate};
    for (retry_after, completes) in [("1", true), ("6", false)] {
        let t = beside(&["BTCEUR", "BTCUSDT"], ResponseTemplate::new(200).set_body_json(json!([]))).await;
        // The first trade list only: this mock outranks the plain one once.
        Mock::given(method("GET")).and(path("/api/v3/myTrades"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", retry_after).insert_header("x-mbx-used-weight-1m", "6020"))
            .up_to_n_times(1).with_priority(1).mount(&t.server).await;
        // The wait after a 429 is its Retry-After plus up to 20 s of spread: the cap passes only in the long one.
        let job = if completes { t.job() } else { t.job().capped(std::time::Duration::from_secs(3)) };
        let sched = t.scheduler(job, vec![], None);
        let wakers = sched.wakers();
        let clock = FixedClock("2026-09-20T03:00:00Z".parse().unwrap());
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let key = t.s.api_key_id;
        let (ended, ()) = tokio::join!(sched.run(stopped, &clock), async {
            wakers.wake(jobs::LEDGER_SYNC, Some(&key.to_string()), None);
            if completes { until(|| async { t.imported() }).await; } else { until(|| async { record(t.dir.path(), jobs::LEDGER_SYNC, key)[2] != "none" }).await; }
            stop.send(true).unwrap();
        });
        ended.unwrap();
        let error: Option<String> = t.db().query_row("SELECT last_sync_error FROM api_keys WHERE id = ?1", [key], |r| r.get(0)).unwrap();
        if completes {
            assert_eq!((error, t.asked("/api/v3/myTrades").await), (None, 3), "read again after the Retry-After, both pairs");
        } else {
            assert_eq!(error.as_deref(), Some("the Binance history read did not finish in time"));
            assert_eq!(t.stored(), 0);
        }
    }
}

/// A completed import whose next run failed (it may have stored part of what it read) stays incomplete while the retry's
/// read waits beside the runner: starting that read is no success, and the tracker withholds what the history decides.
#[tokio::test(flavor = "current_thread")]
async fn a_failed_import_stays_incomplete_while_its_retry_reads() {
    let t = beside(&["BTCUSDT"], wiremock::ResponseTemplate::new(200).set_body_json(json!([])).set_delay(std::time::Duration::from_secs(3))).await;
    let key = t.s.api_key_id;
    let scope = key.to_string();
    for (round, at) in [(0, "2026-09-20T03:00:00Z"), (1, "2026-09-20T04:00:00Z")] {
        let sched = t.scheduler(t.job(), vec![], None);
        let wakers = sched.wakers();
        let clock = FixedClock(at.parse().unwrap());
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let (ended, ()) = tokio::join!(sched.run(stopped, &clock), async {
            let asked = t.asked("/api/v3/myTrades").await;
            wakers.wake(jobs::LEDGER_SYNC, Some(&scope), None);
            if round == 0 { until(|| async { t.imported() }).await; }
            else {
                until(|| async { t.asked("/api/v3/myTrades").await > asked }).await;
                until(|| async { record(t.dir.path(), jobs::LEDGER_SYNC, key)[0] == "2026-09-20T04:00" }).await;
                let c = t.db();
                let incomplete = deltabadger::sync::cache::incomplete(&c, t.s.user_id).unwrap();
                assert!(matches!(incomplete.as_slice(), [i] if matches!(i.why, deltabadger::sync::cache::Why::Running)), "still incomplete while the retry reads");
            }
            stop.send(true).unwrap();
        });
        ended.unwrap();
        if round == 0 {
            // The next run failed after it began storing.
            let c = t.db();
            assert!(deltabadger::sync::cache::incomplete(&c, t.s.user_id).unwrap().is_empty(), "complete after the import");
            deltabadger::jobs::state::mark_incomplete(&c, jobs::LEDGER_SYNC, Some(&scope), "2026-09-20T03:30:00Z".parse().unwrap()).unwrap();
            deltabadger::jobs::state::record_error(&c, jobs::LEDGER_SYNC, Some(&scope), "2026-09-20T03:31:00Z".parse().unwrap(), "Binance A12 unresolved: test").unwrap();
            // A wide retry, so it waits on the pair's trades (nothing moved: a selective one would not ask them).
            deltabadger::sync::binance_pairs::want_wide(&c, key, "2026-09-20T03:30:00Z".parse().unwrap()).unwrap();
        }
    }
}

/// A read that began before UTC midnight and is stored after it: the store invalidates from its own day, so the new day's
/// snapshot the runner published meanwhile stays.
#[tokio::test(flavor = "current_thread")]
async fn a_binance_read_across_midnight_keeps_the_new_days_snapshot() {
    use wiremock::{matchers::{method, path}, Mock, ResponseTemplate};
    let t = beside(&["BTCUSDT"], ResponseTemplate::new(200).set_body_json(json!([])).set_delay(std::time::Duration::from_secs(2))).await;
    let ms = 1_788_220_800_000_i64;
    Mock::given(method("GET")).and(path("/sapi/v1/asset/dribblet")).respond_with(ResponseTemplate::new(200).set_body_json(json!({ "total": 1, "userAssetDribblets": [
        { "transId": "p1", "operateTime": ms, "totalTransferedAmount": "0.1", "totalServiceChargeAmount": "0.01",
          "userAssetDribbletDetails": [{ "transId": "x1", "fromAsset": "DOGE", "amount": "10", "transferedAmount": "0.1", "serviceChargeAmount": "0.01", "operateTime": ms }] }] })))
        .with_priority(1).mount(&t.server).await;
    let now = Rc::new(Cell::new("2026-09-20T23:59:30Z".parse().unwrap()));
    let clock = HandClock(now.clone());
    let sched = t.scheduler(t.job(), vec![], None);
    let wakers = sched.wakers();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let key = t.s.api_key_id;
    let (ended, ()) = tokio::join!(sched.run(stopped, &clock), async {
        wakers.wake(jobs::LEDGER_SYNC, Some(&key.to_string()), None);
        until(|| async { t.asked("/api/v3/myTrades").await > 0 }).await;
        now.set("2026-09-21T00:00:30Z".parse().unwrap());
        t.db().execute("INSERT INTO portfolio_snapshots(user_id,date,created_at,updated_at) VALUES (?1,'2026-09-21','2026-09-21','2026-09-21')", [t.s.user_id]).unwrap();
        until(|| async { t.imported() }).await;
        stop.send(true).unwrap();
    });
    ended.unwrap();
    let c = t.db();
    let dust: i64 = c.query_row("SELECT count(*) FROM account_transactions WHERE tx_id LIKE 'dust-x1-%'", [], |r| r.get(0)).unwrap();
    assert_eq!(dust, 2, "the dust conversion was stored");
    let kept: i64 = c.query_row("SELECT count(*) FROM portfolio_snapshots WHERE user_id = ?1 AND date = '2026-09-21'", [t.s.user_id], |r| r.get(0)).unwrap();
    assert_eq!(kept, 1, "the new day's snapshot stays");
}

/// A wide read that cannot be prepared (the key's stored watermark is unreadable) fails as the inline read does: the
/// error is recorded and the tracker walks again, and publishes.
#[tokio::test(flavor = "current_thread")]
async fn a_binance_read_that_cannot_be_prepared_wakes_the_tracker() {
    let t = beside(&["BTCUSDT"], wiremock::ResponseTemplate::new(200).set_body_json(json!([]))).await;
    t.db().execute("UPDATE api_keys SET last_synced_at = 'not a time' WHERE id = ?1", [t.s.api_key_id]).unwrap();
    let sched = t.scheduler(t.job(), vec![], None);
    let wakers = sched.wakers();
    let clock = FixedClock("2026-09-20T03:00:00Z".parse().unwrap());
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let key = t.s.api_key_id;
    let user = t.s.user_id;
    let (ended, ()) = tokio::join!(sched.run(stopped, &clock), async {
        wakers.wake(jobs::LEDGER_SYNC, Some(&key.to_string()), None);
        until(|| async { record(t.dir.path(), jobs::LEDGER_SYNC, key)[2] != "none" }).await;
        until(|| async { record(t.dir.path(), "tracker_ledger", user)[1] != "never" || record(t.dir.path(), "tracker_ledger", user)[2] != "none" }).await;
        stop.send(true).unwrap();
    });
    ended.unwrap();
    let walk = record(t.dir.path(), "tracker_ledger", user);
    assert_eq!((walk[1] != "never", walk[2].as_str()), (true, "none"), "the walk published: {walk:?}");
    assert_eq!(t.asked("/api/v3/myTrades").await, 0, "nothing was read");
}

/// A store that committed part of a read, in a process that stopped before the run's failure was recorded: started
/// again, the import reads as incomplete (not complete on the earlier import's stamp) until a run completes it.
#[tokio::test(flavor = "current_thread")]
async fn a_partly_stored_binance_read_is_incomplete_without_its_failure_recorded() {
    use wiremock::{matchers::{method, path}, Mock, ResponseTemplate};
    let t = beside(&["BTCUSDT"], ResponseTemplate::new(200).set_body_json(json!([]))).await;
    let db = Db::new(t.db(), seed::cipher());
    let clock = FixedClock("2026-09-20T03:00:00Z".parse().unwrap());
    let key = t.s.api_key_id;
    let job = LedgerSync::new(LocalBinance(t.server.uri()), key);
    let incomplete = || deltabadger::sync::cache::incomplete(&t.db(), t.s.user_id).unwrap().len();
    assert_eq!(job.run(cx(&db, &clock), vec![]).await, Outcome::Done);
    assert_eq!(incomplete(), 0, "complete after the import");
    // The next read finds a trade; its batches commit, and the run ends before its completion commits (the process stops).
    // (A wide read: this Binance's balances never move, so no other run asks a pair with no trade stored.)
    deltabadger::sync::binance_pairs::want_wide(&t.db(), key, clock.0).unwrap();
    Mock::given(method("GET")).and(path("/api/v3/myTrades")).respond_with(ResponseTemplate::new(200).set_body_json(json!([{ "symbol": "BTCUSDT", "id": 7, "orderId": 70,
        "price": "60000", "qty": "0.001", "quoteQty": "60", "commission": "0.06", "commissionAsset": "USDT", "time": 1_788_220_800_000_i64, "isBuyer": true, "isMaker": false }])))
        .up_to_n_times(1).with_priority(1).mount(&t.server).await;
    t.db().execute_batch("CREATE TRIGGER stop_before_completion BEFORE UPDATE OF last_synced_at ON api_keys BEGIN SELECT RAISE(ABORT, 'stopped'); END;").unwrap();
    assert!(matches!(job.run(cx(&db, &clock), vec![]).await, Outcome::Failed(_)));
    let trades: i64 = t.db().query_row("SELECT count(*) FROM account_transactions WHERE tx_id LIKE 'BTCUSDT-70-7%'", [], |r| r.get(0)).unwrap();
    assert!(trades > 0, "part of the read was stored");
    assert_eq!(record(t.dir.path(), jobs::LEDGER_SYNC, key)[2], "none", "no failure recorded");
    assert_eq!(incomplete(), 1, "a partly stored read is incomplete");
    t.db().execute_batch("DROP TRIGGER stop_before_completion").unwrap();
    assert_eq!(job.run(cx(&db, &clock), vec![]).await, Outcome::Done);
    assert_eq!(incomplete(), 0, "complete once a run completes it");
}

/// An import whose last run failed shows as stopped; once a run begins a read beside the runner it is under way again
/// (not stopped) while the read waits. The tracker's own coverage of an unstamped import is the publish change's.
#[tokio::test(flavor = "current_thread")]
async fn a_binance_read_beside_the_runner_is_an_import_under_way() {
    let t = beside(&["BTCUSDT"], wiremock::ResponseTemplate::new(200).set_body_json(json!([])).set_delay(std::time::Duration::from_secs(3))).await;
    let key = t.s.api_key_id;
    {
        let c = t.db();
        let scope = key.to_string();
        deltabadger::jobs::state::mark_incomplete(&c, jobs::LEDGER_SYNC, Some(&scope), "2026-09-20T02:00:00Z".parse().unwrap()).unwrap();
        deltabadger::jobs::state::record_error(&c, jobs::LEDGER_SYNC, Some(&scope), "2026-09-20T02:30:00Z".parse().unwrap(), "dropped past its 3600s deadline").unwrap();
        assert!(deltabadger::sync::cache::stopped(&c, t.s.user_id).unwrap(), "a failed import is stopped");
    }
    let sched = t.scheduler(t.job(), vec![], None);
    let wakers = sched.wakers();
    let clock = FixedClock("2026-09-20T03:00:00Z".parse().unwrap());
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let (ended, ()) = tokio::join!(sched.run(stopped, &clock), async {
        wakers.wake(jobs::LEDGER_SYNC, Some(&key.to_string()), None);
        until(|| async { t.asked("/api/v3/myTrades").await > 0 }).await;
        let c = t.db();
        assert!(!deltabadger::sync::cache::stopped(&c, t.s.user_id).unwrap(), "under way while the read waits");
        assert_eq!(t.stored(), 0);
        until(|| async { t.imported() }).await;
        stop.send(true).unwrap();
    });
    ended.unwrap();
}

// ---- binance-backfill: a pair's trades older than the oldest one stored (2.x kept a pair's 500 newest) ----

mod binance_backfill {
    use super::*;
    use deltabadger::sync::binance_ledger::{self, Backfilled, Pacing};

    /// A Binance key whose ledger this credential produced (watermark, origin stamp, job state), holding BTCUSDT's trades
    /// 3 and 4 as the sync stores them.
    fn binance() -> (tempfile::TempDir, Connection, i64, i64) {
        let (dir, o, s) = common::install();
        let c = o.primary;
        c.execute("UPDATE exchanges SET type = 'Exchanges::Binance', name = 'Binance' WHERE id = ?1", [s.exchange_id]).unwrap();
        for id in [3, 4] {
            c.execute("INSERT INTO account_transactions (user_id, exchange_id, api_key_id, tx_id, entry_type, base_currency, base_amount, quote_currency, quote_amount, \
                       transacted_at, raw_data, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, 0, 'BTC', 1, 'USDT', 10, ?5, ?6, '2026-09-01', '2026-09-01')",
                      rusqlite::params![s.user_id, s.exchange_id, s.api_key_id, format!("BTCUSDT-7-{id}"), format!("2026-09-0{id} 00:00:00"), trade(id).to_string()]).unwrap();
        }
        let producer = deltabadger::engine::model::credential_version_by_id(&c, s.api_key_id).unwrap().unwrap();
        let tx = c.unchecked_transaction().unwrap();
        sync::cache::record_ledger(&deltabadger::engine::model::check_credential_result(&tx, &Some(producer.clone())).unwrap(), s.api_key_id, &producer, clock().now()).unwrap();
        tx.commit().unwrap();
        c.execute("UPDATE api_keys SET last_synced_at = '2026-09-19 00:00:00' WHERE id = ?1", [s.api_key_id]).unwrap();
        deltabadger::jobs::state::record_success(&c, jobs::LEDGER_SYNC, Some(&s.api_key_id.to_string()), "2026-09-19T02:00:00Z".parse().unwrap()).unwrap();
        (dir, c, s.api_key_id, s.user_id)
    }

    fn trade(id: i64) -> Value { charged(id, "0") }

    /// A trade whose commission, in BNB, is `commission`.
    fn charged(id: i64, commission: &str) -> Value {
        json!({ "id": id, "orderId": 7, "time": 1_788_000_000_000i64 + id * 1000, "qty": "1", "quoteQty": "10", "commission": commission, "commissionAsset": "BNB", "isBuyer": true })
    }

    /// Binance's answers: the pair, and its trades 1 to 4 from id 0 (twice, for a second run).
    fn venue() -> ScriptedTransport { venue_charging("0") }

    fn venue_charging(commission: &str) -> ScriptedTransport {
        let info = ok(json!({ "symbols": [{ "symbol": "BTCUSDT", "baseAsset": "BTC", "quoteAsset": "USDT", "status": "TRADING" }] }));
        let trades = ok(json!([charged(1, commission), charged(2, commission), trade(3), trade(4)]));
        ScriptedTransport::from_script(&json!({ "GET /api/v3/exchangeInfo": [info.clone(), info], "GET /api/v3/myTrades": [trades.clone(), trades] }))
    }

    async fn backfill(dir: &tempfile::TempDir, c: &Connection, key: i64, t: &ScriptedTransport) -> Result<Vec<Backfilled>, SyncError> {
        let db = Db::new(Connection::open(dir.path().join("production.sqlite3")).unwrap(), seed::cipher());
        let (credentials, _) = sync::credentials_with_version(c, &seed::cipher(), key).unwrap();
        binance_ledger::backfill(&db, t.clone(), "https://api.binance.com", key, &credentials, &clock(), Pacing::NONE, &["BTCUSDT".to_string()]).await
    }

    /// What the backfill must leave alone: the watermark, every ledger stamp and the ledger job's state.
    fn untouched(c: &Connection, key: i64) -> (Option<String>, Vec<(String, String)>) {
        let at = c.query_row("SELECT last_synced_at FROM api_keys WHERE id = ?1", [key], |r| r.get(0)).unwrap();
        let mut s = c.prepare("SELECT key, value FROM app_configs WHERE key LIKE '%ledger_origin%' OR key LIKE '%ledger_partial%' OR key LIKE '%ledger_sync%' ORDER BY key").unwrap();
        (at, s.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect())
    }

    fn trade_ids(c: &Connection, user: i64) -> Vec<String> {
        let mut s = c.prepare("SELECT tx_id FROM account_transactions WHERE user_id = ?1 AND tx_id LIKE 'BTCUSDT-%' ORDER BY tx_id").unwrap();
        s.query_map([user], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    }

    fn from_ids(t: &ScriptedTransport) -> Vec<String> {
        t.requests().iter().filter(|q| q.path == "/api/v3/myTrades").map(|q| q.query.iter().find(|(k, _)| *k == "fromId").unwrap().1.clone()).collect()
    }

    /// Read from id 0, stored up to the oldest trade held, nothing twice; the watermark and stamps unchanged; a second
    /// run finds nothing older to add.
    #[tokio::test(flavor = "current_thread")]
    async fn a_pairs_older_trades_are_read_from_its_first_and_stored_once() {
        let (dir, c, key, user) = binance();
        let before = untouched(&c, key);
        let t = venue();
        assert_eq!(backfill(&dir, &c, key, &t).await.unwrap(), [Backfilled { symbol: "BTCUSDT".into(), inserted: 2, duplicates: 0 }]);
        assert_eq!(from_ids(&t), ["0"]);
        assert_eq!(trade_ids(&c, user), ["BTCUSDT-7-1", "BTCUSDT-7-2", "BTCUSDT-7-3", "BTCUSDT-7-4"]);
        assert_eq!(untouched(&c, key), before, "the watermark, the ledger stamps and the job state stay");
        assert_eq!(backfill(&dir, &c, key, &t).await.unwrap(), [Backfilled { symbol: "BTCUSDT".into(), inserted: 0, duplicates: 0 }], "a second run adds nothing");
        assert_eq!(trade_ids(&c, user).len(), 4);
    }

    /// A row a file wrote on either coin of the pair (an origin recorded, or a file's shape) refuses the pair before
    /// anything is read.
    #[tokio::test(flavor = "current_thread")]
    async fn a_file_row_on_either_coin_refuses_the_pair_and_reads_nothing() {
        for (coin, recorded) in [("BTC", true), ("USDT", false)] {
            let (dir, c, key, user) = binance();
            let exchange: i64 = c.query_row("SELECT exchange_id FROM api_keys WHERE id = ?1", [key], |r| r.get(0)).unwrap();
            c.execute("INSERT INTO account_transactions (user_id, exchange_id, api_key_id, tx_id, entry_type, base_currency, base_amount, transacted_at, raw_data, created_at, updated_at) \
                       VALUES (?1, ?2, ?3, ?4, 4, ?5, 1, '2026-08-01 00:00:00', ?6, '2026-09-01', '2026-09-01')",
                      rusqlite::params![user, exchange, key, recorded.then_some("file-1"), coin, if recorded { r#"{"source":"file"}"# } else { "{}" }]).unwrap();
            if recorded {
                c.execute("INSERT INTO import_row_origins (transaction_id, import_kind, created_at) VALUES (?1, 'deltabadger', '2026-09-01')", [c.last_insert_rowid()]).unwrap();
            }
            let t = venue();
            let refused = backfill(&dir, &c, key, &t).await.unwrap_err().0;
            assert!(refused.contains("a file import holds rows"), "{coin}: {refused}");
            assert!(from_ids(&t).is_empty(), "{coin}: nothing read");
            assert_eq!(trade_ids(&c, user).len(), 2);
        }
    }

    /// A file row of the account: `coin` as its base, `fee` as its fee coin, `tx_id` as the file wrote it.
    fn file_row(c: &Connection, key: i64, coin: &str, fee: Option<&str>, tx_id: Option<&str>) {
        let (user, exchange): (i64, i64) = c.query_row("SELECT user_id, exchange_id FROM api_keys WHERE id = ?1", [key], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        c.execute("INSERT INTO account_transactions (user_id, exchange_id, api_key_id, tx_id, entry_type, base_currency, base_amount, fee_currency, fee_amount, transacted_at, \
                   raw_data, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, 0, ?5, 1, ?6, 1, '2026-08-01 00:00:00', '{}', '2026-09-01', '2026-09-01')",
                  rusqlite::params![user, exchange, key, tx_id, coin, fee]).unwrap();
    }

    /// A file row's id never sets where the read stops (a restored ETH row carrying BTCUSDT's id 1 leaves the stop at 3,
    /// so trades 1 and 2 are read), and a file row holding a fill's id refuses the pair: that fill would be counted a
    /// duplicate of it. Nothing is stored.
    #[tokio::test(flavor = "current_thread")]
    async fn a_file_rows_id_neither_sets_the_stop_nor_takes_a_fills_place() {
        let (dir, c, key, user) = binance();
        file_row(&c, key, "ETH", None, Some("BTCUSDT-7-1"));
        let t = venue();
        assert!(backfill(&dir, &c, key, &t).await.unwrap_err().0.contains("a row with one of its trades' ids"));
        assert_eq!(from_ids(&t), ["0"], "read up to the venue's own lowest, 3");
        assert_eq!(trade_ids(&c, user), ["BTCUSDT-7-1", "BTCUSDT-7-3", "BTCUSDT-7-4"]);
    }

    /// A file's coin in another case, and a file row whose fee is a coin the fills charge (BNB), refuse the pair; the
    /// second is found once the trades are read, before anything is stored. A commission of nothing charges no coin.
    #[tokio::test(flavor = "current_thread")]
    async fn a_file_row_in_another_case_or_on_the_fills_fee_coin_refuses_the_pair() {
        for (coin, fee, read) in [("btc", None, false), ("XRP", Some("bnb"), true)] {
            let (dir, c, key, user) = binance();
            file_row(&c, key, coin, fee, None);
            let t = venue_charging("0.001");
            assert!(backfill(&dir, &c, key, &t).await.unwrap_err().0.contains("a file import holds rows"), "{coin}");
            assert_eq!(!from_ids(&t).is_empty(), read, "{coin}");
            assert_eq!(trade_ids(&c, user).len(), 2, "{coin}: nothing stored");
        }
        let (dir, c, key, user) = binance();
        file_row(&c, key, "XRP", Some("bnb"), None);
        assert_eq!(backfill(&dir, &c, key, &venue()).await.unwrap(), [Backfilled { symbol: "BTCUSDT".into(), inserted: 2, duplicates: 0 }], "no BNB charged");
        assert_eq!(trade_ids(&c, user).len(), 4);
    }

    /// Binance's own words never reach the error text.
    #[tokio::test(flavor = "current_thread")]
    async fn a_venue_failure_is_said_without_the_venues_answer() {
        let (dir, c, key, user) = binance();
        let info = ok(json!({ "symbols": [{ "symbol": "BTCUSDT", "baseAsset": "BTC", "quoteAsset": "USDT", "status": "TRADING" }] }));
        let t = ScriptedTransport::from_script(&json!({ "GET /api/v3/exchangeInfo": [info], "GET /api/v3/myTrades": [{ "status": 400, "body": { "code": -1, "msg": "venue-detail" } }] }));
        let error = backfill(&dir, &c, key, &t).await.unwrap_err().0;
        assert!(error.contains("BTCUSDT") && !error.contains("venue-detail"), "{error}");
        assert_eq!(trade_ids(&c, user).len(), 2);
    }

    /// Rows landing invalidate the tracker's derived days in their own transaction.
    #[tokio::test(flavor = "current_thread")]
    async fn stored_trades_invalidate_the_trackers_derived_days() {
        let (dir, c, key, user) = binance();
        c.execute("INSERT INTO portfolio_snapshots (user_id, date, value_usd, invested_usd, partial, created_at, updated_at) VALUES (?1, '2099-01-01', 1, 1, 0, 'now', 'now')", [user]).unwrap();
        backfill(&dir, &c, key, &venue()).await.unwrap();
        assert_eq!(c.query_row("SELECT count(*) FROM portfolio_snapshots WHERE user_id = ?1", [user], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }

    /// A pair with no trade stored is the sync's to read whole: refused.
    #[tokio::test(flavor = "current_thread")]
    async fn a_pair_with_no_stored_trade_is_refused() {
        let (dir, c, key, _) = binance();
        c.execute("DELETE FROM account_transactions WHERE tx_id LIKE 'BTCUSDT-%'", []).unwrap();
        let t = venue();
        assert!(backfill(&dir, &c, key, &t).await.unwrap_err().0.contains("no trade of it is stored"));
        assert!(from_ids(&t).is_empty());
    }
}
