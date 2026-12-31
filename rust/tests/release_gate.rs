//! The release gate (`store::RUST_ONLY_EXCHANGES`): an unreleased exchange has no row in `exchanges`, on a fresh install and
//! on every start, so no list, key route, job or API can reach it. Only a debug build's setting opens it. The debug builds'
//! test broker (`registry::TEST_BROKER`) stands for an unreleased one.
// The closed gate in every build is seeds.rs's.
#![cfg(debug_assertions)]
mod common;
use common::seed::{self, BotSpec, Seeded};
use common::web::{self, Browser, TestClock};
use deltabadger::engine::{handover, EngineError, FixedClock};
use deltabadger::venue::fake::FakeFactory;
use deltabadger::{lease, store};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::process::Command;

const BROKER: &str = "Exchanges::TestBroker";
const NAME: &str = "Test Broker";
const GATE: &str = "DELTABADGER_UNRELEASED_EXCHANGES";
const T: &str = "2026-09-01 10:00:00";
fn now() -> chrono::DateTime<chrono::Utc> { "2026-09-10T12:00:00Z".parse().unwrap() }
/// Each test is its own process (nextest), so the setting is this test's alone.
fn gate(open: bool) { if open { std::env::set_var(GATE, "1") } else { std::env::remove_var(GATE) } }
fn rows(c: &Connection) -> i64 { c.query_row("SELECT count(*) FROM exchanges WHERE type = ?1", [BROKER], |r| r.get(0)).unwrap() }

struct Install { dir: tempfile::TempDir, o: store::Opened, s: Seeded, lock: lease::EngineLock }
fn install() -> Install {
    let (dir, o, s) = common::install_alpaca();
    let lock = lease::lock(&store::Paths::from_env(&|_| None, dir.path()), now()).unwrap();
    Install { dir, o, s, lock }
}
impl Install {
    fn start(&self) -> Result<handover::Takeover, EngineError> { handover::take_over(&self.lock, &self.o, &seed::cipher(), "test", now()) }
    async fn hand_back(&self) -> Result<usize, EngineError> {
        handover::hand_back(&self.lock, &self.o, &FakeFactory::default(), &seed::cipher(), &FixedClock(now())).await
    }
    fn broker(&self) -> i64 { self.o.primary.query_row("SELECT id FROM exchanges WHERE type = ?1", [BROKER], |r| r.get(0)).unwrap() }
    fn key(&self) -> i64 {
        let e = |v: &str| seed::cipher().encrypt(v);
        self.o.primary.execute("INSERT INTO api_keys (user_id, exchange_id, key, secret, passphrase, status, key_type, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, 1, 0, ?6, ?6)",
                               params![self.s.user_id, self.broker(), e("BROKERKEY"), e("secret"), e("paper"), T]).unwrap();
        self.o.primary.last_insert_rowid()
    }
}

#[test]
fn a_fresh_install_seeds_released_exchanges_only() {
    let seeded = |open: bool| {
        let c = Connection::open_in_memory().unwrap();
        store::create_schema(&c).unwrap();
        store::seed(&c, &seed::cipher(), &|k| (open && k == GATE).then(|| "1".to_string()), now()).unwrap();
        (c.query_row("SELECT count(*) FROM exchanges", [], |r| r.get::<_, i64>(0)).unwrap(), rows(&c))
    };
    assert_eq!(seeded(false), (15, 0));
    assert_eq!(seeded(true), (16, 1), "the setting opens it for tests and demo runs");
}

