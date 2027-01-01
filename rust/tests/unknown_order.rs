//! An order whose reply was lost and which the exchange does not find by our reference: the bot page asks its owner, the web
//! only files the answer, and the engine settles exactly the order that was shown, after reading it back.
mod common;
use chrono::{DateTime, Duration, Utc};
use common::{scripted::not_found, seed::{self, BotSpec}, web::{self, Browser, Csrf, TestClock}};
use deltabadger::engine::{amount::{self, Sizing}, events::EngineEvent, model, placement::{self, Answer, Settled}, run::{self, Engine}, venue_rules::ALPACA, FixedClock};
use deltabadger::venue::{alpaca::{AlpacaVenue, Urls}, http::ScriptedTransport};
use deltabadger::web::{csrf, locale::LOCALES, session, App};
use rusqlite::Connection;
use serde_json::{json, Value};

const NOW: &str = "2026-09-01T12:30:00Z";
const HEADERS: &[(&str, &str)] = &[("origin", "http://localhost:3000"), ("accept", "text/vnd.turbo-stream.html, text/html")];
fn now() -> DateTime<Utc> { NOW.parse().unwrap() }
fn count(c: &Connection, sql: &str) -> i64 { c.query_row(sql, [], |r| r.get(0)).unwrap() }
fn intent(c: &Connection, id: i64) -> Option<Value> { model::load_bot(c, id).unwrap().rust_placement() }
fn events(c: &Connection) -> Vec<String> { c.prepare("SELECT event FROM bot_activity_logs ORDER BY id").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect() }

struct Factory(ScriptedTransport);
impl deltabadger::venue::VenueFactory for Factory {
    type V = AlpacaVenue<ScriptedTransport>;
    fn for_bot(&self, _t: &str, _c: Option<deltabadger::crypto::Credentials>) -> Self::V { AlpacaVenue::new(self.0.clone(), Urls::for_passphrase(Some("paper"))) }
}

struct Rig { _dir: tempfile::TempDir, s: seed::Seeded, id: i64, app: App, b: Browser, e: Engine<Factory>, t: ScriptedTransport }
impl Rig {
    /// A stopped BTC bot whose 60 USD buy was sent `age` ago and never answered.
    fn new(age: Duration) -> Self {
        let (dir, o, s) = common::install_alpaca();
        o.primary.execute("UPDATE users SET confirmed_at = created_at, setup_completed = 1", []).unwrap();
        let id = seed::insert_bot(&o.primary, &s, &BotSpec { status: 2, ..BotSpec::weekly(60.0, "2026-09-01 10:00:00") });
        let app = web::app(dir.path(), "engine-test-secret", TestClock::at(NOW)).with_figure_source(deltabadger::web::figure::loading::Source::Script(json!({}))).unwrap();
        let b = browser(&app, &o.primary, s.user_id);
        let t = ScriptedTransport::from_script(&json!({}));
        let lock = deltabadger::lease::lock(&deltabadger::store::Paths::from_env(&|_| None, dir.path()), now()).unwrap();
        let r = Rig { e: Engine::new(o.primary, Factory(t.clone()), seed::cipher(), lock), _dir: dir, s, id, app, b, t };
        r.buy(age);
        r
    }
    fn c(&self) -> &Connection { &self.e.primary }
    /// The bot's next buy, sent `age` ago, its reply lost. Its client order id.
    fn buy(&self, age: Duration) -> String {
        let bot = model::load_bot(self.c(), self.id).unwrap();
        let ticker = model::ticker_for(self.c(), &bot).unwrap().unwrap();
        let n = deltabadger::v2::BigDec::from_i64;
        let Sizing::Place(plan) = amount::size(&bot, &ticker, &n(60), &n(64_000), &ALPACA).unwrap() else { panic!() };
        placement::begin(self.c(), &bot, &plan, &FixedClock(now() - age)).unwrap().cl_ord_id
    }
    /// The exchange answers `GET /v2/orders/OTX-1` with the bot's own order, `over` on top.
    fn exchange_has(&self, over: Value) {
        let raw = intent(self.c(), self.id).unwrap();
        let mut order = json!({ "id": "OTX-1", "client_order_id": raw["cl_ord_id"], "status": "filled", "symbol": "BTC/USD", "asset_class": "crypto", "type": "market", "side": "buy",
                                "notional": "60", "qty": null, "filled_qty": "0.0009375", "filled_avg_price": "64000", "limit_price": null });
        for (k, v) in over.as_object().unwrap() { order[k] = v.clone(); }
        self.t.reply("GET /v2/orders/OTX-1", 200, order);
    }
    async fn page(&mut self) -> String { let a = self.b.get(&self.app, &format!("/bots/{}", self.id)).await; assert_eq!(a.status, 200, "{}", a.body); a.body }
    /// What the page's question is bound to, as its two forms post it.
    async fn shown(&mut self) -> Vec<(String, String)> {
        let page = self.page().await;
        let page = scraper::Html::parse_document(&page);
        let form = scraper::Selector::parse("#unknown_order form").unwrap();
        let hidden = scraper::Selector::parse("input[type=hidden]").unwrap();
        let forms: Vec<Vec<(String, String)>> = page.select(&form).map(|f| f.select(&hidden).filter(|i| ["order", "account"].contains(&i.attr("name").unwrap()))
            .map(|i| (i.attr("name").unwrap().to_string(), i.attr("value").unwrap().to_string())).collect()).collect();
        assert_eq!((forms.len(), &forms[0]), (2, &forms[1]), "two choices about one order");
        forms[0].clone()
    }
    async fn post(&mut self, shown: &[(String, String)], choice: (&str, &str)) -> web::Answer {
        let mut form: Vec<(&str, &str)> = shown.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        form.push(choice);
        self.b.send(&self.app, "POST", &format!("/bots/{}/unknown_order", self.id), Some(&form), Csrf::Header, HEADERS).await
    }
    async fn engine(&mut self) { run::run_answers(&mut self.e, &FixedClock(now())).await.unwrap(); }
}
fn browser(app: &App, c: &Connection, user: i64) -> Browser {
    let hash: String = c.query_row("SELECT encrypted_password FROM users WHERE id = ?1", [user], |r| r.get(0)).unwrap();
    let token = csrf::new_token();
    let data = session::SessionData { user: Some((user, hash.chars().take(29).collect())), csrf: Some(token.clone()), ..Default::default() };
    Browser { cookie: Some(session::seal(&app.keys.session, &data, app.now())), page: Some(format!("<meta name=\"csrf-token\" content=\"{}\">", csrf::masked(&token))) }
}
const OLD: Duration = Duration::minutes(30);

