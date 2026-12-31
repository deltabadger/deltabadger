//! Interactive Brokers isn't supported (`engine::retired`): an install 2.x made with it starts, keeps its history and loses
//! its connection and balances, once this engine owns it and never before; an order 2.x left open there refuses the takeover.
mod common;
use common::seed::{self, BotSpec, Seeded};
use deltabadger::engine::{handover, retired, EngineError, FixedClock};
use deltabadger::venue::fake::FakeFactory;
use deltabadger::{lease, store};
use rusqlite::{params, Connection};
use serde_json::json;

const T: &str = "2026-09-01 10:00:00";
fn now() -> chrono::DateTime<chrono::Utc> { "2026-09-10T12:00:00Z".parse().unwrap() }
fn count(c: &Connection, sql: &str) -> i64 { c.query_row(sql, [], |r| r.get(0)).unwrap() }
fn take_over(dir: &std::path::Path, o: &store::Opened) -> Result<handover::Takeover, EngineError> {
    let lock = lease::lock(&store::Paths::from_env(&|_| None, dir), now()).unwrap();
    handover::take_over(&lock, o, &seed::cipher(), "test", now())
}
fn hard_stop(r: Result<handover::Takeover, EngineError>) -> String {
    match r { Err(EngineError::HardStop(m)) => m, Err(e) => panic!("not a hard stop: {e:?}"), Ok(_) => panic!("taken over") }
}

struct Old { dir: tempfile::TempDir, o: store::Opened, kraken: Seeded, ibkr: Seeded, bot: i64 }
/// A 2.x install with a Kraken bot and all Interactive Brokers can have left: a key, a pending connection, a stopped bot
/// with a filled order, a ledger row, and balances (2.x's own and the store's).
fn old() -> Old {
    let (dir, o, kraken) = common::install();
    let c = &o.primary;
    seed::insert_bot(c, &kraken, &BotSpec::weekly(60.0, "2099-01-01 00:00:00"));
    c.execute("INSERT INTO exchanges (type, name, available, maker_fee, taker_fee, created_at, updated_at) VALUES (?1, 'Interactive Brokers', 1, '0', '0', ?2, ?2)", [retired::IBKR, T]).unwrap();
    let exchange = c.last_insert_rowid();
    let ibkr = Seeded { user_id: kraken.user_id, exchange_id: exchange, btc: kraken.btc, quote: kraken.quote, ticker_id: kraken.ticker_id, api_key_id: key(c, kraken.user_id, exchange) };
    let bot = seed::insert_bot(c, &ibkr, &BotSpec { status: 2, ..BotSpec::weekly(60.0, "2026-08-01 00:00:00") });
    order(c, &ibkr, bot, "FILLED", 2, "0.5");
    c.execute("INSERT INTO account_transactions (user_id, exchange_id, api_key_id, entry_type, base_currency, base_amount, quote_currency, quote_amount, tx_id, transacted_at, created_at, updated_at) \
               VALUES (?1, ?2, ?3, 0, 'BTC', 0.5, 'EUR', 100, 'IB-1', ?4, ?4, ?4)", params![ibkr.user_id, exchange, ibkr.api_key_id, T]).unwrap();
    c.execute("INSERT INTO account_balances (user_id, exchange_id, asset_id, free, synced_at, created_at, updated_at) VALUES (?1, ?2, ?3, 0.5, ?4, ?4, ?4)", params![ibkr.user_id, exchange, ibkr.btc, T]).unwrap();
    c.execute("INSERT INTO ibkr_registrations (user_id, exchange_id, revision, rsa_signature_key, rsa_encryption_key, dh_param, status, created_at, updated_at) VALUES (?1, ?2, 1, 'a', 'b', 'c', 3, ?3, ?3)",
              params![ibkr.user_id, exchange, T]).unwrap();
    Old { dir, o, kraken, ibkr, bot }
}
fn key(c: &Connection, user: i64, exchange: i64) -> i64 {
    let e = |v: &str| seed::cipher().encrypt(v);
    c.execute("INSERT INTO api_keys (user_id, exchange_id, key, secret, access_token, rsa_signature_key, status, key_type, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 0, ?7, ?7)",
              params![user, exchange, e("consumer"), e("secret"), e("token"), e("pem"), T]).unwrap();
    c.last_insert_rowid()
}
fn order(c: &Connection, s: &Seeded, bot: i64, id: &str, external_status: i64, filled: &str) {
    seed::insert_row(c, s, bot, s.btc, &json!({ "external_id": id, "external_status": external_status, "side": 0, "amount": "0.5", "quote_amount": "100",
        "amount_exec": filled, "quote_amount_exec": "100", "created_at": T }));
}
/// (keys, pending connections, the store's balances, 2.x's balances) of Interactive Brokers.
fn held(c: &Connection, ibkr: i64) -> [i64; 4] {
    ["api_keys", "ibkr_registrations", "exchange_account_balances", "account_balances"].map(|t| count(c, &format!("SELECT count(*) FROM {t} WHERE exchange_id = {ibkr}")))
}
fn history(c: &Connection, ibkr: i64) -> (i64, i64, i64) {
    (count(c, &format!("SELECT count(*) FROM bots WHERE exchange_id = {ibkr}")), count(c, &format!("SELECT count(*) FROM transactions WHERE exchange_id = {ibkr}")),
     count(c, &format!("SELECT count(*) FROM account_transactions WHERE exchange_id = {ibkr}")))
}
fn available(c: &Connection, ibkr: i64) -> i64 { count(c, &format!("SELECT available FROM exchanges WHERE id = {ibkr}")) }