/// Claim, handback when unused, claim again; a start with the gate closed removes the unused row with its market data.
#[tokio::test(flavor = "current_thread")]
async fn a_start_inserts_and_removes_the_row_with_the_gate() {
    let i = install();
    i.start().unwrap();
    assert_eq!(rows(&i.o.primary), 0, "closed");
    gate(true);
    i.start().unwrap();
    i.start().unwrap();
    assert_eq!(rows(&i.o.primary), 1, "open: once");
    i.o.primary.execute("UPDATE tickers SET exchange_id = ?1 WHERE id = ?2", [i.broker(), i.s.ticker_id]).unwrap();
    gate(false);
    i.start().unwrap();
    assert_eq!(rows(&i.o.primary), 0, "closed again: an unused row goes");
    assert_eq!(i.o.primary.query_row("SELECT count(*) FROM tickers", [], |r| r.get::<_, i64>(0)).unwrap(), 0, "with its market data");
    gate(true);
    i.start().unwrap();
    i.hand_back().await.unwrap();
    assert_eq!(rows(&i.o.primary), 0, "2.x is never handed a row it cannot load");
    i.start().unwrap();
    assert_eq!(rows(&i.o.primary), 1, "the next claim brings it back");
    // The handback checks and removes an unreleased row whatever the gate says.
    gate(false);
    i.hand_back().await.unwrap();
    assert_eq!(rows(&i.o.primary), 0);
}

/// Keys, bots or history on an unreleased exchange refuse the start, naming it, and nothing is written; the handback refuses too.
#[tokio::test(flavor = "current_thread")]
async fn a_used_unreleased_exchange_refuses_the_start_and_the_handback() {
    let i = install();
    gate(true);
    i.start().unwrap();
    let c = &i.o.primary;
    let on = Seeded { exchange_id: i.broker(), ..i.s };
    type Use<'a> = (&'a str, Box<dyn Fn() + 'a>);
    let uses: [Use; 3] = [
        ("api_keys", Box::new(|| { i.key(); })),
        ("bots", Box::new(|| { seed::insert_bot(c, &on, &BotSpec { status: 2, ..BotSpec::weekly(60.0, T) }); })),
        ("account_transactions", Box::new(|| {
            c.execute("INSERT INTO account_transactions (user_id, exchange_id, entry_type, base_currency, base_amount, transacted_at, created_at, updated_at) VALUES (?1, ?2, 0, 'BTC', 1, ?3, ?3, ?3)",
                      params![on.user_id, on.exchange_id, T]).unwrap();
        })),
    ];
    for (table, add) in uses {
        add();
        gate(false);
        let before = common::whole_database(c);
        match i.start() { Err(EngineError::HardStop(m)) => assert!(m.contains(NAME) && m.contains(table), "{table}: {m}"), Err(e) => panic!("{table}: {e:?}"), Ok(_) => panic!("{table}: started") }
        assert_eq!(common::whole_database(c), before, "{table}: nothing written");
        assert!(matches!(i.hand_back().await, Err(EngineError::Ineligible(lines)) if lines.iter().any(|l| l.contains(NAME))), "{table}");
        gate(true);
        i.start().unwrap_or_else(|e| panic!("{table}: with the gate open it starts: {e:?}"));
        for t in ["exchange_account_balances", "exchange_accounts", table] { c.execute(&format!("DELETE FROM {t} WHERE exchange_id = ?1"), [on.exchange_id]).unwrap(); }
    }
}