#[tokio::test(flavor = "current_thread")]
async fn placed_is_read_back_and_recorded_once_whatever_is_clicked() {
    let mut r = Rig::new(OLD);
    let shown = r.shown().await;
    let page = r.page().await;
    assert!(page.contains("Alpaca never confirmed the BTC buy order from 2026/09/01 ") && page.contains("Check your orders on Alpaca first. Continue only if this order is not there."), "{page}");
    r.exchange_has(json!({}));
    let mut heard = r.e.subscribe_to(EngineEvent::is_live);
    for _ in 0..2 {
        let a = r.post(&shown, ("order_id", " OTX-1 ")).await;
        assert_eq!((a.status, a.header("location").map(|l| l.ends_with(&format!("/bots/{}", r.id)))), (302, Some(true)));
        assert!(r.t.requests().is_empty(), "the web asks the exchange nothing");
        assert_eq!(count(r.c(), "SELECT count(*) FROM transactions"), 0, "nor does it settle anything");
    }
    let page = r.page().await;
    assert!(page.contains("Your answer is being processed…") && !page.contains("name=\"order_id\""), "{page}");
    r.engine().await;
    r.engine().await;
    let row: (String, i64, String, String) = r.c().query_row("SELECT external_id, external_status, CAST(amount_exec AS TEXT), created_at FROM transactions", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
    assert_eq!(row, ("OTX-1".into(), 2, "0.0009375".into(), "2026-09-01 12:00:00".into()), "with its fill, at the time it was sent");
    assert_eq!((intent(r.c(), r.id), events(r.c())), (None, vec!["order_confirmed_placed".to_string()]));
    let mut kinds = vec![];
    while let Ok(event) = heard.try_recv() { kinds.push(event); }
    assert!(kinds.iter().any(|k| matches!(k, EngineEvent::OrderRecorded { .. })) && kinds.iter().any(|k| matches!(k, EngineEvent::OrderAnswered { .. })), "{kinds:?}");
    // The first page is still open in another tab: its click settles nothing more, and says so.
    r.post(&shown, ("order_id", "OTX-1")).await;
    let page = r.page().await;
    assert!(page.contains("This order was already settled. Your answer changed nothing") && !page.contains("id=\"unknown_order\""), "{page}");
    r.engine().await;
    assert_eq!(count(r.c(), "SELECT count(*) FROM transactions"), 1);
    assert!(r.t.requests().iter().all(|q| q.method == "GET"), "nothing but reads");
}

#[tokio::test(flavor = "current_thread")]
async fn a_stale_page_cannot_settle_a_newer_buy() {
    let mut r = Rig::new(OLD);
    let old = r.shown().await;
    placement::drop_intent(r.c(), r.id).unwrap();
    let newer = r.buy(OLD);
    r.exchange_has(json!({}));
    for choice in [("order_id", "OTX-1"), ("not_placed", "1")] {
        r.post(&old, choice).await;
        assert!(r.page().await.contains("This order was already settled. Your answer changed nothing"));
        r.engine().await;
        let now_open = intent(r.c(), r.id).unwrap();
        assert_eq!((now_open["cl_ord_id"].as_str(), now_open.get("answer")), (Some(newer.as_str()), None), "{choice:?}");
    }
    // The engine (and the command) check the same again, whoever filed the answer.
    let shown = r.shown().await;
    let account = shown[1].1.parse::<i64>().ok();
    for (cl_ord_id, account_id) in [(old[0].1.clone(), account), (newer.clone(), Some(account.unwrap_or(0) + 1))] {
        for order_id in [None, Some("OTX-1".to_string())] {
            let answer = Answer { cl_ord_id: cl_ord_id.clone(), account_id, order_id };
            let got = run::settle_answer(r.c(), &r.e.factory, &seed::cipher(), r.id, &answer, false, &FixedClock(now())).await.unwrap();
            assert_eq!(got, Settled::Gone, "{answer:?}");
        }
    }
    assert!(intent(r.c(), r.id).is_some() && r.t.requests().is_empty());
    assert_eq!(count(r.c(), "SELECT count(*) FROM transactions"), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn another_user_is_refused() {
    let mut r = Rig::new(OLD);
    let shown = r.shown().await;
    r.c().execute("INSERT INTO users (email, encrypted_password, time_zone, confirmed_at, setup_completed, created_at, updated_at) \
                   SELECT 'other@example.com', encrypted_password, time_zone, created_at, 1, created_at, updated_at FROM users WHERE id = ?1", [r.s.user_id]).unwrap();
    let other = r.c().last_insert_rowid();
    let before = intent(r.c(), r.id);
    r.b = browser(&r.app, r.c(), other);
    assert_eq!(r.b.get(&r.app, "/settings/account").await.status, 200, "signed in, as someone else");
    let refused = r.post(&shown, ("not_placed", "1")).await;
    let missing = r.b.send(&r.app, "POST", "/bots/999999/unknown_order", Some(&[("order", "x"), ("account", ""), ("not_placed", "1")]), Csrf::Header, HEADERS).await;
    assert_eq!((refused.status, refused.header("location").map(str::to_string)), (missing.status, missing.header("location").map(str::to_string)), "as a bot that does not exist");
    assert_eq!(intent(r.c(), r.id), before, "nothing was filed");
    r.b = Browser { cookie: None, page: None };
    r.b.get(&r.app, "/login").await;
    r.post(&shown, ("not_placed", "1")).await;
    r.engine().await;
    assert_eq!((intent(r.c(), r.id), events(r.c()).len()), (before, 0));
}

#[tokio::test(flavor = "current_thread")]
async fn an_order_that_is_not_the_one_sent_is_refused_and_the_question_comes_back() {
    for (what, over) in [("size", json!({ "notional": "61" })), ("side", json!({ "side": "sell" })), ("pair", json!({ "symbol": "ETH/USD" })),
                         ("reference", json!({ "client_order_id": "11111111-1111-4111-8111-111111111111" })),
                         ("size unstated, more executed", json!({ "notional": null, "qty": null, "filled_qty": "0.01", "filled_avg_price": "64000" }))] {
        let mut r = Rig::new(OLD);
        let shown = r.shown().await;
        r.exchange_has(over);
        r.post(&shown, ("order_id", "OTX-1")).await;
        r.engine().await;
        assert_eq!((count(r.c(), "SELECT count(*) FROM transactions"), events(r.c())), (0, vec!["order_answer_mismatch".to_string()]), "{what}");
        assert_eq!(r.shown().await, shown, "{what}: still unresolved, and asked again");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn an_order_the_exchange_does_not_know_settles_nothing() {
    let mut r = Rig::new(OLD);
    let shown = r.shown().await;
    r.t.reply("GET /v2/orders/OTX-1", 404, not_found()["body"].clone());
    r.post(&shown, ("order_id", "OTX-1")).await;
    r.engine().await;
    assert_eq!(events(r.c()), ["order_answer_unread"]);
    assert_eq!(r.shown().await, shown);
    r.post(&shown, ("order_id", "  ")).await;
    assert!(r.page().await.contains("Enter the order ID as Alpaca shows it."));
    assert_eq!(intent(r.c(), r.id).unwrap().get("answer"), None);
}

#[tokio::test(flavor = "current_thread")]
async fn not_placed_looks_the_order_up_once_and_sends_nothing() {
    let mut r = Rig::new(OLD);
    r.t.reply(BY_REFERENCE, 404, not_found()["body"].clone());
    let shown = r.shown().await;
    r.post(&shown, ("not_placed", "1")).await;
    assert!(intent(r.c(), r.id).is_some(), "the web only files it");
    r.engine().await;
    assert_eq!(r.t.requests().iter().map(|q| (q.method, q.path.as_str())).collect::<Vec<_>>(), [("GET", "/v2/orders:by_client_order_id")]);
    assert_eq!((intent(r.c(), r.id), count(r.c(), "SELECT count(*) FROM transactions"), events(r.c())), (None, 0, vec!["order_confirmed_not_placed".to_string()]));
}

#[tokio::test(flavor = "current_thread")]
async fn an_order_that_may_still_be_on_its_way_is_neither_asked_about_nor_settled() {
    // Alpaca's 20 minutes, and one more for recovery's own lookup.
    let mut r = Rig::new(Duration::seconds(1259));
    assert!(!r.page().await.contains("id=\"unknown_order\""));
    let raw = intent(r.c(), r.id).unwrap();
    let shown = [("order".to_string(), raw["cl_ord_id"].as_str().unwrap().to_string()), ("account".to_string(), raw["account_id"].to_string())];
    r.post(&shown, ("not_placed", "1")).await;
    r.engine().await;
    assert_eq!(intent(r.c(), r.id), Some(raw));
    for order_id in [None, Some("OTX-1")] { assert_eq!(common::settle(r.c(), AlpacaVenue::new(r.t.clone(), Urls::for_passphrase(Some("paper"))), r.id, order_id, now()).await, Settled::TooEarly); }
    assert!(r.t.requests().is_empty());
}

/// Recovery finds the order while the answer waits: the order is recorded once and the unused answer is said.
#[tokio::test(flavor = "current_thread")]
async fn an_answer_overtaken_by_recovery_does_nothing_and_says_so() {
    let mut r = Rig::new(OLD);
    let shown = r.shown().await;
    r.post(&shown, ("not_placed", "1")).await;
    let cl = shown[0].1.clone();
    r.t.reply("GET /v2/orders:by_client_order_id", 200, json!({ "id": "OTX-1", "client_order_id": cl, "status": "new", "symbol": "BTC/USD", "type": "market", "side": "buy", "notional": "60", "qty": null,
                                                               "filled_qty": "0", "filled_avg_price": null, "limit_price": null }));
    let bot = model::load_bot(r.c(), r.id).unwrap();
    placement::recover(r.c(), &AlpacaVenue::new(r.t.clone(), Urls::for_passphrase(Some("paper"))), &bot, &FixedClock(now())).await.unwrap();
    r.engine().await;
    assert_eq!((count(r.c(), "SELECT count(*) FROM transactions"), events(r.c())), (1, vec!["order_answer_stale".to_string()]));
}

/// The page hears the outcome: the question goes, and comes back only while its order is still open. Every language has it.
#[tokio::test(flavor = "current_thread")]
async fn the_open_page_follows_and_every_language_asks() {
    let mut r = Rig::new(OLD);
    let heard = |r: &Rig| deltabadger::web::bot::live::render(r.c(), &r.app, &EngineEvent::OrderAnswered { bot_id: r.id }).unwrap().into_iter().map(|(_, html)| html).collect::<Vec<_>>();
    let mut seen = std::collections::HashSet::new();
    for locale in LOCALES {
        r.c().execute("UPDATE users SET locale = ?1", [locale]).unwrap();
        let html = heard(&r);
        assert_eq!(html.len(), 2, "{locale}");
        assert!(html[0].starts_with("<turbo-stream action=\"remove\" target=\"unknown_order\">") && html[1].starts_with("<turbo-stream action=\"before\" target=\"columns_bots_dca_"), "{html:?}");
        assert!(html[1].contains("Alpaca") && html[1].contains("BTC") && html[1].contains("2026/09/01") && !html[1].contains("ranslation missing") && !html[1].contains("%{"), "{locale}: {}", html[1]);
        assert!(!html[1].contains("authenticity_token"), "a broadcast has no session");
        assert!(seen.insert(html[1].clone()), "{locale} has its own words");
        for event in ["order_confirmed_placed", "order_confirmed_not_placed", "order_answer_unread", "order_answer_unreached", "order_answer_mismatch", "order_answer_stale"] {
            let line = deltabadger::web::i18n::text(locale, &format!("bot_activity.events.{event}"), &[("exchange", deltabadger::web::i18n::Arg::Text("Alpaca"))]);
            assert!(!line.contains("ranslation missing") && !line.contains("%{"), "{locale}.{event}: {line}");
        }
    }
    r.c().execute("UPDATE users SET locale = 'en'", []).unwrap();
    let shown = r.shown().await;
    r.t.reply(BY_REFERENCE, 404, not_found()["body"].clone());
    r.post(&shown, ("not_placed", "1")).await;
    r.engine().await;
    assert_eq!(heard(&r).len(), 1, "settled: only the removal");
    assert!(!r.page().await.contains("unknown_order"), "a page with nothing to ask prints nothing");
}

/// A signal bot's marker names the same order: the page asks once, and the answer lifts the marker with the order.
#[tokio::test(flavor = "current_thread")]
async fn a_signal_bots_marker_gives_way_to_the_question_and_goes_with_the_answer() {
    let mut r = Rig::new(OLD);
    let raw = intent(r.c(), r.id).unwrap();
    r.c().execute("UPDATE bots SET type = 'Bots::Signal', settings = ?1, transient_data = json_set(transient_data, '$.rust_placement.source', 'signal', '$.signal_placement_unresolved', json(?2))",
                  rusqlite::params![json!({ "base_asset_id": r.s.btc, "quote_asset_id": r.s.quote }).to_string(),
                                    json!({ "id": raw["cl_ord_id"], "at": raw["at"], "side": "buy", "error": "timeout" }).to_string()]).unwrap();
    let page = r.page().await;
    assert!(page.contains("id=\"unknown_order\"") && !page.contains("/signal_resolution"), "{page}");
    let answer = Answer { cl_ord_id: raw["cl_ord_id"].as_str().unwrap().into(), account_id: raw["account_id"].as_i64(), order_id: None };
    r.t.reply(BY_REFERENCE, 404, not_found()["body"].clone());
    assert_eq!(run::settle_answer(r.c(), &r.e.factory, &seed::cipher(), r.id, &answer, false, &FixedClock(now())).await.unwrap(), Settled::NotPlaced);
    let transient = model::load_bot(r.c(), r.id).unwrap().transient;
    assert!(transient["signal_placement_unresolved"].is_null() && transient["rust_placement"].is_null() && transient["rust_defer_until"].is_null(), "{transient}");
}

const BY_REFERENCE: &str = "GET /v2/orders:by_client_order_id";
impl Rig {
    /// Alpaca's answer to a lookup by our own reference: the bot's order.
    fn reference_finds_it(&self) {
        let raw = intent(self.c(), self.id).unwrap();
        self.t.reply(BY_REFERENCE, 200, json!({ "id": "OTX-1", "client_order_id": raw["cl_ord_id"], "status": "filled", "symbol": "BTC/USD", "asset_class": "crypto", "type": "market", "side": "buy",
                                                "notional": "60", "qty": null, "filled_qty": "0.0009375", "filled_avg_price": "64000", "limit_price": null }));
    }
    async fn step(&mut self, at: DateTime<Utc>) -> i64 { run::step(&mut self.e, &FixedClock(at)).await.unwrap() }
    async fn command(&self, order_id: Option<&str>) -> Settled { common::settle(self.c(), common::scripted::venue(&self.t), self.id, order_id, now()).await }
}

/// The engine has just started: "not placed" was filed while it was down, and the exchange has the order.
#[tokio::test(flavor = "current_thread")]
async fn an_order_the_exchange_has_wins_over_not_placed_right_after_a_restart() {
    let mut r = Rig::new(OLD);
    let shown = r.shown().await;
    r.post(&shown, ("not_placed", "1")).await;
    r.reference_finds_it();
    r.step(now()).await;
    let row: (String, String) = r.c().query_row("SELECT external_id, CAST(amount_exec AS TEXT) FROM transactions", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(row, ("OTX-1".into(), "0.0009375".into()));
    assert_eq!((intent(r.c(), r.id), events(r.c())), (None, vec!["order_confirmed_placed".to_string()]));
    assert!(r.t.requests().iter().all(|q| q.method == "GET"));
    // The operator's command is held to the same.
    let r = Rig::new(OLD);
    r.reference_finds_it();
    assert!(matches!(r.command(None).await, Settled::Placed(_)));
}

#[tokio::test(flavor = "current_thread")]
async fn not_placed_waits_for_an_exchange_that_cannot_be_asked_unless_the_operator_says_it() {
    for status in [None, Some(500), Some(429)] {
        let mut r = Rig::new(OLD);
        match status { None => r.t.network(BY_REFERENCE, "post_send", "read timeout"), Some(s) => r.t.reply(BY_REFERENCE, s, json!({ "message": "busy" })) };
        let shown = r.shown().await;
        let mut lines = deltabadger::web::bot::live::Lines::starting(r.c()).unwrap();
        r.post(&shown, ("not_placed", "1")).await;
        r.engine().await;
        assert_eq!(events(r.c()), ["order_answer_unreached"], "{status:?}");
        assert_eq!(r.shown().await, shown, "{status:?}: asked again");
        let told = lines.announce(r.c(), &r.app, &EngineEvent::OrderAnswered { bot_id: r.id }).unwrap().into_iter().map(|(_, html)| html).collect::<String>().replace("&#39;", "'");
        assert!(told.contains("Couldn't check this order on Alpaca. Nothing was changed. Try again in a few minutes"), "the open page says why: {told}");
        assert_eq!(r.command(None).await, Settled::NotPlacedUnchecked, "{status:?}");
        assert_eq!(intent(r.c(), r.id), None);
    }
    // No venue can be built at all (its key is gone): the same two outcomes.
    for (operator, want) in [(false, Settled::Unreached), (true, Settled::NotPlacedUnchecked)] {
        let r = Rig::new(OLD);
        let raw = intent(r.c(), r.id).unwrap();
        let a = Answer { cl_ord_id: raw["cl_ord_id"].as_str().unwrap().into(), account_id: raw["account_id"].as_i64(), order_id: None };
        let none = |_: &model::Bot| Err::<AlpacaVenue<ScriptedTransport>, _>(deltabadger::engine::EngineError::Data("no key".into()));
        assert_eq!(placement::settle_answered(r.c(), r.id, &a, none, operator, &FixedClock(now())).await.unwrap(), want);
    }
}

/// What is recorded is the exchange's own id, never the one that was typed.
#[tokio::test(flavor = "current_thread")]
async fn an_answer_stating_another_order_id_is_not_recorded() {
    for own in [json!({ "id": "OTX-9" }), json!({ "id": null })] {
        let mut r = Rig::new(OLD);
        let shown = r.shown().await;
        r.exchange_has(own);
        r.post(&shown, ("order_id", "OTX-1")).await;
        r.engine().await;
        assert_eq!((count(r.c(), "SELECT count(*) FROM transactions"), events(r.c())), (0, vec!["order_answer_unread".to_string()]));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn alpacas_short_name_of_a_crypto_pair_is_the_same_pair() {
    for (symbol, class, placed) in [("BTCUSD", "crypto", true), ("ETHUSD", "crypto", false), ("BTCUSD", "us_equity", false)] {
        let r = Rig::new(OLD);
        r.exchange_has(json!({ "symbol": symbol, "asset_class": class }));
        let got = r.command(Some("OTX-1")).await;
        assert_eq!((matches!(got, Settled::Placed(_)), got == Settled::Mismatch), (placed, !placed), "{symbol} {class}: {got:?}");
    }
}

/// The page was opened before its order could be asked about: it hears the question once, whatever kind of bot it is.
#[tokio::test(flavor = "current_thread")]
async fn an_open_page_gets_the_question_once_when_it_becomes_due() {
    for kind in ["stopped", "working", "signal"] {
        let mut r = Rig::new(Duration::seconds(0));
        r.t.reply(BY_REFERENCE, 500, json!({ "message": "busy" }));
        match kind {
            "working" => { r.c().execute("UPDATE bots SET status = 1", []).unwrap(); }
            "signal" => { r.c().execute("UPDATE bots SET type = 'Bots::Signal', status = 1, settings = ?1, transient_data = json_set(transient_data, '$.rust_placement.source', 'signal')",
                                        [json!({ "base_asset_id": r.s.btc, "quote_asset_id": r.s.quote }).to_string()]).unwrap(); }
            _ => {}
        }
        let mut heard = r.e.subscribe_to(EngineEvent::is_live);
        let mut asked = || { let mut n = 0; while let Ok(event) = heard.try_recv() { n += usize::from(matches!(event, EngineEvent::OrderAnswered { .. })); } n };
        let due = now() + Duration::seconds(1260);
        let wake = r.step(due - Duration::seconds(5)).await;
        assert_eq!(asked(), 0, "{kind}: too early");
        assert!(wake <= due.timestamp_micros(), "{kind}: the engine wakes for it");
        r.step(due).await;
        assert_eq!(asked(), 1, "{kind}");
        r.step(due + Duration::seconds(31)).await;
        assert_eq!(asked(), 0, "{kind}: a page is not redrawn while its owner types");
    }
}

/// Another user's bot this build cannot read neither blocks the answer nor is named in it.
#[tokio::test(flavor = "current_thread")]
async fn another_users_unreadable_bot_does_not_block_the_answer() {
    let mut r = Rig::new(OLD);
    let shown = r.shown().await;
    r.c().execute("INSERT INTO users (email, encrypted_password, time_zone, confirmed_at, setup_completed, created_at, updated_at) \
                   SELECT 'other@example.com', encrypted_password, time_zone, created_at, 1, created_at, updated_at FROM users WHERE id = ?1", [r.s.user_id]).unwrap();
    let other = r.c().last_insert_rowid();
    let theirs = seed::insert_bot(r.c(), &r.s, &BotSpec::weekly(60.0, "2026-09-01 10:00:00"));
    r.c().execute("UPDATE bots SET user_id = ?1, transient_data = '{\"last_action_job_at\": \"never\"}' WHERE id = ?2", [other, theirs]).unwrap();
    assert!(!deltabadger::engine::eligibility::check_install(r.c()).unwrap().unreadable.is_empty(), "their bot is unreadable");
    r.post(&shown, ("not_placed", "1")).await;
    let page = r.page().await;
    assert!(page.contains("Your answer is being processed…") && !page.contains(&format!("bot {theirs}")), "{page}");
    assert!(intent(r.c(), r.id).unwrap()["answer"].is_object());
}

#[tokio::test(flavor = "current_thread")]
async fn a_stored_answer_that_does_not_say_not_placed_settles_nothing() {
    for (what, stored) in [("missing", "{\"account_id\":null}"), ("a number", "{\"account_id\":null,\"order_id\":7}"), ("no account", "{\"order_id\":null}"), ("an unreadable account", "{\"account_id\":\"x\",\"order_id\":null}")] {
        let mut r = Rig::new(OLD);
        r.c().execute("UPDATE bots SET transient_data = json_set(transient_data, '$.rust_placement.account_id', null, '$.rust_placement.answer', json(?1))", [stored]).unwrap();
        r.t.reply(BY_REFERENCE, 404, not_found()["body"].clone());
        r.engine().await;
        assert!(intent(r.c(), r.id).is_some_and(|raw| raw.get("answer").is_none()), "{what}: unresolved, and asked again");
        assert!(r.t.requests().is_empty(), "{what}");
    }
}

/// The named order states no reference, so ours is looked up; only an answer to that lookup can say it is another order.
#[tokio::test(flavor = "current_thread")]
async fn a_reference_that_could_not_be_looked_up_is_no_mismatch() {
    for (status, body, want) in [(500, json!({ "message": "busy" }), Settled::Unread), (404, not_found()["body"].clone(), Settled::Mismatch)] {
        let r = Rig::new(OLD);
        r.exchange_has(json!({ "client_order_id": null }));
        r.t.reply(BY_REFERENCE, status, body);
        assert_eq!(r.command(Some("OTX-1")).await, want, "{status}");
        assert!(intent(r.c(), r.id).is_some());
    }
}
