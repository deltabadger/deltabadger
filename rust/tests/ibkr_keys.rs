//! IBKR keys on Rust (Ibkr plan I2): the key check with IBKR's activation wait, replayed against 2.x's recorded verdicts
//! (ibkr_key_verdicts.json); the immutable key binding and bot ownership (D-IBKR-ACCOUNT); the activation job; the
//! pending-activation guards; and the balance sync through `ibkr_conids`.
//!
//! The scripted IBKR answers beyond 2.x's recording (ledger and position pages, account lists) are provisional: no IBKR
//! session has been recorded yet (gate G1), so they are the shapes 2.x's parser expects, tagged `source: "provisional"`.
mod common;
use chrono::{DateTime, Utc};
use common::seed::{self, BotSpec};
use deltabadger::crypto::Cipher;
use deltabadger::engine::model::credential_version_by_id;
use deltabadger::engine::tick::{self, Attempts, TickOutcome};
use deltabadger::engine::FixedClock;
use deltabadger::jobs::{Cx, Db, Job, Outcome};
use deltabadger::venue::http::ScriptedTransport;
use deltabadger::venue::ibkr::{self, Error};
use deltabadger::venue::ibkr_account;
use deltabadger::venue::signers::ibkr::Material;
use deltabadger::web::settings::key_check::{self, IbkrVerdict};
use rusqlite::Connection;
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ACCOUNTS: &str = "/v1/api/iserver/accounts";
const LST: &str = "/v1/api/oauth/live_session_token";
const INIT: &str = "/v1/api/iserver/auth/ssodh/init";

fn fixture(name: &str) -> Value {
    serde_json::from_str(&std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)).unwrap()).unwrap()
}

/// 2.x's recorded verdicts.
fn verdicts() -> Value { fixture("ibkr_key_verdicts.json") }

fn material() -> Material {
    let k = fixture("ibkr_test_keys.json");
    let s = |n: &str| k[n].as_str().unwrap().to_string();
    Material { consumer_key: s("consumer_key"), access_token: s("access_token"), access_token_secret: s("access_token_secret"), signature_key: s("signature_key"),
               encryption_key: s("encryption_key"), dh_param: verdicts()["ibkr"]["dh_param"].as_str().unwrap().into(), realm: s("realm") }
}

/// The DH random 2.x's recording froze: the recorded LST answers validate under it. Every Session in this binary mints with it.
fn freeze_dh() { ibkr::fix_dh_random(Some(verdicts()["ibkr"]["dh_random"].as_str().unwrap().into())); }

/// One recorded case's answer as ScriptedTransport replays it.
fn reply(a: &Value) -> Value {
    if a["timeout"] == true { return json!({ "network": "post_send", "message": "Net::ReadTimeout" }) }
    if a["refused"] == true { return json!({ "network": "pre_send", "message": "Connection refused" }) }
    json!({ "status": a["status"], "body": a["body"], "content_type": a["content_type"] })
}

/// The recorded mint and brokerage-session answers (a healthy case's first two).
fn mint_and_init() -> (Value, Value) {
    let v = verdicts();
    let one = v["ibkr"]["cases"].as_array().unwrap().iter().find(|c| c["case"] == "one_account").unwrap().clone();
    (one["responses"][0].clone(), one["responses"][1].clone())
}

fn at(s: &str) -> DateTime<Utc> { s.parse().unwrap() }
const NOW: &str = "2026-10-24T12:00:00Z";