/// The hand-run commands open an install without a takeover: they make the same check first. A saved key's job is never
/// started (a started one records its outcome, whatever it is), so nothing is asked of the broker.
#[test]
fn a_command_that_skips_the_takeover_refuses_a_used_unreleased_exchange() {
    let i = install();
    gate(true);
    i.start().unwrap();
    let key = i.key();
    let Install { dir, o, lock, .. } = i;
    drop((o, lock));
    let run = |args: &[&str], open: bool| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_deltabadger"));
        c.args(args).env("STORAGE_DIR", dir.path()).env("SECRET_KEY_BASE", "engine-test-secret").env_remove("DATABASE_URL").env_remove(GATE);
        if open { c.env(GATE, "1"); }
        let out = c.output().unwrap();
        (out.status.code(), String::from_utf8_lossy(&out.stderr).to_string())
    };
    let jobs = || Connection::open(dir.path().join("production.sqlite3")).unwrap()
        .query_row("SELECT count(*) FROM app_configs WHERE key LIKE ?1", [format!("rust_job.%_sync:{key}")], |r| r.get::<_, i64>(0)).unwrap();
    let before = jobs();
    let key = key.to_string();
    for args in [vec!["sync", "balances", &key], vec!["sync", "ledger", &key], vec!["sync", "balances"], vec!["handback"], vec!["check"]] {
        let (code, said) = run(&args, false);
        assert!(code == Some(1) && said.contains(NAME), "{args:?}: {code:?} {said}");
        assert_eq!(jobs(), before, "{args:?}: no job ran");
    }
    // The control: with the gate open the job runs (and fails: a debug build has no adapter for the test broker).
    run(&["sync", "balances", &key], true);
    assert_eq!(jobs(), before + 1);
}

async fn api(app: &deltabadger::web::App, method: &str, path: &str, token: &str, body: Value) -> (u16, String) {
    use tower::ServiceExt;
    let request = axum::http::Request::builder().method(method).uri(path).header("host", "localhost:3000").header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json").header("accept", "application/json, text/event-stream").header("idempotency-key", uuid::Uuid::new_v4().to_string());
    let body = if body.is_null() { axum::body::Body::empty() } else { axum::body::Body::from(body.to_string()) };
    let response = deltabadger::web::router(app.clone()).oneshot(request.body(body).unwrap()).await.unwrap();
    (response.status().as_u16(), String::from_utf8_lossy(&axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap()).into_owned())
}

/// Every list, key route, job, REST and MCP answer, with the gate open (it is there) and closed (it is not).
#[tokio::test(flavor = "current_thread")]
async fn an_unreleased_exchange_is_on_no_list_route_job_or_api() {
    let i = install();
    let c = &i.o.primary;
    c.execute("UPDATE users SET encrypted_password=?1, confirmed_at='2026-01-01', wash_sale_enabled=0", [deltabadger::crypto::hash_password("Correct-horse-9").unwrap()]).unwrap();
    c.execute("INSERT INTO oauth_applications(name,uid,redirect_uri,confidential,scopes,created_at,updated_at) VALUES ('t','t','http://localhost/cb',0,'mcp api',?1,?1)", [T]).unwrap();
    let application = c.last_insert_rowid();
    for scope in ["mcp", "api"] {
        c.execute("INSERT INTO oauth_access_tokens(application_id,resource_owner_id,token,scopes,created_at,expires_in) VALUES (?1,?2,?3,?3,?4,86400000)", (application, i.s.user_id, scope, T)).unwrap();
    }
    c.execute("INSERT INTO connected_clients(user_id,oauth_application_id,mcp_tools,rest_tools,created_at,updated_at) VALUES (?1,?2,NULL,NULL,?3,?3)", (i.s.user_id, application, T)).unwrap();
    let tools: serde_json::Map<String, Value> = ["market_buy", "market_sell", "limit_buy", "limit_sell", "cancel_order"].iter().map(|n| (n.to_string(), json!(true))).collect();
    for open in [true, false] {
        gate(open);
        // Gone by the closed start (a key would refuse it).
        let id = if open { i.start().unwrap(); i.broker() } else { let id = i.broker(); c.execute("DELETE FROM api_keys WHERE exchange_id = ?1", [id]).unwrap(); i.start().unwrap(); id };
        c.execute("UPDATE users SET mcp_settings=?1,rest_settings=?1", [json!({"tool_permissions": tools}).to_string()]).unwrap();
        let app = web::app(i.dir.path(), "engine-test-secret", TestClock::at("2026-09-10T12:00:00Z"));
        let mut browser = Browser::default();
        browser.get(&app, "/login").await;
        assert_eq!(browser.post(&app, "/login", &[("user[email]", "o@example.com"), ("user[password]", "Correct-horse-9")]).await.status, 303);
        for path in ["/tracker/pick_exchange/new", "/bots/dca_single_assets/pick_exchange/new", "/bots/dca_multi_assets/pick_exchange/new", "/bots/signals/pick_exchange/new", "/rules/withdrawals/pick_exchange/new"] {
            let page = browser.get(&app, path).await;
            let tile = page.body.contains(&format!("value=\"{id}\""));
            // Only the tracker's list holds every available exchange; a wizard's shows those with a pair.
            if open && path.starts_with("/tracker") { assert!(page.status == 200 && tile, "{path}: {}", page.status); }
            if !open { assert!(!tile && !page.body.contains(NAME) && !page.body.contains("test_broker"), "{path}"); }
        }
        browser.get(&app, "/tracker/pick_exchange/new").await;
        let pick = browser.send(&app, "POST", "/tracker/pick_exchange", Some(&[("exchange_id", &id.to_string())]), web::Csrf::Header, &[]).await;
        assert_eq!(pick.status, if open { 302 } else { 404 }, "the key route's pick");
        let form = browser.get(&app, &format!("/tracker/add_api_key/new?exchange_id={id}&key_type=trading")).await;
        assert_eq!(form.body.contains(NAME), open, "the key form: {}", form.status);
        let (_, said) = api(&app, "POST", "/mcp", "mcp", json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}})).await;
        assert!(said.contains("Available exchanges") && said.contains(NAME) == open, "MCP: {said}");
        let order = json!({"type": "market_buy", "exchange_name": NAME, "base_asset": "BTC", "quote_asset": "USD", "amount": 10});
        let (status, said) = api(&app, "POST", "/api/v1/orders", "api", order).await;
        if !open { assert!(status == 404 && said.contains("exchange_not_found"), "REST: {status} {said}"); }
        else { assert!(!said.contains("exchange_not_found"), "REST: {status} {said}"); }
        if open { i.key(); }
        let jobs = deltabadger::sync::jobs::register(c, &deltabadger::venue::alpaca::LiveFactory::new(), std::rc::Rc::new(deltabadger::sync::balances::NoPrices)).unwrap();
        assert_eq!(jobs.len(), if open { 6 } else { 4 }, "the ledger and the balance job of its key");
    }
}