#[test]
fn an_old_install_starts_without_its_connection_and_keeps_its_history() {
    let f = old();
    let (c, ibkr) = (&f.o.primary, f.ibkr.exchange_id);
    let before = history(c, ibkr);
    assert_eq!(held(c, ibkr), [1, 1, 0, 1]);
    let t = take_over(f.dir.path(), &f.o).unwrap();
    assert_eq!(t.eligible.len(), 1, "the Kraken bot runs");
    assert_eq!((held(c, ibkr), available(c, ibkr)), ([0; 4], 0));
    assert_eq!(history(c, ibkr), before);
    assert_eq!(count(c, &format!("SELECT count(*) FROM api_keys WHERE id = {}", f.kraken.api_key_id)), 1, "another exchange's key stays");
    assert_eq!(count(c, "SELECT available FROM exchanges WHERE type = 'Exchanges::Kraken'"), 1);
    // Every later start does it again: a key put back (a restored row) goes too, and a start with nothing to do changes nothing.
    key(c, f.ibkr.user_id, ibkr);
    take_over(f.dir.path(), &f.o).unwrap();
    assert_eq!(held(c, ibkr), [0; 4]);
    let rows = |c: &Connection| c.query_row("SELECT total_changes()", [], |r| r.get::<_, i64>(0)).unwrap();
    let at = rows(c);
    retired::retire(c, now()).unwrap();
    assert_eq!((rows(c), history(c, ibkr)), (at, before));
}

/// A working bot of 2.x is set aside with its reason: it neither trades nor stops the start.
#[test]
fn a_working_bot_is_set_aside() {
    let f = old();
    f.o.primary.execute("UPDATE bots SET status = 1 WHERE id = ?1", [f.bot]).unwrap();
    let t = take_over(f.dir.path(), &f.o).unwrap();
    assert_eq!(t.set_aside.iter().map(|a| a.id).collect::<Vec<_>>(), [f.bot]);
    assert!(!t.eligible.contains(&f.bot));
}