/// A login under a credential version of its own (a one-row api_keys table).
fn login() -> std::sync::Arc<ibkr::Login> {
    let c = Connection::open_in_memory().unwrap();
    c.execute_batch("CREATE TABLE api_keys(id INTEGER PRIMARY KEY,key TEXT,secret TEXT,passphrase TEXT,access_token TEXT,rsa_signature_key TEXT,rsa_encryption_key TEXT,dh_param TEXT,ibkr_realm TEXT,exchange_id INTEGER);CREATE TABLE exchanges(id INTEGER PRIMARY KEY,type TEXT);
                     INSERT INTO api_keys(id,key) VALUES(1,'replay');").unwrap();
    std::sync::Arc::new(ibkr::Login::new(material(), credential_version_by_id(&c, 1).unwrap().unwrap()).unwrap())
}

#[tokio::test(flavor = "current_thread")]
async fn ibkr_key_verdicts_replay_every_recorded_case() {
    freeze_dh();
    let recorded = verdicts();
    let mut replayed = 0;
    for case in recorded["ibkr"]["cases"].as_array().unwrap() {
        let name = case["case"].as_str().unwrap();
        let verdict = &case["verdict"];
        let theirs = match (verdict["kind"].as_str().unwrap(), &verdict["data"]) {
            ("success", Value::Bool(true)) => "correct",
            ("success", d) if d == "pending_activation" => "pending_activation",
            ("failure", _) => "failure",
            other => panic!("{name}: 2.x answered {other:?}"),
        };
        if name == "lock_busy" {
            // D-IBKR-LOCK-TIMEOUT: 2.x reads IbkrLock::Timeout (no status) as pending activation; here it is no verdict.
            assert_eq!(theirs, "pending_activation", "2.x no longer reads a busy login as pending activation: drop the divergence");
            assert!(matches!(key_check::ibkr_verdict(&Err(Error::LockTimeout)), IbkrVerdict::Failure(_)));
            replayed += 1;
            continue;
        }
        let mut script = serde_json::Map::new();
        for (r, a) in case["requests"].as_array().unwrap().iter().zip(case["responses"].as_array().unwrap()) {
            script.entry(format!("{} {}", r["method"].as_str().unwrap(), r["path"].as_str().unwrap())).or_insert_with(|| json!([])).as_array_mut().unwrap().push(reply(a));
        }
        let t = ScriptedTransport::from_script(&Value::Object(script));
        let clock = FixedClock(at(NOW));
        let ours = key_check::ibkr_check(&ibkr::Session::new(&t, login(), &clock)).await;
        // D-IBKR-ACCOUNT: several accounts are refused; an account that is no U…/DU…/DF… id (a pseudo account, a text
        // answer 2.x reads as one account) is no verdict.
        let expected = match name {
            "two_accounts" => IbkrVerdict::Incorrect(ibkr_account::MULTI_ACCOUNT),
            "pseudo_account" | "plain_text_200" => { assert_eq!(theirs, "correct", "{name}"); IbkrVerdict::Failure("IBKR named no account Deltabadger can read".into()) }
            _ => match theirs {
                "correct" => IbkrVerdict::Account(if name == "paper_account" { "DU1234567" } else { "U1234567" }.into()),
                "pending_activation" => IbkrVerdict::PendingActivation,
                _ => { assert!(matches!(ours, IbkrVerdict::Failure(_)), "{name}: {ours:?}, 2.x a failure"); ours.clone() }
            },
        };
        assert_eq!(ours, expected, "{name}");
        let sent: Vec<String> = t.requests().iter().map(|r| format!("{} {}", r.method, r.path)).collect();
        let v2: Vec<String> = case["requests"].as_array().unwrap().iter().map(|r| format!("{} {}", r["method"].as_str().unwrap(), r["path"].as_str().unwrap())).collect();
        assert_eq!(sent, v2, "{name}: the request sequence");
        if let Some(init) = t.requests().iter().find(|r| r.path == INIT) { assert_eq!(init.body, Some(json!({ "publish": true, "compete": true }))); }
        replayed += 1;
    }
    assert_eq!(replayed, 24, "a recorded IBKR case was added or dropped");
}

/// An installed instance whose seeded venue is IBKR and whose seeded key is an IBKR key of `status`.
struct Fx { _dir: tempfile::TempDir, c: Connection, cipher: Cipher, s: seed::Seeded, path: std::path::PathBuf }
impl Fx {
    fn new(status: i64) -> Self {
        let (dir, o, s) = common::install();
        let cipher = seed::cipher();
        let c = o.primary;
        c.execute("UPDATE exchanges SET type = 'Exchanges::Ibkr', name = 'Interactive Brokers' WHERE id = ?1", [s.exchange_id]).unwrap();
        let fx = Self { path: dir.path().join("production.sqlite3"), _dir: dir, c, cipher, s };
        fx.set_key(fx.s.api_key_id, status);
        fx
    }
    fn set_key(&self, id: i64, status: i64) { self.set_key_with(&self.cipher, id, status) }
    fn set_key_with(&self, cipher: &Cipher, id: i64, status: i64) {
        let m = material();
        let e = |v: &str| cipher.encrypt(v);
        self.c.execute("UPDATE api_keys SET key=?1, secret=?2, access_token=?3, rsa_signature_key=?4, rsa_encryption_key=?5, dh_param=?6, ibkr_realm=?7, status=?8, updated_at='2026-10-01 00:00:00' WHERE id=?9",
                       rusqlite::params![e(&m.consumer_key), e(&m.access_token_secret), e(&m.access_token), e(&m.signature_key), e(&m.encryption_key), e(&m.dh_param), m.realm, status, id]).unwrap();
    }
    fn cx<'a>(&self, clock: &'a FixedClock) -> Cx<'a> { Cx { db: Db::new(Connection::open(&self.path).unwrap(), self.cipher.clone()), clock, wakers: Default::default() } }
    fn key(&self) -> (i64, String) { self.c.query_row("SELECT status, updated_at FROM api_keys WHERE id = ?1", [self.s.api_key_id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap() }
    fn bindings(&self) -> Vec<(i64, String, String)> {
        let mut s = self.c.prepare("SELECT api_key_id, account_ref, account_id_enc FROM ibkr_bindings ORDER BY api_key_id").unwrap();
        s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(Result::unwrap).collect()
    }
    fn fenced(&self, key: i64) -> bool {
        self.c.query_row(&format!("SELECT {} FROM api_keys k WHERE k.id = ?1", deltabadger::identity::fenced_sql(&self.c, "k").unwrap()), [key], |r| r.get(0)).unwrap()
    }
    fn bound_account(&self, key: i64) -> Option<String> { ibkr_account::binding(&self.c, key).unwrap().and_then(|b| b.account_id(&self.cipher)) }
}

/// IBKR at a local server: the recorded mint and brokerage session, then `accounts`.
async fn ibkr_server(accounts: Value) -> MockServer {
    let server = MockServer::start().await;
    let (mint, init) = mint_and_init();
    let answer = |a: &Value| ResponseTemplate::new(a["status"].as_u64().unwrap() as u16).set_body_raw(a["body"].as_str().unwrap().as_bytes().to_vec(), "application/json");
    Mock::given(method("POST")).and(path(LST)).respond_with(answer(&mint)).mount(&server).await;
    Mock::given(method("POST")).and(path(INIT)).respond_with(answer(&init)).mount(&server).await;
    Mock::given(method("GET")).and(path(ACCOUNTS)).respond_with(ResponseTemplate::new(200).set_body_json(accounts)).mount(&server).await;
    server
}

#[derive(Clone)]
struct Local(String);
impl deltabadger::sync::jobs::Connect for Local {
    type T = deltabadger::venue::http::ReqwestTransport;
    fn connect(&self, c: &deltabadger::crypto::Credentials) -> deltabadger::venue::alpaca::AlpacaVenue<Self::T> {
        deltabadger::venue::alpaca::AlpacaVenue::new(deltabadger::venue::http::ReqwestTransport::new(deltabadger::venue::http::client(), c.key.clone(), c.secret.clone()),
                                                     deltabadger::venue::alpaca::Urls { trading: self.0.clone(), data: self.0.clone() })
    }
    fn key_check_egress(&self, _: &str, _: Option<String>) -> Result<(String, reqwest::Client), String> { Ok((self.0.clone(), reqwest::Client::builder().no_proxy().build().unwrap())) }
}

async fn validate(fx: &Fx, server: &MockServer) -> Outcome {
    let clock = FixedClock(at(NOW));
    deltabadger::sync::jobs::Validator { venues: Local(server.uri()), key_id: fx.s.api_key_id }.run(fx.cx(&clock), vec![]).await
}

#[tokio::test(flavor = "current_thread")]
async fn the_first_correct_check_binds_the_key_and_a_later_account_is_refused_with_nothing_written() {
    freeze_dh();
    let fx = Fx::new(0);
    // Account A.
    let a = ibkr_server(json!({ "accounts": ["U1234567"], "selectedAccount": "U1234567", "source": "provisional" })).await;
    assert_eq!(validate(&fx, &a).await, Outcome::Done);
    assert_eq!(fx.key().0, 1);
    let bound = fx.bindings();
    assert_eq!(bound.len(), 1);
    assert_eq!(fx.bound_account(fx.s.api_key_id).as_deref(), Some("U1234567"));
    assert_eq!(bound[0].1.len(), 16, "account_ref is an HMAC prefix");
    assert!(!bound[0].1.contains("1234567") && !bound[0].2.contains("1234567"), "the id is stored encrypted only");
    // The same account again: nothing moves.
    assert_eq!(validate(&fx, &a).await, Outcome::Done);
    assert_eq!(fx.bindings(), bound);
    // The login now names account B: refused (incorrect), the binding as it was. Checked through a fresh connection (a
    // restart keeps the binding: it is a row, not memory).
    let b = ibkr_server(json!({ "accounts": ["U7654321"], "source": "provisional" })).await;
    let restarted = Fx { c: Connection::open(&fx.path).unwrap(), ..fx };
    assert!(matches!(validate(&restarted, &b).await, Outcome::Failed(_) | Outcome::Done));
    // #710 7b D-IBKR-FENCE: another account fences the key (its status as it was); nothing of the binding moves.
    assert_eq!(restarted.key().0, 1, "the status stays");
    assert!(restarted.fenced(restarted.s.api_key_id), "the key reads another account: fenced");
    assert_eq!(restarted.bindings(), bound, "and nothing of the binding moves");
    // The login opens A again: the fence lifts.
    assert_eq!(validate(&restarted, &a).await, Outcome::Done);
    assert!(!restarted.fenced(restarted.s.api_key_id));
    // The binding is never updated, whatever writes.
    assert!(restarted.c.execute("UPDATE ibkr_bindings SET account_ref = 'x'", []).is_err());
}

#[tokio::test(flavor = "current_thread")]
async fn a_login_with_several_accounts_is_refused_and_binds_nothing() {
    freeze_dh();
    let fx = Fx::new(0);
    let server = ibkr_server(json!({ "accounts": ["U1234567", "U7654321"], "selectedAccount": "U1234567", "source": "provisional" })).await;
    validate(&fx, &server).await;
    assert_eq!(fx.key().0, 2);
    assert!(fx.bindings().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn a_passive_recheck_of_a_waiting_key_keeps_its_activation_clock() {
    freeze_dh();
    let fx = Fx::new(3);
    let before = fx.key();
    let server = ibkr_server(json!({ "accounts": [], "source": "provisional" })).await;
    assert_eq!(validate(&fx, &server).await, Outcome::Done);
    assert_eq!(fx.key(), before, "ApiKey#update_status!: still pending, updated_at untouched");
    // A pending_validation key that turns out to wait for activation moves (status changed, Active Record's touch).
    fx.c.execute("UPDATE api_keys SET status = 0", []).unwrap();
    validate(&fx, &server).await;
    let after = fx.key();
    assert_eq!(after.0, 3);
    assert_ne!(after.1, before.1);
}

#[tokio::test(flavor = "current_thread")]
async fn the_activation_job_marks_an_activated_key_correct_and_writes_nothing_else() {
    use deltabadger::sync::jobs::{IbkrActivation, IBKR_ACTIVATION};
    freeze_dh();
    let fx = Fx::new(3);
    let job = |uri: String| IbkrActivation { venues: Local(uri) };
    assert_eq!(job(String::new()).spec().name, IBKR_ACTIVATION);
    assert_eq!(job(String::new()).spec().schedule, Some(deltabadger::jobs::schedule::Schedule::EveryHours { every: 6, minute: 17 }));
    let clock = FixedClock(at(NOW));
    // Still waiting: nothing written.
    let waiting = ibkr_server(json!({ "accounts": [], "source": "provisional" })).await;
    let before = fx.key();
    assert_eq!(job(waiting.uri()).run(fx.cx(&clock), vec![]).await, Outcome::Done);
    assert_eq!(fx.key(), before);
    // IBKR down: logged, nothing written.
    let down = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(500)).mount(&down).await;
    job(down.uri()).run(fx.cx(&clock), vec![]).await;
    assert_eq!(fx.key(), before);
    // Activated: correct, bound.
    let active = ibkr_server(json!({ "accounts": ["U1234567"], "source": "provisional" })).await;
    assert_eq!(job(active.uri()).run(fx.cx(&clock), vec![]).await, Outcome::Done);
    assert_eq!(fx.key().0, 1);
    assert_eq!(fx.bound_account(fx.s.api_key_id).as_deref(), Some("U1234567"));
    // No pending key: nothing to do.
    assert_eq!(job(active.uri()).run(fx.cx(&clock), vec![]).await, Outcome::NothingNew);
}

#[test]
fn a_bot_belongs_to_one_account_and_a_reconnect_to_another_account_refuses_it() {
    let fx = Fx::new(1);
    let now = at(NOW);
    let old_bot = seed::insert_bot(&fx.c, &fx.s, &BotSpec::weekly(60.0, "2026-09-01 10:00:00"));
    // Not bound yet: the bot cannot start, and belongs to nothing.
    assert!(ibkr_account::check_bot_account(&fx.c, &fx.cipher, old_bot).unwrap().is_err());
    ibkr_account::assign_bot_account(&fx.c, old_bot, now).unwrap();
    assert_eq!(fx.c.query_row("SELECT count(*) FROM ibkr_bot_accounts", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    // Bound to A: the bot belongs to A from its first start.
    ibkr_account::bind(&fx.c, &fx.cipher, fx.s.api_key_id, "U1234567", now).unwrap().unwrap();
    assert_eq!(ibkr_account::check_bot_account(&fx.c, &fx.cipher, old_bot).unwrap(), Ok(()));
    ibkr_account::assign_bot_account(&fx.c, old_bot, now).unwrap();
    assert_eq!(ibkr_account::bot_account(&fx.c, &fx.cipher, old_bot).unwrap(), Ok("U1234567".into()), "reads and cancels go to the bound account");
    let a_ref = ibkr_account::binding(&fx.c, fx.s.api_key_id).unwrap().unwrap().account_ref;
    // Delete A (its binding goes) and connect B with the same holdings: a fresh binding, another namespace.
    ibkr_account::forget(&fx.c, fx.s.api_key_id).unwrap();
    fx.c.execute("DELETE FROM api_keys WHERE id = ?1", [fx.s.api_key_id]).unwrap();
    fx.c.execute("INSERT INTO api_keys (user_id, exchange_id, key_type, status, created_at, updated_at) VALUES (?1, ?2, 0, 1, '2026-10-01', '2026-10-01')",
                 [fx.s.user_id, fx.s.exchange_id]).unwrap();
    let b_key = fx.c.last_insert_rowid();
    fx.set_key(b_key, 1);
    // #710 7b rule 8: a scheduled first bind of B is refused here (account 1 holds A's bot); a save routes it (`bind_routed`).
    assert!(ibkr_account::bind(&fx.c, &fx.cipher, b_key, "U7654321", now).unwrap().is_err());
    ibkr_account::bind_routed(&fx.c, &fx.cipher, b_key, "U7654321", now).unwrap().unwrap();
    let b_ref = ibkr_account::binding(&fx.c, b_key).unwrap().unwrap().account_ref;
    assert_ne!(a_ref, b_ref, "a fresh namespace for B");
    // The old bot is refused; its ownership never changes.
    let refused = ibkr_account::check_bot_account(&fx.c, &fx.cipher, old_bot).unwrap().unwrap_err();
    assert!(refused.starts_with("This bot belongs to IBKR account U1234567"), "{refused}");
    assert_eq!(ibkr_account::bot_account(&fx.c, &fx.cipher, old_bot).unwrap(), Err(refused.clone()), "no read or cancel for the old bot");
    ibkr_account::assign_bot_account(&fx.c, old_bot, now).unwrap();
    assert_eq!(fx.c.query_row("SELECT account_ref FROM ibkr_bot_accounts WHERE bot_id = ?1", [old_bot], |r| r.get::<_, String>(0)).unwrap(), a_ref);
    assert!(fx.c.execute("UPDATE ibkr_bot_accounts SET account_ref = ?1", [&b_ref]).is_err(), "never updated");
    // A new bot on B belongs to B and may start.
    let new_bot = seed::insert_bot(&fx.c, &fx.s, &BotSpec::weekly(60.0, "2026-09-01 10:00:00"));
    ibkr_account::assign_bot_account(&fx.c, new_bot, now).unwrap();
    assert_eq!(ibkr_account::check_bot_account(&fx.c, &fx.cipher, new_bot).unwrap(), Ok(()));
    // A bot on another venue is never asked about.
    fx.c.execute("UPDATE exchanges SET type = 'Exchanges::Kraken'", []).unwrap();
    assert_eq!(ibkr_account::check_bot_account(&fx.c, &fx.cipher, old_bot).unwrap(), Ok(()));
}

#[tokio::test(flavor = "current_thread")]
async fn a_tick_on_a_key_awaiting_activation_reaches_no_venue_and_writes_nothing() {
    let (_d, o, s) = common::install();
    let id = seed::insert_bot(&o.primary, &s, &BotSpec::weekly(60.0, "2026-09-01 10:00:00"));
    o.primary.execute("UPDATE api_keys SET status = 3", []).unwrap();
    let v = deltabadger::venue::fake::FakeVenue::new().ticker("XXBTZEUR", "49990.1", "50000.0", "49995.0").balance_body("ZEUR", "100000", "0");
    let clock = FixedClock(at("2026-09-01T10:00:00.5Z"));
    let outcome = tick::tick(&o.primary, &v, id, &clock, &mut Attempts::default()).await.unwrap();
    assert!(matches!(outcome, TickOutcome::Stale { source: "api_key_pending_activation", .. }), "{outcome:?}");
    assert_eq!(v.calls("/0/public/Ticker") + v.calls("/0/private/BalanceEx") + v.sent().len(), 0);
    let transient: String = o.primary.query_row("SELECT transient_data FROM bots WHERE id = ?1", [id], |r| r.get(0)).unwrap();
    assert!(!transient.contains("last_action_job_at"), "the checkpoint is not claimed");
    // Activated: the bot trades.
    o.primary.execute("UPDATE api_keys SET status = 1", []).unwrap();
    let v = v.next_add(deltabadger::venue::fake::AddOutcome::Accept("OTX-1".into()));
    assert!(matches!(tick::tick(&o.primary, &v, id, &clock, &mut Attempts::default()).await.unwrap(), TickOutcome::Done { placed: true }));
}

#[tokio::test(flavor = "current_thread")]
async fn a_rebalance_on_a_key_awaiting_activation_is_not_resumable() {
    let (_d, o, s) = common::install();
    let id = seed::insert_bot(&o.primary, &s, &BotSpec::weekly(60.0, "2026-09-01 10:00:00").with("rebalance_enabled", json!(true)));
    o.primary.execute("UPDATE api_keys SET status = 3", []).unwrap();
    let v = deltabadger::venue::fake::FakeVenue::new();
    let clock = FixedClock(at("2026-09-01T10:00:00Z"));
    let prices = tick::PriceCache::default();
    let cx = tick::TickContext { credential_version: None, prices: &prices, process_start: at("2026-09-01T00:00:00Z"), stopping: &|| false, below_minimum: &|_, _| {}, claimed: &|_| {} };
    let outcome = deltabadger::engine::rebalance::run(&o.primary, &v, id, &clock, &cx).await.unwrap();
    assert!(matches!(outcome, deltabadger::engine::rebalance::Outcome::Skipped("not_resumable")), "{outcome:?}");
    assert_eq!(v.sent().len(), 0);
}

/// Adds AAPL (conid 265598) and IBM (conid 8314) as the IBKR venue's stocks, and USD cash; EUR cash is the seed's.
fn ibkr_catalogue(fx: &Fx) -> (i64, i64, i64, i64) {
    let c = &fx.c;
    let asset = |ext: &str, symbol: &str, category: &str| {
        c.execute("INSERT INTO assets (external_id, symbol, name, category, created_at, updated_at) VALUES (?1, ?2, ?2, ?3, '2026-01-01', '2026-01-01')", [ext, symbol, category]).unwrap();
        c.last_insert_rowid()
    };
    let (aapl, ibm, usd) = (asset("AAPL.US", "AAPL", "Stock"), asset("IBM.US", "IBM", "Stock"), asset("usd", "USD", "Currency"));
    let eur: i64 = c.query_row("SELECT id FROM assets WHERE external_id = 'EUR.FOREX'", [], |r| r.get(0)).unwrap();
    for id in [aapl, ibm, usd, eur] {
        c.execute("INSERT INTO exchange_assets (exchange_id, asset_id, created_at, updated_at) SELECT ?1, ?2, '2026-01-01', '2026-01-01' WHERE NOT EXISTS (SELECT 1 FROM exchange_assets WHERE exchange_id = ?1 AND asset_id = ?2)",
                  [fx.s.exchange_id, id]).unwrap();
    }
    for (conid, id) in [(265598, aapl), (8314, ibm)] { c.execute("INSERT INTO ibkr_conids (conid, asset_id, created_at) VALUES (?1, ?2, '2026-01-01')", [conid, id]).unwrap(); }
    (aapl, ibm, usd, eur)
}

async fn sync_balances_raw(fx: &Fx, t: ScriptedTransport) -> Result<Result<deltabadger::sync::balances::Summary, deltabadger::sync::Failure>, deltabadger::sync::SyncError> {
    let db = Db::new(Connection::open(&fx.path).unwrap(), fx.cipher.clone());
    let credentials = deltabadger::sync::credentials(&fx.c, &fx.cipher, fx.s.api_key_id).unwrap();
    let version = credential_version_by_id(&fx.c, fx.s.api_key_id).unwrap().unwrap();
    let login = ibkr::login(&version, credentials.ibkr.as_deref().unwrap()).unwrap();
    deltabadger::sync::balances::sync_ibkr(&db, t, login, &deltabadger::sync::balances::NoPrices, fx.s.api_key_id, &credentials, &FixedClock(at(NOW))).await
}
async fn sync_balances(fx: &Fx, t: ScriptedTransport) -> Result<deltabadger::sync::balances::Summary, deltabadger::sync::Failure> {
    let db = Db::new(Connection::open(&fx.path).unwrap(), fx.cipher.clone());
    let credentials = deltabadger::sync::credentials(&fx.c, &fx.cipher, fx.s.api_key_id).unwrap();
    let version = credential_version_by_id(&fx.c, fx.s.api_key_id).unwrap().unwrap();
    let login = ibkr::login(&version, credentials.ibkr.as_deref().unwrap()).unwrap();
    deltabadger::sync::balances::sync_ibkr(&db, t, login, &deltabadger::sync::balances::NoPrices, fx.s.api_key_id, &credentials, &FixedClock(at(NOW))).await.unwrap()
}

fn scripted(accounts: Value, pages: &[Value]) -> ScriptedTransport {
    let (mint, init) = mint_and_init();
    let t = ScriptedTransport::default();
    t.reply_typed(&format!("POST {LST}"), 200, "application/json", mint["body"].as_str().unwrap());
    t.reply_typed(&format!("POST {INIT}"), 200, "application/json", init["body"].as_str().unwrap());
    t.reply(&format!("GET {ACCOUNTS}"), 200, accounts);
    t.reply("GET /v1/api/portfolio/U1234567/ledger", 200, json!({
        "USD": { "cashbalance": 100.5, "currency": "USD" }, "EUR": { "cashbalance": 20, "currency": "EUR" },
        "GBP": { "cashbalance": 7, "currency": "GBP" }, "BASE": { "cashbalance": 999, "currency": "BASE" }, "source": "provisional" }));
    for (i, page) in pages.iter().enumerate() { t.reply(&format!("GET /v1/api/portfolio/U1234567/positions/{i}"), 200, page.clone()); }
    t
}

#[tokio::test(flavor = "current_thread")]
async fn balances_map_every_position_page_by_conid_and_cash_by_currency() {
    freeze_dh();
    let fx = Fx::new(1);
    let (aapl, ibm, usd, eur) = ibkr_catalogue(&fx);
    ibkr_account::bind(&fx.c, &fx.cipher, fx.s.api_key_id, "U1234567", at(NOW)).unwrap().unwrap();
    let pages = [json!([{ "conid": 265598, "position": 10.0, "ticker": "AAPL", "source": "provisional" }, { "conid": 999, "position": 3.0, "ticker": "IBM" }]),
                 json!([{ "conid": "8314", "position": 2.0, "ticker": "IBM" }]), json!([])];
    let t = scripted(json!({ "accounts": ["U1234567"] }), &pages);
    sync_balances(&fx, t.clone()).await.unwrap();
    let mut s = fx.c.prepare("SELECT asset_id, free, locked FROM exchange_account_balances WHERE exchange_id = ?1 ORDER BY asset_id").unwrap();
    let rows: Vec<(i64, f64, f64)> = s.query_map([fx.s.exchange_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(Result::unwrap).collect();
    let mut expected = vec![(aapl, 10.0, 0.0), (ibm, 2.0, 0.0), (usd, 100.5, 0.0), (eur, 20.0, 0.0)];
    expected.sort_by_key(|r| r.0);
    // The unknown conid 999 is never matched by its symbol (IBM); GBP has no asset; BASE is the account's total.
    assert_eq!(rows, expected);
    assert!(t.requests().iter().any(|r| r.path.ends_with("/positions/2")), "every page, until an empty one");
}

#[tokio::test(flavor = "current_thread")]
async fn balances_of_a_login_that_names_another_account_fail_with_nothing_written() {
    freeze_dh();
    let fx = Fx::new(1);
    ibkr_catalogue(&fx);
    ibkr_account::bind(&fx.c, &fx.cipher, fx.s.api_key_id, "U1234567", at(NOW)).unwrap().unwrap();
    let t = scripted(json!({ "accounts": ["U7654321"] }), &[json!([])]);
    // r6: the read fences the key under its lock, so the run's own commits are refused as any fenced key's are (no
    // failure text is published for a key that reads another account).
    let failed = sync_balances_raw(&fx, t.clone()).await;
    assert!(!matches!(failed, Ok(Ok(_))), "nothing published");
    assert_eq!(fx.c.query_row("SELECT count(*) FROM exchange_account_balances", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    assert!(!t.requests().iter().any(|r| r.path.contains("/portfolio/")), "the other account is never read");
    assert_eq!(fx.key().0, 1, "IBKR names no invalid-key words: the key stays");
    // #710 7b rule 7: the balance job's own accounts read is the first to see U7654321: it fences the key at once.
    assert!(fx.fenced(fx.s.api_key_id), "fenced by the balance job's read");
}

#[tokio::test(flavor = "current_thread")]
async fn mcp_get_exchange_balances_reads_the_bound_ibkr_account() {
    use deltabadger::web::mcp::{reads, tools::Called};
    freeze_dh();
    let fx = Fx::new(1);
    ibkr_catalogue(&fx);
    let server = ibkr_server(json!({ "accounts": ["U1234567"], "source": "provisional" })).await;
    Mock::given(method("GET")).and(path("/v1/api/portfolio/U1234567/ledger"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "USD": { "cashbalance": 100.5 }, "BASE": { "cashbalance": 999 } }))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v1/api/portfolio/U1234567/positions/0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{ "conid": 265598, "position": 10.0, "source": "provisional" }]))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v1/api/portfolio/U1234567/positions/1")).respond_with(ResponseTemplate::new(200).set_body_json(json!([]))).mount(&server).await;
    let app = common::web::app(fx._dir.path(), common::web::SECRET, common::web::TestClock::at(NOW))
        .with_venue_key_url(ibkr::IBKR, &server.uri()).unwrap();
    fx.set_key_with(&app.cipher, fx.s.api_key_id, 1);
    let args = json!({ "exchange_name": "Interactive Brokers" });
    // Not bound yet: no account to read.
    let unbound = reads::plan(&fx.c, &app, fx.s.user_id, "get_exchange_balances", &args).unwrap();
    assert!(matches!(&unbound, Called::Done(v) if v.to_string().contains("has not named its account yet")));
    ibkr_account::bind(&fx.c, &app.cipher, fx.s.api_key_id, "U1234567", at(NOW)).unwrap().unwrap();
    let Called::Fetch(fetch) = reads::plan(&fx.c, &app, fx.s.user_id, "get_exchange_balances", &args).unwrap() else { panic!("a venue read") };
    let answer = reads::finish(&fx.c, reads::fetch(&app, fetch).await).unwrap().to_string();
    assert!(answer.contains("Interactive Brokers Balances") && answer.contains("AAPL: 10") && answer.contains("USD: 100.5"), "{answer}");
    assert!(!answer.contains("999"), "BASE is the account's total, not a balance: {answer}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_correct_key_without_a_binding_is_checked_and_bound_by_its_first_sync() {
    freeze_dh();
    let fx = Fx::new(1);
    let (aapl, ..) = ibkr_catalogue(&fx);
    // A key 2.x left correct: no binding. The sync checks it once (the binding check), then reads.
    assert!(fx.bindings().is_empty());
    let t = scripted(json!({ "accounts": ["U1234567"] }), &[json!([{ "conid": 265598, "position": 4.0, "source": "provisional" }]), json!([])]);
    sync_balances(&fx, t).await.unwrap();
    assert_eq!(fx.bound_account(fx.s.api_key_id).as_deref(), Some("U1234567"));
    assert_eq!(fx.key().0, 1);
    assert_eq!(fx.c.query_row("SELECT free FROM exchange_account_balances WHERE asset_id = ?1", [aapl], |r| r.get::<_, f64>(0)).unwrap(), 4.0);
}

#[tokio::test(flavor = "current_thread")]
async fn an_unbound_correct_key_that_cannot_bind_is_marked_as_the_check_marks_it_and_nothing_else_is_written() {
    freeze_dh();
    let fx = Fx::new(1);
    ibkr_catalogue(&fx);
    let t = scripted(json!({ "accounts": ["U1234567", "U7654321"] }), &[json!([])]);
    let failed = sync_balances(&fx, t.clone()).await.unwrap_err();
    assert!(failed.error.contains("more than one account"), "{}", failed.error);
    assert_eq!(fx.key().0, 2, "several accounts: incorrect, as the key check marks it");
    assert!(fx.bindings().is_empty());
    assert_eq!(fx.c.query_row("SELECT count(*) FROM exchange_account_balances", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    assert_eq!(fx.c.query_row("SELECT last_sync_error FROM api_keys WHERE id = ?1", [fx.s.api_key_id], |r| r.get::<_, Option<String>>(0)).unwrap(), None);
    assert!(!t.requests().iter().any(|r| r.path.contains("/portfolio/")), "no account is read");
}

#[test]
fn unbound_correct_ibkr_keys_are_validated_at_start() {
    let fx = Fx::new(1);
    assert_eq!(deltabadger::sync::jobs::unbound_ibkr_keys(&fx.c).unwrap(), [fx.s.api_key_id]);
    ibkr_account::bind(&fx.c, &fx.cipher, fx.s.api_key_id, "U1234567", at(NOW)).unwrap().unwrap();
    assert!(deltabadger::sync::jobs::unbound_ibkr_keys(&fx.c).unwrap().is_empty());
    // The validation a wake asks for is the key check that binds.
    let factory = deltabadger::sync::jobs::register(&fx.c, &Local(String::new()), std::rc::Rc::new(deltabadger::sync::balances::NoPrices)).unwrap();
    let spawned = factory.iter().find_map(|j| j.spawn(deltabadger::sync::jobs::API_KEY_VALIDATOR, Some("1"))).expect("the scope factory spawns the validator");
    assert_eq!(spawned.spec().name, deltabadger::sync::jobs::API_KEY_VALIDATOR);
}

#[tokio::test(flavor = "current_thread")]
async fn an_activated_key_wakes_its_balance_sync() {
    use deltabadger::sync::jobs::{IbkrActivation, BALANCE_SYNC};
    freeze_dh();
    let fx = Fx::new(3);
    let clock = FixedClock(at(NOW));
    let active = ibkr_server(json!({ "accounts": ["U1234567"], "source": "provisional" })).await;
    let cx = fx.cx(&clock);
    let wakers = cx.wakers.clone();
    assert_eq!(IbkrActivation { venues: Local(active.uri()) }.run(cx, vec![]).await, Outcome::Done);
    assert!(wakers.pending().iter().any(|(job, scope)| job == BALANCE_SYNC && scope.as_deref() == Some(&fx.s.api_key_id.to_string())),
            "the scope factory registers the key's balance sync without a restart");
}

#[tokio::test(flavor = "current_thread")]
async fn negative_balances_are_live_answers_but_never_stored() {
    use deltabadger::web::mcp::{reads, tools::Called};
    freeze_dh();
    let fx = Fx::new(1);
    let (aapl, ..) = ibkr_catalogue(&fx);
    // A short position and a margin loan (provisional shapes).
    let ledger = json!({ "USD": { "cashbalance": -50.25 }, "EUR": { "cashbalance": 0 }, "source": "provisional" });
    let positions = json!([{ "conid": 265598, "position": -3.0, "source": "provisional" }, { "conid": 8314, "position": 2.0 }]);
    let server = ibkr_server(json!({ "accounts": ["U1234567"] })).await;
    Mock::given(method("GET")).and(path("/v1/api/portfolio/U1234567/ledger")).respond_with(ResponseTemplate::new(200).set_body_json(ledger.clone())).mount(&server).await;
    Mock::given(method("GET")).and(path("/v1/api/portfolio/U1234567/positions/0")).respond_with(ResponseTemplate::new(200).set_body_json(positions.clone())).mount(&server).await;
    Mock::given(method("GET")).and(path("/v1/api/portfolio/U1234567/positions/1")).respond_with(ResponseTemplate::new(200).set_body_json(json!([]))).mount(&server).await;
    let app = common::web::app(fx._dir.path(), common::web::SECRET, common::web::TestClock::at(NOW)).with_venue_key_url(ibkr::IBKR, &server.uri()).unwrap();
    fx.set_key_with(&app.cipher, fx.s.api_key_id, 1);
    ibkr_account::bind(&fx.c, &app.cipher, fx.s.api_key_id, "U1234567", at(NOW)).unwrap().unwrap();
    let Called::Fetch(fetch) = reads::plan(&fx.c, &app, fx.s.user_id, "get_exchange_balances", &json!({ "exchange_name": "Interactive Brokers" })).unwrap() else { panic!() };
    let answer = reads::finish(&fx.c, reads::fetch(&app, fetch).await).unwrap().to_string();
    // BotApi::Exchanges::Balances#build_balances drops only zero balances.
    assert!(answer.contains("AAPL: -3") && answer.contains("USD: -50.25") && answer.contains("IBM: 2") && !answer.contains("EUR"), "{answer}");
    // The persisted sync keeps holdings only.
    fx.set_key(fx.s.api_key_id, 1);
    let t = ScriptedTransport::default();
    let (mint, init) = mint_and_init();
    t.reply_typed(&format!("POST {LST}"), 200, "application/json", mint["body"].as_str().unwrap());
    t.reply_typed(&format!("POST {INIT}"), 200, "application/json", init["body"].as_str().unwrap());
    t.reply(&format!("GET {ACCOUNTS}"), 200, json!({ "accounts": ["U1234567"] }));
    t.reply("GET /v1/api/portfolio/U1234567/ledger", 200, ledger);
    t.reply("GET /v1/api/portfolio/U1234567/positions/0", 200, positions);
    t.reply("GET /v1/api/portfolio/U1234567/positions/1", 200, json!([]));
    fx.c.execute("DELETE FROM ibkr_bindings", []).unwrap();
    ibkr_account::bind(&fx.c, &fx.cipher, fx.s.api_key_id, "U1234567", at(NOW)).unwrap().unwrap();
    sync_balances(&fx, t).await.unwrap();
    let stored: Vec<i64> = fx.c.prepare("SELECT asset_id FROM exchange_account_balances").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    assert!(!stored.contains(&aapl) && stored.len() == 1, "{stored:?}");
}

/// D-IBKR-INCONCLUSIVE: a check with no verdict (IBKR down, a timeout) never moves an IBKR key's status. 2.x's
/// update_status! writes pending_validation, which takes a correct key out of every sync and of the startup validation
/// for good (nothing schedules that validator again).
#[tokio::test(flavor = "current_thread")]
async fn an_inconclusive_startup_validation_keeps_a_correct_unbound_key_correct_until_a_verdict_binds_it() {
    freeze_dh();
    let fx = Fx::new(1);
    let before = fx.key();
    let down = MockServer::start().await;
    let (mint, init) = mint_and_init();
    let answer = |a: &Value| ResponseTemplate::new(a["status"].as_u64().unwrap() as u16).set_body_raw(a["body"].as_str().unwrap().as_bytes().to_vec(), "application/json");
    Mock::given(method("POST")).and(path(LST)).respond_with(answer(&mint)).mount(&down).await;
    Mock::given(method("POST")).and(path(INIT)).respond_with(answer(&init)).mount(&down).await;
    Mock::given(method("GET")).and(path(ACCOUNTS)).respond_with(ResponseTemplate::new(503)).mount(&down).await;
    validate(&fx, &down).await;
    assert_eq!(fx.key(), before, "a 503 writes nothing: still correct");
    // A restart: still listed for the startup validation; the next one binds it.
    let restarted = Fx { c: Connection::open(&fx.path).unwrap(), ..fx };
    assert_eq!(deltabadger::sync::jobs::unbound_ibkr_keys(&restarted.c).unwrap(), [restarted.s.api_key_id]);
    let up = ibkr_server(json!({ "accounts": ["U1234567"], "source": "provisional" })).await;
    assert_eq!(validate(&restarted, &up).await, Outcome::Done);
    assert_eq!(restarted.key().0, 1);
    assert_eq!(restarted.bound_account(restarted.s.api_key_id).as_deref(), Some("U1234567"));
    assert!(deltabadger::sync::jobs::unbound_ibkr_keys(&restarted.c).unwrap().is_empty());
}

/// #710 7b rule 6 (was 7a §9.5's `retain`): a bind establishes the exchange account's IBKR identity, and Disconnect keeps
/// it while the account holds anything (here its bot); a scheduled first bind whose login names another IBKR account is
/// refused (rule 8: B's balances never land on A), the same account binds again.
#[test]
fn a_reconnect_naming_another_ibkr_account_than_the_disconnected_one_is_refused() {
    let fx = Fx::new(1);
    let (c, cipher, now) = (&fx.c, &fx.cipher, at("2026-10-01T00:00:00Z"));
    let account = deltabadger::identity::Account::of_key(c, fx.s.api_key_id).unwrap().unwrap().ensure(c, now).unwrap();
    assert_eq!(ibkr_account::bind(c, cipher, fx.s.api_key_id, "U1111111", now).unwrap(), Ok(()));
    seed::insert_bot(c, &fx.s, &BotSpec::weekly(60.0, "2026-09-01 10:00:00"));
    // Disconnect: the key, its membership and its binding go; the account keeps its fingerprint (its bot names it).
    c.execute("DELETE FROM api_keys WHERE id = ?1", [fx.s.api_key_id]).unwrap();
    deltabadger::identity::forget(c, fx.s.api_key_id, &account, now).unwrap();
    ibkr_account::forget(c, fx.s.api_key_id).unwrap();
    assert!(c.query_row("SELECT fingerprint IS NOT NULL FROM exchange_accounts WHERE id = ?1", [account.id.unwrap()], |r| r.get::<_, bool>(0)).unwrap());
    c.execute("INSERT INTO api_keys (user_id, exchange_id, key, secret, status, key_type, created_at, updated_at) VALUES (?1, ?2, 'k', 's', 1, 0, 'now', 'now')",
              [fx.s.user_id, fx.s.exchange_id]).unwrap();
    let fresh = c.last_insert_rowid();
    fx.set_key(fresh, 1);
    assert_eq!(ibkr_account::bind(c, cipher, fresh, "U2222222", now).unwrap(), Err(ibkr_account::OTHER_ACCOUNT.into()), "another IBKR account is refused");
    assert!(fx.bindings().iter().all(|(k, _, _)| *k != fresh), "nothing bound");
    assert_eq!(ibkr_account::bind(c, cipher, fresh, "U1111111", now).unwrap(), Ok(()));
}

/// #710 7b rule 14 (D-BALANCE-SET-ATOMIC), IBKR: a set of 101 conids whose last row cannot be written (the set's second
/// `BATCH`) leaves the previous complete set, `balances_synced_at` and the completion as they were.
#[tokio::test(flavor = "current_thread")]
async fn s7b_ibkr_balance_set_publishes_atomically() {
    freeze_dh();
    let fx = Fx::new(1);
    let (aapl, ..) = ibkr_catalogue(&fx);
    ibkr_account::bind(&fx.c, &fx.cipher, fx.s.api_key_id, "U1234567", at(NOW)).unwrap().unwrap();
    sync_balances(&fx, scripted(json!({ "accounts": ["U1234567"] }), &[json!([{ "conid": 265598, "position": 4.0 }]), json!([])])).await.unwrap();
    let state = || -> (Vec<(i64, f64)>, Option<String>, Vec<String>) {
        let o = Connection::open(&fx.path).unwrap();
        let rows: Vec<(i64, f64)> = o.prepare("SELECT asset_id, free FROM exchange_account_balances ORDER BY asset_id").unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect();
        let synced: Option<String> = o.query_row("SELECT balances_synced_at FROM api_keys WHERE id = ?1", [fx.s.api_key_id], |r| r.get(0)).unwrap();
        let configs: Vec<String> = o.prepare("SELECT key || '=' || value FROM app_configs WHERE key LIKE '%balance_origin%' OR key LIKE 'rust_sync.read_at:%' ORDER BY key").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        (rows, synced, configs)
    };
    let before = state();
    assert!(before.0.contains(&(aapl, 4.0)) && before.1.is_some() && !before.2.is_empty(), "{before:?}");
    let mut rows = vec![];
    let mut last = 0;
    for n in 0..101 {
        fx.c.execute("INSERT INTO assets (external_id, symbol, name, category, created_at, updated_at) VALUES (?1, ?1, ?1, 'Stock', '2026-01-01', '2026-01-01')", [format!("AT{n}.US")]).unwrap();
        last = fx.c.last_insert_rowid();
        fx.c.execute("INSERT INTO exchange_assets (exchange_id, asset_id, created_at, updated_at) VALUES (?1, ?2, '2026-01-01', '2026-01-01')", [fx.s.exchange_id, last]).unwrap();
        fx.c.execute("INSERT INTO ibkr_conids (conid, asset_id, created_at) VALUES (?1, ?2, '2026-01-01')", [700_000 + n, last]).unwrap();
        rows.push(json!({ "conid": 700_000 + n, "position": 1.0 }));
    }
    fx.c.execute_batch(&format!("CREATE TRIGGER injected BEFORE INSERT ON exchange_account_balances WHEN NEW.asset_id = {last} BEGIN SELECT RAISE(ABORT,'injected'); END;")).unwrap();
    let db = Db::new(Connection::open(&fx.path).unwrap(), fx.cipher.clone());
    let credentials = deltabadger::sync::credentials(&fx.c, &fx.cipher, fx.s.api_key_id).unwrap();
    let version = credential_version_by_id(&fx.c, fx.s.api_key_id).unwrap().unwrap();
    let login = ibkr::login(&version, credentials.ibkr.as_deref().unwrap()).unwrap();
    let t = scripted(json!({ "accounts": ["U1234567"] }), &[Value::Array(rows), json!([])]);
    let failed = deltabadger::sync::balances::sync_ibkr(&db, t, login, &deltabadger::sync::balances::NoPrices, fx.s.api_key_id, &credentials, &FixedClock(at("2026-10-24T13:00:00Z"))).await;
    assert!(format!("{failed:?}").contains("injected"), "the trigger fired: {failed:?}");
    assert_eq!(state(), before, "the previous complete set, its clock and its completion survive");
}

/// #710 7b rule 14 (D-IBKR-ACCOUNT-ROWS): `/iserver/accounts` lists U1, but a later positions page carries `acctId` U2 (or
/// the ledger `acctcode` U2): the read is rejected whole, the previous set kept, nothing published.
#[tokio::test(flavor = "current_thread")]
async fn s7b_ibkr_foreign_account_row_rejects_the_read() {
    freeze_dh();
    let fx = Fx::new(1);
    let (aapl, ..) = ibkr_catalogue(&fx);
    ibkr_account::bind(&fx.c, &fx.cipher, fx.s.api_key_id, "U1234567", at(NOW)).unwrap().unwrap();
    sync_balances(&fx, scripted(json!({ "accounts": ["U1234567"] }), &[json!([{ "conid": 265598, "position": 4.0, "acctId": "U1234567" }]), json!([])])).await.unwrap();
    let held = || -> Vec<(i64, f64)> { fx.c.prepare("SELECT asset_id, free FROM exchange_account_balances ORDER BY asset_id").unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect() };
    let before = held();
    assert!(before.contains(&(aapl, 4.0)), "a row naming the bound account is booked: {before:?}");
    // A later page names U2.
    let failed = sync_balances(&fx, scripted(json!({ "accounts": ["U1234567"] }),
        &[json!([{ "conid": 265598, "position": 9.0, "acctId": "U1234567" }]), json!([{ "conid": 8314, "position": 5.0, "acctId": "U7654321" }]), json!([])])).await.unwrap_err();
    assert!(failed.error.contains("names another account"), "{}", failed.error);
    assert_eq!(held(), before, "the previous set stays");
    // The ledger's cash row names U2.
    let t = ScriptedTransport::default();
    let (mint, init) = mint_and_init();
    t.reply_typed(&format!("POST {LST}"), 200, "application/json", mint["body"].as_str().unwrap());
    t.reply_typed(&format!("POST {INIT}"), 200, "application/json", init["body"].as_str().unwrap());
    t.reply(&format!("GET {ACCOUNTS}"), 200, json!({ "accounts": ["U1234567"] }));
    t.reply("GET /v1/api/portfolio/U1234567/ledger", 200, json!({ "USD": { "cashbalance": 1.0, "acctcode": "U7654321" } }));
    t.reply("GET /v1/api/portfolio/U1234567/positions/0", 200, json!([]));
    assert!(sync_balances(&fx, t).await.unwrap_err().error.contains("names another account"));
    assert_eq!(held(), before);
    assert_eq!(fx.key().0, 1, "nothing is fenced or condemned from these fields");
}

/// #710 7b rule 9 (D-IBKR-FENCE): a key whose latest read names another account places nothing, whatever the intent; the
/// read that fenced it is a recorded observation, the binding unchanged.
#[test]
fn s7b_ibkr_fenced_binding_refuses_every_fresh_placement() {
    use deltabadger::identity::{AccountId, Observed};
    let fx = Fx::new(1);
    let now = at(NOW);
    deltabadger::identity::ensure_account(&fx.c, fx.s.user_id, fx.s.exchange_id, now).unwrap();
    ibkr_account::bind(&fx.c, &fx.cipher, fx.s.api_key_id, "U1234567", now).unwrap().unwrap();
    let bot = seed::insert_bot(&fx.c, &fx.s, &BotSpec::weekly(60.0, "2026-09-01 10:00:00"));
    let account_ref = ibkr_account::binding(&fx.c, fx.s.api_key_id).unwrap().unwrap().account_ref;
    assert_eq!(ibkr_account::placement_refusal(&fx.c, bot, &account_ref).unwrap(), None);
    let credentials = deltabadger::sync::credentials(&fx.c, &fx.cipher, fx.s.api_key_id).unwrap();
    let version = credential_version_by_id(&fx.c, fx.s.api_key_id).unwrap().unwrap();
    deltabadger::identity::record(&fx.c, &fx.cipher, fx.s.api_key_id, &credentials, &version, &Observed::Read(AccountId::ibkr("U7654321").unwrap()), now).unwrap();
    assert!(fx.fenced(fx.s.api_key_id));
    assert_eq!(ibkr_account::placement_refusal(&fx.c, bot, &account_ref).unwrap().as_deref(), Some(ibkr_account::FENCED));
    assert_eq!(fx.bound_account(fx.s.api_key_id).as_deref(), Some("U1234567"), "the binding never moves");
}

/// #710 7b §2, the backfill: a 7a bound key whose account has no fingerprint gives it its one bound id, proven; a 7a
/// retained fingerprint (no binding) is kept, proven and is evidence; both idempotent.
#[test]
fn s7b_ibkr_backfill_retained_u1_no_evidence() {
    let fx = Fx::new(1);
    let now = at(NOW);
    let first = deltabadger::identity::ensure_account(&fx.c, fx.s.user_id, fx.s.exchange_id, now).unwrap();
    // A 7a binding: no account fingerprint (7a never established IBKR's).
    let fingerprint = deltabadger::identity::key(&fx.c, &fx.cipher, now).unwrap().fingerprint_text(ibkr::IBKR, "U1234567");
    fx.c.execute("INSERT INTO ibkr_bindings (api_key_id, account_ref, account_fingerprint, account_id_enc, bound_at) VALUES (?1, ?2, ?3, ?4, '2026-10-01 00:00:00')",
                 rusqlite::params![fx.s.api_key_id, &fingerprint[..16], fingerprint, fx.cipher.encrypt("U1234567")]).unwrap();
    let state = || -> (Option<String>, bool, Vec<String>) {
        (fx.c.query_row("SELECT fingerprint FROM exchange_accounts WHERE id = ?1", [first], |r| r.get(0)).unwrap(),
         deltabadger::identity::proven(&fx.c, first).unwrap(), ibkr_account::evidence(&fx.c, first).unwrap())
    };
    fx.c.execute("DELETE FROM account_fingerprint_proofs", []).unwrap();
    ibkr_account::backfill(&fx.c, &fx.cipher, now).unwrap();
    let filled = state();
    assert_eq!(filled, (Some(fingerprint.clone()), true, vec![fingerprint.clone()]));
    ibkr_account::backfill(&fx.c, &fx.cipher, now).unwrap();
    assert_eq!(state(), filled, "idempotent");
    // A retained fingerprint with no binding left: kept, proven, evidence.
    fx.c.execute("DELETE FROM ibkr_bindings", []).unwrap();
    fx.c.execute("DELETE FROM ibkr_account_evidence", []).unwrap();
    fx.c.execute("DELETE FROM account_fingerprint_proofs", []).unwrap();
    ibkr_account::backfill(&fx.c, &fx.cipher, now).unwrap();
    assert_eq!(state(), filled);
}

/// #710 7b rule 6 (r6): a key-only account 1 with U1 evidence, disconnected, forgets its identity entirely: a later U2
/// connection routes there and asks nothing.
#[test]
fn s7b_ibkr_upgrade_disconnect_then_u2_asks_nothing() {
    use deltabadger::identity::{AccountId, Reading, Route};
    let fx = Fx::new(1);
    let now = at(NOW);
    fx.c.execute("DELETE FROM bots", []).unwrap();
    let first = deltabadger::identity::ensure_account(&fx.c, fx.s.user_id, fx.s.exchange_id, now).unwrap();
    ibkr_account::bind(&fx.c, &fx.cipher, fx.s.api_key_id, "U1234567", now).unwrap().unwrap();
    ibkr_account::backfill(&fx.c, &fx.cipher, now).unwrap();
    assert!(!ibkr_account::evidence(&fx.c, first).unwrap().is_empty());
    let material = deltabadger::sync::credentials(&fx.c, &fx.cipher, fx.s.api_key_id).unwrap();
    let account = deltabadger::identity::Account::by_id(&fx.c, first).unwrap().unwrap();
    fx.c.execute("DELETE FROM api_keys WHERE id = ?1", [fx.s.api_key_id]).unwrap();
    deltabadger::identity::forget(&fx.c, fx.s.api_key_id, &account, now).unwrap();
    ibkr_account::forget(&fx.c, fx.s.api_key_id).unwrap();
    assert!(ibkr_account::evidence(&fx.c, first).unwrap().is_empty(), "the emptied number 1's evidence goes");
    assert!(!deltabadger::identity::proven(&fx.c, first).unwrap() || fx.c.query_row("SELECT fingerprint IS NULL FROM exchange_accounts WHERE id = ?1", [first], |r| r.get::<_, bool>(0)).unwrap());
    let u2 = AccountId::ibkr("U7654321").unwrap();
    let route = deltabadger::identity::route_key(&fx.c, &fx.cipher, fx.s.user_id, fx.s.exchange_id, ibkr::IBKR, 0, None, &Reading::Read(&u2), &material, None, now).unwrap();
    assert_eq!(route, Route::To(first), "the lone empty account takes U2: no question");
}

/// #710 7b rule 16: a reset with only a pending IBKR connection destroys IBKR credentials (`--confirm-ibkr`).
#[test]
fn s7b_reset_with_only_a_registration_needs_confirm_ibkr() {
    let fx = Fx::new(1);
    fx.c.execute("DELETE FROM api_keys", []).unwrap();
    assert!(!deltabadger::rotation::holds_ibkr(&fx.c).unwrap());
    fx.c.execute("INSERT INTO ibkr_registrations (user_id, exchange_id, revision, rsa_signature_key, rsa_encryption_key, dh_param, status, created_at, updated_at)
                  VALUES (?1, ?2, 1, 'a', 'b', 'c', 0, 'now', 'now')", [fx.s.user_id, fx.s.exchange_id]).unwrap();
    assert!(deltabadger::rotation::holds_ibkr(&fx.c).unwrap());
    let summary = deltabadger::rotation::clear(&fx.c, at(NOW)).unwrap();
    assert!(summary.ibkr_credentials_destroyed);
    assert_eq!(fx.c.query_row("SELECT count(*) FROM ibkr_registrations", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
}

/// #710 7b rule 12 (D-IBKR-FENCE): every IBKR session hold is gated after the lock on a fresh read: a key fenced meanwhile
/// (its latest read names another account) sends nothing on the figures' market-data read, the balance job's read or a
/// REST/MCP balance read; once the login opens its account again, they send.
#[tokio::test(flavor = "current_thread")]
async fn s7b_ibkr_post_lock_gate_on_every_path() {
    use deltabadger::identity::{AccountId, Observed};
    use deltabadger::venue::http::HttpRequest;
    freeze_dh();
    let fx = Fx::new(1);
    ibkr_catalogue(&fx);
    let now = at(NOW);
    deltabadger::identity::ensure_account(&fx.c, fx.s.user_id, fx.s.exchange_id, now).unwrap();
    ibkr_account::bind(&fx.c, &fx.cipher, fx.s.api_key_id, "U1234567", now).unwrap().unwrap();
    let credentials = deltabadger::sync::credentials(&fx.c, &fx.cipher, fx.s.api_key_id).unwrap();
    let version = credential_version_by_id(&fx.c, fx.s.api_key_id).unwrap().unwrap();
    let observe = |id: &str| deltabadger::identity::record(&fx.c, &fx.cipher, fx.s.api_key_id, &credentials, &version, &Observed::Read(AccountId::ibkr(id).unwrap()), now).unwrap();
    observe("U7654321");
    assert!(fx.fenced(fx.s.api_key_id));
    let login = ibkr::login(&version, credentials.ibkr.as_deref().unwrap()).unwrap();
    // Market data (the figures' hold).
    let t = scripted(json!({ "accounts": ["U1234567"] }), &[json!([])]);
    let clock = FixedClock(now);
    let session = ibkr::Session::new(&t, login.clone(), &clock).with_gate(Some(fx.reads()), &version);
    let r = HttpRequest { method: "GET", base: ibkr::URL.into(), path: ibkr::SNAPSHOT_PATH.into(), query: vec![("conids", "265598".into())], body: None, not_after: None };
    assert!(matches!(ibkr::read(&session, &r).await, Err(deltabadger::venue::http::TransportError::NotSent(_))));
    // The balance job's and REST/MCP's read.
    assert!(deltabadger::sync::balances::ibkr_read_gated(&t, login.clone(), &clock, "U1234567", "", Some(fx.reads()), &version).await.unwrap_err().contains("nothing was sent"));
    assert!(!matches!(sync_balances_raw(&fx, t.clone()).await, Ok(Ok(_))));
    assert!(t.requests().is_empty(), "nothing sent while fenced: {:?}", t.requests().iter().map(|r| r.path.clone()).collect::<Vec<_>>());
    // The login opens U1234567 again (a check recorded it): the holds send.
    observe("U1234567");
    assert!(!fx.fenced(fx.s.api_key_id));
    assert!(deltabadger::sync::balances::ibkr_read_gated(&t, login, &clock, "U1234567", "", Some(fx.reads()), &version).await.is_ok());
    assert!(!t.requests().is_empty());
}

/// #710 7b (D-IBKR-TAKEOVER-ASKS): after a 2.x window every proven IBKR account may hold history of an unknown account
/// (the sentinel) and its keys are read again before they are trusted (fenced). A U2 save then meets account 1 as a
/// holder that cannot take it (asked, never offered); a bind reading U1 clears the sentinel, and that read lifts the fence.
#[test]
fn s7b_ibkr_takeover_history_asks_before_adding() {
    use deltabadger::identity::{AccountId, Observed};
    let fx = Fx::new(1);
    let now = at(NOW);
    let first = deltabadger::identity::ensure_account(&fx.c, fx.s.user_id, fx.s.exchange_id, now).unwrap();
    ibkr_account::bind(&fx.c, &fx.cipher, fx.s.api_key_id, "U1234567", now).unwrap().unwrap();
    ibkr_account::after_v2(&fx.c).unwrap();
    assert!(ibkr_account::takeover_held(&fx.c, first).unwrap());
    assert!(fx.fenced(fx.s.api_key_id), "read again before it is trusted");
    let seen = deltabadger::identity::import_evidence(&fx.c, &fx.cipher, fx.s.user_id, fx.s.exchange_id, None, &AccountId::ibkr("U7654321").unwrap(), now).unwrap();
    assert_eq!((seen.holders.clone(), seen.takeover, seen.fixed.clone()), (vec![first], true, vec![first]), "asked; account 1 never offered");
    ibkr_account::bind(&fx.c, &fx.cipher, fx.s.api_key_id, "U1234567", now).unwrap().unwrap();
    assert!(!ibkr_account::takeover_held(&fx.c, first).unwrap(), "a U1 bind clears the sentinel");
    let credentials = deltabadger::sync::credentials(&fx.c, &fx.cipher, fx.s.api_key_id).unwrap();
    let version = credential_version_by_id(&fx.c, fx.s.api_key_id).unwrap().unwrap();
    deltabadger::identity::record(&fx.c, &fx.cipher, fx.s.api_key_id, &credentials, &version, &Observed::Read(AccountId::ibkr("U1234567").unwrap()), now).unwrap();
    assert!(!fx.fenced(fx.s.api_key_id));
    let seen = deltabadger::identity::import_evidence(&fx.c, &fx.cipher, fx.s.user_id, fx.s.exchange_id, None, &AccountId::ibkr("U7654321").unwrap(), now).unwrap();
    assert!(seen.holders.is_empty() && !seen.takeover, "a U2 save asks nothing now");
}

/// #710 7b rule 13: a matching read leaves the account's reader generation alone, so consecutive scheduled syncs of the
/// same reader both publish; a fence moves the reader (the generation bumps) and the fenced key publishes nothing.
#[tokio::test(flavor = "current_thread")]
async fn s7b_ibkr_same_reader_syncs_keep_their_generation() {
    freeze_dh();
    let fx = Fx::new(1);
    let (aapl, ..) = ibkr_catalogue(&fx);
    let first = deltabadger::identity::ensure_account(&fx.c, fx.s.user_id, fx.s.exchange_id, at(NOW)).unwrap();
    ibkr_account::bind(&fx.c, &fx.cipher, fx.s.api_key_id, "U1234567", at(NOW)).unwrap().unwrap();
    let generation = || deltabadger::sync::reader_generation(&fx.c, first).unwrap();
    let held = || -> f64 { fx.c.query_row("SELECT free FROM exchange_account_balances WHERE asset_id = ?1", [aapl], |r| r.get(0)).unwrap() };
    let g = generation();
    for qty in [4.0, 6.0] {
        sync_balances(&fx, scripted(json!({ "accounts": ["U1234567"] }), &[json!([{ "conid": 265598, "position": qty }]), json!([])])).await.unwrap();
        assert_eq!((held(), generation()), (qty, g), "each sync publishes, the generation as it was");
    }
    assert!(!matches!(sync_balances_raw(&fx, scripted(json!({ "accounts": ["U7654321"] }), &[json!([])])).await, Ok(Ok(_))));
    assert!(fx.fenced(fx.s.api_key_id));
    assert!(generation() > g, "the fence moved the reader");
    assert_eq!(held(), 6.0, "nothing published by the fenced run");
}

// ---- #710 7b §2: the per-login read sequence --------------------------------------------------------------------------

impl Fx {
    fn credentials(&self) -> deltabadger::crypto::Credentials { deltabadger::sync::credentials(&self.c, &self.cipher, self.s.api_key_id).unwrap() }
    fn version(&self) -> deltabadger::engine::model::CredentialVersion { credential_version_by_id(&self.c, self.s.api_key_id).unwrap().unwrap() }
    /// The key's login reads (its database and digest).
    fn reads(&self) -> ibkr_account::Reads { ibkr_account::reads(&self.c, &self.cipher, &self.credentials()).expect("a file database with an identity key") }
    /// (seq, committed_seq) of the key's login, None without a row.
    fn login_reads(&self) -> Option<(i64, i64)> {
        use rusqlite::OptionalExtension;
        self.c.query_row("SELECT seq, committed_seq FROM ibkr_login_reads WHERE login_digest = ?1", [self.reads().digest], |r| Ok((r.get(0)?, r.get(1)?))).optional().unwrap()
    }
    /// The figures' market-data read (a hold with no accounts read of its own) through the key's gated session over `t`.
    async fn snapshot(&self, t: &ScriptedTransport) -> Result<deltabadger::venue::http::HttpResponse, deltabadger::venue::http::TransportError> {
        use deltabadger::venue::http::HttpRequest;
        let (credentials, version) = (self.credentials(), self.version());
        let login = ibkr::login(&version, credentials.ibkr.as_deref().unwrap()).unwrap();
        let clock = FixedClock(at(NOW));
        let session = ibkr::Session::new(t, login, &clock).with_gate(Some(self.reads()), &version);
        let r = HttpRequest { method: "GET", base: ibkr::URL.into(), path: ibkr::SNAPSHOT_PATH.into(), query: vec![("conids", "265598".into())], body: None, not_after: None };
        ibkr::read(&session, &r).await
    }
    /// A bound key on account 1 (the 7a shape: no login reads yet).
    fn bound(&self) {
        deltabadger::identity::ensure_account(&self.c, self.s.user_id, self.s.exchange_id, at(NOW)).unwrap();
        ibkr_account::bind(&self.c, &self.cipher, self.s.api_key_id, "U1234567", at(NOW)).unwrap().unwrap();
    }
}
fn market() -> ScriptedTransport {
    let t = scripted(json!({ "accounts": ["U1234567"] }), &[json!([])]);
    for _ in 0..4 { t.reply("GET /v1/api/iserver/marketdata/snapshot", 200, json!([{ "conid": 265598, "31": "190.5" }])); }
    t
}
fn snapshots(t: &ScriptedTransport) -> usize { t.requests().iter().filter(|r| r.path.ends_with("/snapshot")).count() }

/// r6 rule 12(b) and 13: a key bound before 7b (no login reads row) sends no market data until a read of its own login
/// names its account; the first balance job is one (its in-lock accounts read commits the match), with no user action.
#[tokio::test(flavor = "current_thread")]
async fn s7b_ibkr_7a_upgrade_bound_key_recovers_without_user_action() {
    freeze_dh();
    let fx = Fx::new(1);
    ibkr_catalogue(&fx);
    fx.bound();
    assert_eq!(fx.login_reads(), None, "a 7a key: no login reads yet");
    let t = market();
    assert!(matches!(fx.snapshot(&t).await, Err(deltabadger::venue::http::TransportError::NotSent(_))), "check first");
    assert_eq!(snapshots(&t), 0, "nothing sent");
    sync_balances(&fx, scripted(json!({ "accounts": ["U1234567"] }), &[json!([])])).await.unwrap();
    assert_eq!(fx.login_reads(), Some((1, 1)), "the balance job's own read, committed in its lock");
    assert!(fx.snapshot(&t).await.is_ok());
    assert_eq!(snapshots(&t), 1);
}

/// r6: a read numbered and never acted on (a crash right after `take_seq`, or an inconclusive answer) sends nothing on a
/// hold without an accounts read; the scheduled check reads the login again and recovers. A 503 leaves it due.
#[tokio::test(flavor = "current_thread")]
async fn s7b_ibkr_crash_after_take_seq_recovers() {
    use deltabadger::sync::jobs::IbkrActivation;
    freeze_dh();
    let fx = Fx::new(1);
    ibkr_catalogue(&fx);
    fx.bound();
    sync_balances(&fx, scripted(json!({ "accounts": ["U1234567"] }), &[json!([])])).await.unwrap();
    let clock = FixedClock(at(NOW));
    let ok = ibkr_server(json!({ "accounts": ["U1234567"] })).await;
    assert_eq!(IbkrActivation { venues: Local(ok.uri()) }.run(fx.cx(&clock), vec![]).await, Outcome::NothingNew, "a settled login is not checked");
    ibkr_account::take_seq(&fx.c, &fx.reads().digest).unwrap();
    let t = market();
    assert!(fx.snapshot(&t).await.is_err() && snapshots(&t) == 0, "an unfinished read: check first");
    assert_eq!(IbkrActivation { venues: Local(ok.uri()) }.run(fx.cx(&clock), vec![]).await, Outcome::Done);
    assert_eq!(fx.login_reads(), Some((3, 3)));
    assert!(fx.snapshot(&t).await.is_ok());
}

#[tokio::test(flavor = "current_thread")]
async fn s7b_ibkr_inconclusive_read_is_rechecked() {
    use deltabadger::sync::jobs::IbkrActivation;
    freeze_dh();
    let fx = Fx::new(1);
    ibkr_catalogue(&fx);
    fx.bound();
    let clock = FixedClock(at(NOW));
    let down = MockServer::start().await;
    let (mint, init) = mint_and_init();
    let answer = |a: &Value| ResponseTemplate::new(a["status"].as_u64().unwrap() as u16).set_body_raw(a["body"].as_str().unwrap().as_bytes().to_vec(), "application/json");
    Mock::given(method("POST")).and(path(LST)).respond_with(answer(&mint)).mount(&down).await;
    Mock::given(method("POST")).and(path(INIT)).respond_with(answer(&init)).mount(&down).await;
    Mock::given(method("GET")).and(path(ACCOUNTS)).respond_with(ResponseTemplate::new(503)).mount(&down).await;
    IbkrActivation { venues: Local(down.uri()) }.run(fx.cx(&clock), vec![]).await;
    let after_503 = fx.login_reads().expect("the 503's read was numbered");
    assert!(after_503.1 < after_503.0, "never acted on: {after_503:?}");
    let t = market();
    assert!(fx.snapshot(&t).await.is_err() && snapshots(&t) == 0);
    let ok = ibkr_server(json!({ "accounts": ["U1234567"] })).await;
    assert_eq!(IbkrActivation { venues: Local(ok.uri()) }.run(fx.cx(&clock), vec![]).await, Outcome::Done, "still due: checked again");
    assert!(fx.snapshot(&t).await.is_ok());
}

/// §2: two checks of one login (each key check has a login of its own) are numbered in the order they read IBKR, the
/// second waiting for the first; the newest verdict is the one acted on, and the older one, arriving later, writes nothing.
#[tokio::test(flavor = "current_thread")]
async fn s7b_ibkr_reversed_lock_order_newest_read_wins() {
    freeze_dh();
    let fx = Fx::new(1);
    fx.bound();
    let server = MockServer::start().await;
    let (mint, init) = mint_and_init();
    let answer = |a: &Value| ResponseTemplate::new(a["status"].as_u64().unwrap() as u16).set_body_raw(a["body"].as_str().unwrap().as_bytes().to_vec(), "application/json");
    Mock::given(method("POST")).and(path(LST)).respond_with(answer(&mint)).mount(&server).await;
    Mock::given(method("POST")).and(path(INIT)).respond_with(answer(&init)).mount(&server).await;
    Mock::given(method("GET")).and(path(ACCOUNTS)).respond_with(ResponseTemplate::new(200).set_body_json(json!({ "accounts": ["U1234567"] })).set_delay(std::time::Duration::from_millis(300))).mount(&server).await;
    let reads = fx.reads();
    let session_of = |login: std::sync::Arc<ibkr::Login>| {
        let t = deltabadger::venue::http::ReqwestTransport::ibkr(reqwest::Client::builder().no_proxy().build().unwrap(), login.clone());
        (t, login)
    };
    let (ta, la) = session_of(login());
    let (tb, lb) = session_of(login());
    let clock = FixedClock(at(NOW));
    let sa = ibkr::Session::new(&ta, la, &clock).with_base(&server.uri()).with_reads(Some(reads.clone()));
    let sb = ibkr::Session::new(&tb, lb, &clock).with_base(&server.uri()).with_reads(Some(reads.clone()));
    let (a, b) = tokio::join!(key_check::ibkr_check_taken(&sa), async { tokio::time::sleep(std::time::Duration::from_millis(50)).await; key_check::ibkr_check_taken(&sb).await });
    assert_eq!((a.0.clone(), b.0.clone()), (IbkrVerdict::Account("U1234567".into()), IbkrVerdict::Account("U1234567".into())));
    let (a, b) = (a.1.unwrap(), b.1.unwrap());
    assert_eq!((a.seq, b.seq, b.prev), (1, 2, 1), "numbered in the order they read");
    let fp = deltabadger::identity::key(&fx.c, &fx.cipher, at(NOW)).unwrap().fingerprint_text(ibkr::IBKR, "U1234567");
    assert!(ibkr_account::commit_seq(&fx.c, &reads.digest, b.seq, Some(&fp)).unwrap(), "the newest verdict is acted on");
    assert!(!ibkr_account::verdict_current(&fx.c, &Some((reads.digest.clone(), a))).unwrap());
    assert!(!ibkr_account::commit_seq(&fx.c, &reads.digest, a.seq, Some(&fp)).unwrap(), "the older one writes nothing");
    assert_eq!(fx.login_reads(), Some((2, 2)));
}

/// Rule 12, as the figures' wire builds its session: a market-data read queued on the login's lock while a check fences the
/// key sends nothing once it holds the lock (the gate reads the database after the lock, never before).
#[tokio::test(flavor = "current_thread")]
async fn s7b_ibkr_figures_wire_checks_fence_after_lock() {
    use deltabadger::identity::{AccountId, Observed};
    freeze_dh();
    let fx = Fx::new(1);
    ibkr_catalogue(&fx);
    fx.bound();
    sync_balances(&fx, scripted(json!({ "accounts": ["U1234567"] }), &[json!([])])).await.unwrap();
    let (credentials, version) = (fx.credentials(), fx.version());
    let login = ibkr::login(&version, credentials.ibkr.as_deref().unwrap()).unwrap();
    let t = market();
    let clock = FixedClock(at(NOW));
    let holder = ibkr::Session::new(&t, login.clone(), &clock);
    let held = holder.lock().await.unwrap();
    let queued = fx.snapshot(&t);
    let fence = async {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        deltabadger::identity::record(&fx.c, &fx.cipher, fx.s.api_key_id, &credentials, &version, &Observed::Read(AccountId::ibkr("U7654321").unwrap()), at(NOW)).unwrap();
        drop(held);
    };
    let (sent, ()) = tokio::join!(queued, fence);
    assert!(matches!(sent, Err(deltabadger::venue::http::TransportError::NotSent(_))), "{sent:?}");
    assert_eq!(snapshots(&t), 0);
}

/// Rule 10: a fenced key is no correct key of its account: the wizard's connected list leaves it out.
#[test]
fn s7b_ibkr_live_reads_skip_fenced_keys() {
    use deltabadger::identity::{AccountId, Observed};
    let fx = Fx::new(1);
    fx.bound();
    let connected = || deltabadger::web::wizard::exchanges::connected(&fx.c, fx.s.user_id, &[0]).unwrap().len();
    assert_eq!(connected(), 1);
    deltabadger::identity::record(&fx.c, &fx.cipher, fx.s.api_key_id, &fx.credentials(), &fx.version(), &Observed::Read(AccountId::ibkr("U7654321").unwrap()), at(NOW)).unwrap();
    assert!(fx.fenced(fx.s.api_key_id));
    assert_eq!(connected(), 0, "fenced: not connected");
}

// ---- #710 7b rule 16: handback and export ------------------------------------------------------------------------------

fn registration(fx: &Fx, status: i64) -> i64 {
    let e = |v: &str| fx.cipher.encrypt(v);
    fx.c.execute("INSERT INTO ibkr_registrations(user_id, exchange_id, target_account_id, revision, rsa_signature_key, rsa_encryption_key, dh_param, status, created_at, updated_at)
                  VALUES(?1, ?2, NULL, 1, ?3, ?3, ?3, ?4, '2026-10-01', '2026-10-01')", rusqlite::params![fx.s.user_id, fx.s.exchange_id, e("pem"), status]).unwrap();
    fx.c.last_insert_rowid()
}

/// D-IBKR-HANDBACK (extended): 2.x has no place for a pending connection, so a registration refuses the handback, whether
/// it only made its keys (downloads) or awaits IBKR's activation.
#[test]
fn s7b_ibkr_registration_refuses_handback_downloads_only() {
    let fx = Fx::new(1);
    assert!(deltabadger::venue::ibkr_reservations::handback_refusals(&fx.c, at(NOW)).unwrap().is_empty());
    let reg = registration(&fx, 0);
    let refused = deltabadger::venue::ibkr_reservations::handback_refusals(&fx.c, at(NOW)).unwrap();
    assert_eq!(refused, [format!("IBKR registration {reg}: {}", deltabadger::venue::ibkr_reservations::REGISTRATION_HANDBACK)]);
}

#[test]
fn s7b_ibkr_registration_refuses_handback_awaiting_activation() {
    let fx = Fx::new(1);
    let reg = registration(&fx, 3);
    let refused = deltabadger::venue::ibkr_reservations::handback_refusals(&fx.c, at(NOW)).unwrap();
    assert_eq!(refused, [format!("IBKR registration {reg}: {}", deltabadger::venue::ibkr_reservations::REGISTRATION_HANDBACK)]);
    let listed = deltabadger::engine::handover::HANDBACK_STATE.iter().find(|(_, name, _)| *name == "ibkr_registrations").map(|(_, _, h)| *h);
    assert!(matches!(listed, Some(deltabadger::engine::handover::Handback::Refuses(_))), "{listed:?}");
}

/// Rule 16: an export carries no pending connection (credentials only, D-IBKR-REGISTRATION) and no login reads.
#[cfg(unix)] // the portable export is Unix-only
#[test]
fn s7b_ibkr_export_deletes_registrations() {
    freeze_dh();
    let fx = Fx::new(1);
    fx.bound();
    registration(&fx, 3);
    ibkr_account::take_seq(&fx.c, &fx.reads().digest).unwrap();
    let tx = fx.c.unchecked_transaction().unwrap();
    deltabadger::export::scrub(&tx, at(NOW)).unwrap();
    tx.commit().unwrap();
    let count = |t: &str| fx.c.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!((count("ibkr_registrations"), count("ibkr_login_reads")), (0, 0));
}

// ---- #710 7b branch review r1 ------------------------------------------------------------------------------------------

/// A session of the recorded login sent to `server`, its accounts reads numbered in `reads`.
fn s7b_checked_by<'a>(t: &'a deltabadger::venue::http::ReqwestTransport, login: std::sync::Arc<ibkr::Login>, clock: &'a FixedClock, server: &str,
                      reads: ibkr_account::Reads) -> ibkr::Session<'a, deltabadger::venue::http::ReqwestTransport, FixedClock> {
    ibkr::Session::new(t, login, clock).with_base(server).with_reads(Some(reads))
}
fn s7b_wire(login: &std::sync::Arc<ibkr::Login>) -> deltabadger::venue::http::ReqwestTransport {
    deltabadger::venue::http::ReqwestTransport::ibkr(reqwest::Client::builder().no_proxy().build().unwrap(), login.clone())
}

/// Branch r1 #3: a read whose answer is a final 401 (IBKR's activation wait) keeps the number it took, so a newer check
/// that committed the login's U1234567 meanwhile is never written over by it.
#[tokio::test(flavor = "current_thread")]
async fn s7b_ibkr_final_401_keeps_its_number() {
    freeze_dh();
    let fx = Fx::new(1);
    fx.bound();
    let reads = fx.reads();
    let server = MockServer::start().await;
    let (mint, init) = mint_and_init();
    let answer = |a: &Value| ResponseTemplate::new(a["status"].as_u64().unwrap() as u16).set_body_raw(a["body"].as_str().unwrap().as_bytes().to_vec(), "application/json");
    Mock::given(method("POST")).and(path(LST)).respond_with(answer(&mint)).mount(&server).await;
    Mock::given(method("POST")).and(path(INIT)).respond_with(answer(&init)).mount(&server).await;
    Mock::given(method("GET")).and(path(ACCOUNTS)).respond_with(ResponseTemplate::new(401)).mount(&server).await;
    let (l, clock) = (login(), FixedClock(at(NOW)));
    let t = s7b_wire(&l);
    let (verdict, taken) = key_check::ibkr_check_taken(&s7b_checked_by(&t, l, &clock, &server.uri(), reads.clone())).await;
    assert_eq!(verdict, IbkrVerdict::PendingActivation);
    let taken = taken.expect("the 401's read keeps its number");
    // A newer check reads U1234567 and is acted on first.
    let ok = ibkr_server(json!({ "accounts": ["U1234567"] })).await;
    validate(&fx, &ok).await;
    assert_eq!(fx.key().0, 1);
    assert!(!ibkr_account::verdict_current(&fx.c, &Some((reads.digest.clone(), taken))).unwrap(), "the older 401 writes nothing");
}

/// Branch r1 #4: a first connection's reads are numbered when they are made, before the install has an identity key, so
/// an older read's verdict arriving after a newer one's is stale, never numbered anew at its commit.
#[test]
fn s7b_ibkr_first_connection_reads_are_numbered_at_read_time() {
    let fx = Fx::new(0);
    fx.c.execute("DELETE FROM app_configs WHERE key = ?1", [deltabadger::identity::KEY_CONFIG]).unwrap();
    assert!(deltabadger::identity::existing_key(&fx.c, &fx.cipher).is_none());
    let reads = ibkr_account::reads(&fx.c, &fx.cipher, &fx.credentials()).expect("numbered before any identity key");
    let older = ibkr_account::take_seq(&fx.c, &reads.digest).unwrap();
    let newer = ibkr_account::take_seq(&fx.c, &reads.digest).unwrap();
    assert!(ibkr_account::verdict_current(&fx.c, &Some((reads.digest.clone(), newer))).unwrap());
    assert!(!ibkr_account::verdict_current(&fx.c, &Some((reads.digest, older))).unwrap(), "the older read is stale");
}

/// Branch r1 #5: the gate fails closed. With the identity key unreadable, a fenced key's market-data hold signs nothing.
#[tokio::test(flavor = "current_thread")]
async fn s7b_ibkr_gate_fails_closed_without_its_state() {
    use deltabadger::identity::{AccountId, Observed};
    use deltabadger::venue::http::HttpRequest;
    freeze_dh();
    let fx = Fx::new(1);
    ibkr_catalogue(&fx);
    fx.bound();
    sync_balances(&fx, scripted(json!({ "accounts": ["U1234567"] }), &[json!([])])).await.unwrap();
    let (credentials, version) = (fx.credentials(), fx.version());
    deltabadger::identity::record(&fx.c, &fx.cipher, fx.s.api_key_id, &credentials, &version, &Observed::Read(AccountId::ibkr("U7654321").unwrap()), at(NOW)).unwrap();
    assert!(fx.fenced(fx.s.api_key_id));
    fx.c.execute("UPDATE app_configs SET value = 'unreadable' WHERE key = ?1", [deltabadger::identity::KEY_CONFIG]).unwrap();
    let reads = ibkr_account::reads(&fx.c, &fx.cipher, &credentials);
    let login = ibkr::login(&version, credentials.ibkr.as_deref().unwrap()).unwrap();
    let (t, clock) = (market(), FixedClock(at(NOW)));
    let session = ibkr::Session::new(&t, login, &clock).with_gate(reads, &version);
    let r = HttpRequest { method: "GET", base: ibkr::URL.into(), path: ibkr::SNAPSHOT_PATH.into(), query: vec![("conids", "265598".into())], body: None, not_after: None };
    assert!(matches!(ibkr::read(&session, &r).await, Err(deltabadger::venue::http::TransportError::NotSent(_))));
    assert_eq!(snapshots(&t), 0, "nothing signed");
}

/// Branch r1 #6: the realm is part of the key's producer stamp: a session made before a realm-only change sends nothing.
#[tokio::test(flavor = "current_thread")]
async fn s7b_ibkr_realm_is_part_of_the_stamp() {
    use deltabadger::venue::http::HttpRequest;
    freeze_dh();
    let fx = Fx::new(1);
    ibkr_catalogue(&fx);
    fx.bound();
    sync_balances(&fx, scripted(json!({ "accounts": ["U1234567"] }), &[json!([])])).await.unwrap();
    let (credentials, version, reads) = (fx.credentials(), fx.version(), fx.reads());
    fx.c.execute("UPDATE api_keys SET ibkr_realm = 'test_realm' WHERE id = ?1", [fx.s.api_key_id]).unwrap();
    assert!(!deltabadger::engine::model::credential_is_current(&fx.c, &version).unwrap(), "a realm change is a credential change");
    let login = ibkr::login(&version, credentials.ibkr.as_deref().unwrap()).unwrap();
    let (t, clock) = (market(), FixedClock(at(NOW)));
    let session = ibkr::Session::new(&t, login, &clock).with_gate(Some(reads), &version);
    let r = HttpRequest { method: "GET", base: ibkr::URL.into(), path: ibkr::SNAPSHOT_PATH.into(), query: vec![("conids", "265598".into())], body: None, not_after: None };
    assert!(ibkr::read(&session, &r).await.is_err());
    assert_eq!(snapshots(&t), 0, "the old realm's session signs nothing");
}

/// Branch r1 #7: an account proven as U7654321 whose key is still bound to U1234567 (a 7a upgrade that retained U2): a
/// balance read naming the binding is recorded and judged against the account, so no U1234567 balance is published there.
#[tokio::test(flavor = "current_thread")]
async fn s7b_ibkr_balance_read_is_judged_against_the_account() {
    use deltabadger::identity::AccountId;
    freeze_dh();
    let fx = Fx::new(1);
    let (aapl, ..) = ibkr_catalogue(&fx);
    let now = at(NOW);
    let first = deltabadger::identity::ensure_account(&fx.c, fx.s.user_id, fx.s.exchange_id, now).unwrap();
    let fingerprint = deltabadger::identity::key(&fx.c, &fx.cipher, now).unwrap().fingerprint_text(ibkr::IBKR, "U1234567");
    fx.c.execute("INSERT INTO ibkr_bindings (api_key_id, account_ref, account_fingerprint, account_id_enc, bound_at) VALUES (?1, ?2, ?3, ?4, '2026-10-01 00:00:00')",
                 rusqlite::params![fx.s.api_key_id, &fingerprint[..16], fingerprint, fx.cipher.encrypt("U1234567")]).unwrap();
    deltabadger::identity::establish_read(&fx.c, &fx.cipher, first, ibkr::IBKR, &AccountId::ibkr("U7654321").unwrap(), now).unwrap();
    assert!(!fx.fenced(fx.s.api_key_id), "no credential observation yet");
    let synced = sync_balances_raw(&fx, scripted(json!({ "accounts": ["U1234567"] }), &[json!([{ "conid": 265598, "position": 4 }]), json!([])])).await;
    assert!(!matches!(synced, Ok(Ok(_))), "{synced:?}");
    let held: i64 = fx.c.query_row("SELECT count(*) FROM exchange_account_balances WHERE asset_id = ?1", [aapl], |r| r.get(0)).unwrap();
    assert_eq!(held, 0, "no U1234567 balance on the account proven as U7654321");
    assert!(fx.fenced(fx.s.api_key_id), "the read is recorded: the key is fenced");
}

/// Branch r1 #8: a resubmit of an installed key whose read names a third account, on an account holding history of two
/// others (unproven, ambiguous), is routed through M2 (New), never straight back there.
#[test]
fn s7b_ibkr_installed_material_on_mixed_evidence_asks() {
    use deltabadger::identity::{AccountId, Reading, Route};
    let fx = Fx::new(1);
    let now = at(NOW);
    let first = deltabadger::identity::ensure_account(&fx.c, fx.s.user_id, fx.s.exchange_id, now).unwrap();
    let key = deltabadger::identity::key(&fx.c, &fx.cipher, now).unwrap();
    for id in ["U1234567", "U7654321"] {
        fx.c.execute("INSERT INTO ibkr_account_evidence (account_id, fingerprint, source) VALUES (?1, ?2, 'backfill')", rusqlite::params![first, key.fingerprint_text(ibkr::IBKR, id)]).unwrap();
    }
    let u3 = AccountId::ibkr("U7777777").unwrap();
    for target in [None, Some(first)] {
        let route = deltabadger::identity::route_key(&fx.c, &fx.cipher, fx.s.user_id, fx.s.exchange_id, ibkr::IBKR, 0, target, &Reading::Read(&u3), &fx.credentials(), None, now).unwrap();
        assert_eq!(route, Route::New, "target {target:?}: asked first");
    }
}

/// Branch r1 #14: the figures read market data with a key that passes the gate: account 1's fenced key is passed over for
/// account 2's healthy one.
#[test]
fn s7b_ibkr_figures_pick_a_key_that_passes_the_gate() {
    use deltabadger::identity::{AccountId, Observed};
    let fx = Fx::new(1);
    fx.bound();
    let second = deltabadger::identity::new_account(&fx.c, fx.s.user_id, fx.s.exchange_id, at(NOW)).unwrap();
    fx.c.execute("INSERT INTO api_keys(user_id, exchange_id, key_type, status, created_at, updated_at) VALUES(?1, ?2, 0, 1, '2026-10-01', '2026-10-01')", [fx.s.user_id, fx.s.exchange_id]).unwrap();
    let two = fx.c.last_insert_rowid();
    fx.set_key(two, 1);
    fx.c.execute("UPDATE api_keys SET key = ?1 WHERE id = ?2", rusqlite::params![fx.cipher.encrypt("another-consumer-key"), two]).unwrap();
    fx.c.execute("INSERT INTO exchange_account_keys(api_key_id, account_id) VALUES(?1, ?2)", [two, second]).unwrap();
    ibkr_account::bind(&fx.c, &fx.cipher, two, "U7654321", at(NOW)).unwrap().unwrap();
    deltabadger::identity::record(&fx.c, &fx.cipher, fx.s.api_key_id, &fx.credentials(), &fx.version(), &Observed::Read(AccountId::ibkr("U7654321").unwrap()), at(NOW)).unwrap();
    assert!(fx.fenced(fx.s.api_key_id) && !fx.fenced(two));
    let sql = deltabadger::figures::page_market::ibkr_key_sql(&fx.c).unwrap();
    let picked: i64 = fx.c.query_row(&sql, [fx.s.user_id], |r| r.get(0)).unwrap();
    assert_eq!(picked, two, "the key that passes the gate");
}

/// IBKR's front end answers a POST without a length with HTTP 411, and the LST mint is a body-less POST: through the real
/// transport it carries `Content-Length: 0` (hyper writes no length for an empty body on its own).
#[tokio::test(flavor = "current_thread")]
async fn a_body_less_ibkr_post_carries_a_zero_content_length() {
    freeze_dh();
    let server = ibkr_server(json!({ "accounts": ["U1234567"] })).await;
    let login = login();
    let t = s7b_wire(&login);
    let clock = FixedClock(at(NOW));
    ibkr::Session::new(&t, login, &clock).with_base(&server.uri()).live_session_token().await.unwrap();
    let sent = server.received_requests().await.unwrap();
    let mint = sent.iter().find(|r| r.url.path() == LST).unwrap();
    assert!(mint.body.is_empty());
    assert_eq!(mint.headers.get("content-length").map(|v| v.to_str().unwrap()), Some("0"));
}