/// `run` and `serve` refuse before anything is written: no copy of an install that is not Rust's yet, no migration, no claim.
#[test]
fn a_start_command_refuses_before_it_writes() {
    let i = install();
    i.o.primary.execute("INSERT INTO exchanges (type, name, created_at, updated_at) VALUES (?1, ?2, ?3, ?3)", [BROKER, NAME, T]).unwrap();
    i.key();
    // As an earlier build left it: a migration of this build's still to apply.
    let last: String = i.o.primary.query_row("SELECT max(version) FROM rust_schema_migrations", [], |r| r.get(0)).unwrap();
    i.o.primary.execute("DELETE FROM rust_schema_migrations WHERE version = ?1", [&last]).unwrap();
    let Install { dir, o, lock, .. } = i;
    drop((o, lock));
    let state = || {
        let mut files: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|f| f.unwrap().file_name().into_string().unwrap()).filter(|f| !f.ends_with("-wal") && !f.ends_with("-shm")).collect();
        files.sort();
        (files, common::whole_database(&Connection::open(dir.path().join("production.sqlite3")).unwrap()))
    };
    let before = state();
    let out = Command::new(env!("CARGO_BIN_EXE_deltabadger")).arg("run").env("STORAGE_DIR", dir.path()).env("SECRET_KEY_BASE", "engine-test-secret")
        .env("IBKR_CATALOGUE_URL", "off").env("DELTABADGER_TEST_ABORT", "after-migrate").env_remove("DATABASE_URL").env_remove(GATE).output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.code() == Some(1) && said.contains(NAME), "{:?} {said}", out.status);
    assert_eq!(state(), before);
}