/// 2.x's queue row of `class` on `bot`, claimed by a process that died.
fn queued(f: &Old, class: &str, bot: i64, more: &[serde_json::Value]) {
    let mut args = vec![json!({ "_aj_globalid": format!("gid://deltabadger/Bots::DcaMultiAsset/{bot}") })];
    args.extend_from_slice(more);
    f.o.queue.execute("INSERT INTO solid_queue_jobs (queue_name, class_name, arguments, active_job_id, priority, created_at, updated_at) VALUES ('default', ?1, ?2, 'a', 0, ?3, ?3)",
                      params![class, json!({ "job_class": class, "arguments": args }).to_string(), T]).unwrap();
    f.o.queue.execute("INSERT INTO solid_queue_failed_executions (job_id, error, created_at) VALUES (?1, 'pruned', ?2)", params![f.o.queue.last_insert_rowid(), T]).unwrap();
}
fn line(f: &Old, bot: i64, event: &str, at: &str) {
    f.o.primary.execute("INSERT INTO bot_activity_logs (bot_id, event, created_at) VALUES (?1, ?2, ?3)", params![bot, event, at]).unwrap();
}
fn delete_bot(f: &Old) { f.o.primary.execute("UPDATE bots SET status = 3 WHERE id = ?1", [f.bot]).unwrap(); }
/// The refusal names `said` and a step that works in 2.x, and nothing was deleted or claimed.
fn refused(f: &Old, said: &str) -> String {
    let c = &f.o.primary;
    let m = hard_stop(take_over(f.dir.path(), &f.o));
    assert!(m.contains(said) && m.contains("delete the bot in the earlier version") && m.contains("won't track") && !m.contains("Contact support"), "{m}");
    assert_eq!((held(c, f.ibkr.exchange_id), available(c, f.ibkr.exchange_id)), ([1, 1, 0, 1], 1));
    assert!(lease::read(c, &seed::cipher()).unwrap().is_none(), "2.x still owns the install");
    m
}

/// An order still open there, whichever exchange its bot is on now, refuses the takeover until 2.x settles it or its bot
/// is deleted; a deleted bot's order refuses neither a later start nor the handback.
#[tokio::test(flavor = "current_thread")]
async fn an_open_order_refuses_the_takeover_until_its_bot_is_deleted() {
    for (moved, deleted) in [(false, false), (false, true), (true, false), (true, true)] {
        let f = old();
        let (c, ibkr) = (&f.o.primary, f.ibkr.exchange_id);
        order(c, &f.ibkr, f.bot, "OPEN-7", 1, "0");
        if moved { c.execute("UPDATE bots SET exchange_id = ?1 WHERE id = ?2", [f.kraken.exchange_id, f.bot]).unwrap(); }
        refused(&f, &format!("Bot {}: Interactive Brokers order OPEN-7 is still open", f.bot));
        if deleted { delete_bot(&f); } else { c.execute("UPDATE transactions SET external_status = 2 WHERE external_id = 'OPEN-7'", []).unwrap(); }
        take_over(f.dir.path(), &f.o).unwrap();
        take_over(f.dir.path(), &f.o).unwrap();
        assert_eq!(held(c, ibkr), [0; 4]);
        if deleted {
            let lock = lease::lock(&store::Paths::from_env(&|_| None, f.dir.path()), now()).unwrap();
            handover::hand_back(&lock, &f.o, &FakeFactory::default(), &seed::cipher(), &FixedClock(now() + chrono::Duration::hours(1))).await.unwrap();
            assert_eq!(count(c, "SELECT external_status FROM transactions WHERE external_id = 'OPEN-7'"), 1, "the row stays as 2.x wrote it");
            // Taken over again, the engine runs beside it.
            c.execute("UPDATE bots SET status = 2 WHERE status <> 3", []).unwrap();
            handover::take_over(&lock, &f.o, &seed::cipher(), "test", now() + chrono::Duration::hours(2)).unwrap();
            // Nor does an encryption reset wait for that order.
            let copy = store::copy_in_memory(&store::Paths::from_env(&|_| None, f.dir.path())).unwrap();
            let owed = deltabadger::rotation::owed(&lock, &copy, now() + chrono::Duration::hours(2)).unwrap();
            assert!(!owed.iter().any(|l| l.contains(&format!("Bot {}", f.bot)) || l.contains("Interactive Brokers")), "{owed:?}");
            let own = store::open(&store::Paths::from_env(&|_| None, f.dir.path())).unwrap().primary;
            let mut e = deltabadger::engine::run::Engine::new(own, FakeFactory::default(), seed::cipher(), lock);
            deltabadger::engine::run::step(&mut e, &FixedClock(now() + chrono::Duration::hours(3))).await.unwrap();
        }
    }
}

/// Nobody can clear an open row no bot has, and an imported row was never an order at the venue: neither refuses.
#[test]
fn an_order_without_a_bot_and_an_imported_row_do_not_refuse() {
    let f = old();
    order(&f.o.primary, &f.ibkr, f.bot, "OPEN-8", 1, "0");
    f.o.primary.execute("UPDATE transactions SET bot_id = NULL WHERE external_id = 'OPEN-8'", []).unwrap();
    take_over(f.dir.path(), &f.o).unwrap();
    let f = old();
    order(&f.o.primary, &f.ibkr, f.bot, "imported_2_9", 1, "0");
    take_over(f.dir.path(), &f.o).unwrap();
}

/// An order 2.x may have sent and whose result it never learned refuses too, by every trace 2.x leaves of one, until its bot is deleted.
#[test]
fn an_order_of_unknown_result_refuses_the_takeover_until_its_bot_is_deleted() {
    let transient = |f: &Old, v: serde_json::Value| { f.o.primary.execute("UPDATE bots SET transient_data = json_patch(transient_data, ?1) WHERE id = ?2", params![v.to_string(), f.bot]).unwrap(); };
    type Trace<'a> = (&'a str, Box<dyn Fn(&Old)>);
    let traces: Vec<Trace> = vec![
        ("a dead placement job", Box::new(|f| queued(f, "Bot::ActionJob", f.bot, &[]))),
        ("a dead sale job", Box::new(|f| queued(f, "Bot::LiquidateExitedJob", f.bot, &[]))),
        ("a dead redeploy job", Box::new(|f| queued(f, "Bot::RedeployJob", f.bot, &[]))),
        ("an accepted order never recorded", Box::new(|f| queued(f, "Bot::FetchAndCreateOrderJob", f.bot, &[json!("IB-77")]))),
        ("an ambiguous line", Box::new(|f| line(f, f.bot, "placement_ambiguous", T))),
        ("an ambiguous line, then a stop", Box::new(|f| { line(f, f.bot, "placement_ambiguous", T); line(f, f.bot, "stopped", "2026-09-01 11:00:00"); })),
        ("a failed order after a network error", Box::new(|f| {
            order(&f.o.primary, &f.ibkr, f.bot, "LOST", 0, "0");
            f.o.primary.execute("UPDATE transactions SET status = 1, external_id = NULL, external_status = NULL, error_messages = '[\"Net::ReadTimeout\"]' WHERE external_id = 'LOST'", []).unwrap();
        })),
        ("a signal marker", Box::new(move |f| transient(f, json!({ "signal_placement_unresolved": { "id": "m", "at": T, "side": "buy", "error": "x" } })))),
        ("a sale marker", Box::new(move |f| transient(f, json!({ "liquidation_pending": { "id": "m", "symbol": "BTC", "state": "ambiguous" } })))),
        ("a redeploy marker", Box::new(move |f| transient(f, json!({ "redeploy_pending": { "id": "m", "state": "placing" } })))),
    ];
    for (name, trace) in traces {
        println!("{name}");
        let f = old();
        trace(&f);
        refused(&f, &format!("Bot {}: an order may have been placed on Interactive Brokers", f.bot));
        delete_bot(&f);
        take_over(f.dir.path(), &f.o).unwrap();
        assert_eq!(held(&f.o.primary, f.ibkr.exchange_id), [0; 4]);
    }
}

/// A command that never places an order leaves none, and another exchange's bot is taken over with its line.
#[test]
fn what_places_no_order_there_does_not_refuse() {
    for class in ["Bot::DeclineRedeployJob", "Bot::ResolveLiquidationJob", "Bot::ResolveRedeployJob"] {
        let f = old();
        queued(&f, class, f.bot, &[]);
        take_over(f.dir.path(), &f.o).unwrap();
    }
    let f = old();
    let other = count(&f.o.primary, "SELECT min(id) FROM bots");
    queued(&f, "Bot::ActionJob", other, &[]);
    line(&f, other, "placement_ambiguous", T);
    take_over(f.dir.path(), &f.o).unwrap();
}

/// A second account: its balances go first, so an empty one is retired and refuses no handback; one with rows stays, and a
/// duplicate stays one, so its rows are not counted twice.
#[test]
fn a_second_account_is_retired_when_empty_and_a_duplicate_stays_one() {
    use deltabadger::identity;
    for rows in [false, true] {
        let f = old();
        let (c, ibkr) = (&f.o.primary, f.ibkr.exchange_id);
        take_over(f.dir.path(), &f.o).unwrap();
        let first = identity::ensure_account(c, f.ibkr.user_id, ibkr, now()).unwrap();
        let second = identity::new_account(c, f.ibkr.user_id, ibkr, now()).unwrap();
        c.execute("INSERT INTO exchange_account_balances (user_id, exchange_id, account_id, asset_id, free, locked, synced_at, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, 1, 0, ?5, ?5, ?5)",
                  params![f.ibkr.user_id, ibkr, second, f.ibkr.btc, T]).unwrap();
        if rows {
            c.execute("INSERT INTO account_transactions (user_id, exchange_id, entry_type, base_currency, base_amount, transacted_at, created_at, updated_at) VALUES (?1, ?2, 0, 'BTC', 1, ?3, ?3, ?3)", params![f.ibkr.user_id, ibkr, T]).unwrap();
            c.execute("INSERT INTO exchange_account_rows (account_transaction_id, account_id, venue_tx_id) VALUES (?1, ?2, 'IB-2')", params![c.last_insert_rowid(), second]).unwrap();
            c.execute("INSERT INTO exchange_account_standings (duplicate_id, survivor_id, user_id, exchange_id, since, basis) VALUES (?1, ?2, ?3, ?4, ?5, '')", params![second, first, f.ibkr.user_id, ibkr, T]).unwrap();
        }
        retired::retire(c, now()).unwrap();
        let live = count(c, &format!("SELECT count(*) FROM exchange_accounts WHERE id = {second} AND removed_at IS NULL"));
        assert_eq!((held(c, ibkr), live), ([0; 4], i64::from(rows)));
        assert_eq!(count(c, "SELECT count(*) FROM exchange_account_standings"), i64::from(rows));
    }
}

/// A handback waits until the bot is deleted, then gives 2.x its exchange back.
#[tokio::test(flavor = "current_thread")]
async fn the_bots_page_deletes_it_and_the_handback_passes() {
    use common::web::Browser;
    use deltabadger::web::session::{self, SessionData};
    let f = old();
    let c = &f.o.primary;
    c.execute("UPDATE bots SET status = 1 WHERE id = ?1", [f.bot]).unwrap();
    const HASH: &str = "$2a$04$abcdefghijklmnopqrstuuKq8n2RkM1bXh0Zc3TtYw5LpJv7dEoGi";
    c.execute("UPDATE users SET encrypted_password = ?1, confirmed_at = '2026-01-01 00:00:00', wash_sale_enabled = 0", [HASH]).unwrap();
    let p = store::Paths::from_env(&|_| None, f.dir.path());
    let lock = lease::lock(&p, now()).unwrap();
    handover::take_over(&lock, &f.o, &seed::cipher(), "test", now()).unwrap();
    let clock = FixedClock(now() + chrono::Duration::hours(1));
    match handover::hand_back(&lock, &f.o, &FakeFactory::default(), &seed::cipher(), &clock).await {
        Err(EngineError::Ineligible(p)) => assert!(p.iter().any(|l| l.contains(&format!("bot {}: an Interactive Brokers bot", f.bot))), "{p:?}"),
        other => panic!("handed back with the bot: {:?}", other.map(|_| ())),
    }
    let app = common::web::app(f.dir.path(), "engine-test-secret", common::web::TestClock::starting(now()));
    let user = SessionData { user: Some((f.ibkr.user_id, HASH[..29].into())), ..Default::default() };
    let mut b = Browser { cookie: Some(session::seal(&app.keys.session, &user, app.now())), page: None };
    let page = b.get(&app, &format!("/bots/{}", f.bot)).await;
    assert!(page.status == 200 && page.body.contains("Trading on Interactive Brokers isn&#39;t supported yet"), "{} {:.2000}", page.status, page.body);
    let deleted = b.post(&app, &format!("/bots/{}/delete", f.bot), &[("_method", "delete")]).await;
    assert!(deleted.status < 400, "{} {:.800}", deleted.status, deleted.body);
    handover::hand_back(&lock, &f.o, &FakeFactory::default(), &seed::cipher(), &clock).await.unwrap();
    assert_eq!((available(c, f.ibkr.exchange_id), history(c, f.ibkr.exchange_id)), (1, (1, 1, 1)));
}
