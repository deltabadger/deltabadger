//! A buy-only broker (`registry::Row::sells` false): market buys of stocks for a USD amount and nothing else, refused before
//! anything is queued or asked of the broker. The debug builds' test broker (`registry::TEST_BROKER`) stands for one, over
//! Alpaca's adapter and a scripted transport that counts every request. Then what its pairs, its key's mode and its freshness
//! rest on.
#![cfg(debug_assertions)] // the test broker is in debug builds only
mod common;
use axum::{body::{to_bytes, Body}, http::Request};
use chrono::{DateTime, Utc};
use common::seed::{self, BotSpec, Seeded, TxSpec};
use common::web::{self, TestClock};
use deltabadger::engine::{api_orders, eligibility, model, polling, signal, staleness, EngineError, tick::{self, Attempts, PriceCache, TickContext, TickOutcome}, venue_rules, FixedClock};
use deltabadger::jobs::{broker_listings::{self, Complete, Listed}, import, state, Db};
use deltabadger::store;
use deltabadger::v2::BigDec;
use deltabadger::venue::{alpaca::{AlpacaVenue, Urls}, http::ScriptedTransport, Side};
use deltabadger::web::{bot::action_params::ActionParams, bot_api::{self, Write}, App};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use tower::ServiceExt;

const T0: &str = "2026-09-01T14:00:00.5Z";
const T: &str = "2026-09-01 12:00:00";
fn at(s: &str) -> DateTime<Utc> { s.parse().unwrap() }
fn ok(body: Value) -> Value { json!([{ "status": 200, "body": body }]) }

/// The Alpaca fixture with its exchange row made the test broker's: AAPL and MSFT stocks, BTC/USD, a paper key, fresh feeds.
struct Broker { d: tempfile::TempDir, o: store::Opened, s: Seeded, aapl: i64, msft: i64 }
fn broker() -> Broker {
    let (d, o, s) = common::install_alpaca();
    let (aapl, _) = seed::add_alpaca_stock(&o.primary, &s, "AAPL");
    let (msft, _) = seed::add_alpaca_stock(&o.primary, &s, "MSFT");
    o.primary.execute("UPDATE exchanges SET type = 'Exchanges::TestBroker', name = 'Test Broker' WHERE id = ?1", [s.exchange_id]).unwrap();
    seed::fresh_stock_jobs(&o.primary, at(T0));
    fresh_balances(&o.primary, s.api_key_id, at(T0));
    Broker { d, o, s, aapl, msft }
}
/// What a completed balance sync of `key` leaves.
fn fresh_balances(c: &Connection, key: i64, now: DateTime<Utc>) {
    let version = model::credential_version_by_id(c, key).unwrap().unwrap();
    model::credential_write(c, &Some(version.clone()), |tx| {
        let account = deltabadger::identity::AccountRow::ensure_of_key(tx, key, now)?.unwrap();
        deltabadger::sync::cache::record_account(tx, &account, &version, true, now)?;
        tx.execute("UPDATE api_keys SET balances_synced_at = ?1 WHERE id = ?2", params![now.format("%Y-%m-%d %H:%M:%S").to_string(), key])?;
        state::record_success(tx, "balance_sync", Some(&key.to_string()), now).map_err(EngineError::Data)
    }).unwrap();
}
fn script(over: Value) -> ScriptedTransport {
    let quote = |p: f64| ok(json!({ "quote": { "ap": p, "bp": p } }));
    let mut m = json!({
        "GET /v2/clock": ok(json!({ "timestamp": "2026-09-01T10:00:00.5-04:00", "is_open": true, "next_open": "2099-01-02T09:30:00-05:00", "next_close": "2099-01-01T16:00:00-05:00" })),
        "GET /v2/stocks/AAPL/quotes/latest": quote(200.0), "GET /v2/stocks/MSFT/quotes/latest": quote(400.0),
        "GET /v2/stocks/AAPL/trades/latest": ok(json!({ "trade": { "p": 200.0 } })),
        "POST /v2/orders": (1..=4).map(|n| json!({ "status": 200, "body": { "id": format!("OTX-{n}"), "status": "accepted" } })).collect::<Vec<_>>(),
        "GET /v2/account": ok(json!({ "cash": "100000", "buying_power": "200000", "non_marginable_buying_power": "100000" })),
        "GET /v2/positions": ok(json!([])),
    });
    for (k, v) in over.as_object().unwrap() { m[k] = v.clone(); }
    ScriptedTransport::from_script(&m)
}
fn venue(t: &ScriptedTransport) -> AlpacaVenue<ScriptedTransport> {
    AlpacaVenue::new(t.clone(), Urls::for_passphrase(Some("paper"))).with_rules(&venue_rules::TEST_BROKER)
}
impl Broker {
    fn c(&self) -> &Connection { &self.o.primary }
    fn bot(&self, spec: BotSpec) -> i64 { seed::insert_bot(self.c(), &self.s, &spec.weights(&[(self.aapl, 1.0)])) }
    fn reasons(&self, bot: i64) -> Vec<String> { eligibility::bot_reasons(self.c(), &model::load_bot(self.c(), bot).unwrap()).unwrap() }
    fn signal_bot(&self, direction: i64) -> (i64, i64) {
        let c = self.c();
        c.execute("INSERT INTO bots (type, status, exchange_id, user_id, label, settings, transient_data, started_at, created_at, updated_at) VALUES ('Bots::Signal', 1, ?1, ?2, 'S', ?3, '{}', ?4, ?4, ?4)",
                  params![self.s.exchange_id, self.s.user_id, json!({ "base_asset_id": self.aapl, "quote_asset_id": self.s.quote }).to_string(), T]).unwrap();
        let bot = c.last_insert_rowid();
        c.execute("INSERT INTO bot_signals (bot_id, direction, amount_type, amount, enabled, token, created_at, updated_at) VALUES (?1, ?2, 0, '100', 1, ?4, ?3, ?3)", params![bot, direction, T, format!("tok-{bot}")]).unwrap();
        (bot, c.last_insert_rowid())
    }
    fn count(&self, table: &str) -> i64 { self.c().query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0)).unwrap() }
    fn app(&self) -> App { web::app(self.d.path(), "engine-test-secret", TestClock::at("2026-09-01T14:00:00Z")) }
}
fn context(prices: &PriceCache, credential_version: Option<model::CredentialVersion>) -> TickContext<'_> {
    TickContext { credential_version, prices, process_start: at(T0), stopping: &|| false, below_minimum: &|_, _| {}, claimed: &|_| {} }
}
fn weekly() -> BotSpec { BotSpec::weekly(60.0, "2026-09-01 14:00:00") }
async fn run(b: &Broker, t: &ScriptedTransport, id: i64, now: &str) -> TickOutcome {
    seed::fresh_stock_jobs(b.c(), at(now));
    fresh_balances(b.c(), b.s.api_key_id, at(now));
    tick::tick(b.c(), &venue(t), id, &FixedClock(at(now)), &mut Attempts::default()).await.unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn a_buy_only_broker_takes_a_market_buy_for_a_usd_amount() {
    let b = broker();
    let id = b.bot(weekly());
    assert_eq!(b.reasons(id), Vec::<String>::new());
    let t = script(json!({}));
    assert!(matches!(run(&b, &t, id, T0).await, TickOutcome::Done { placed: true }));
    assert_eq!(t.posted_orders(), vec![json!({ "symbol": "AAPL", "side": "buy", "type": "market", "time_in_force": "day", "notional": "60.00" })]);
}

/// Whatever sells, sizes in shares, waits on a price or trades crypto refuses the bot; a stopped bot's own operations too.
#[test]
fn eligibility_refuses_everything_but_the_plain_buy() {
    let b = broker();
    let cases: Vec<(&str, BotSpec)> = vec![
        ("selling", weekly().with("direction", json!("selling")).with("sell_amount", json!(1)).with("sell_interval", json!("week"))),
        ("limit_ordered", weekly().with("limit_ordered", json!(true)).with("limit_order_pcnt_distance", json!(0.01))),
        ("rebalance_enabled", weekly().with("rebalance_enabled", json!(true)).with("rebalance_threshold", json!(0.05))),
        ("rebalance_pending", weekly().transient("rebalance_pending", json!({ "phase": "buying", "base": "AAPL" }))),
        ("liquidation_selling_since", weekly().transient("liquidation_selling_since", json!({ "id": "x", "at": 1, "holdings": [["AAPL", b.aapl]] }))),
        ("rust_redeploy_request", weekly().transient("rust_redeploy_request", json!({ "id": "x", "at": 1 }))),
    ];
    for (name, spec) in cases {
        let id = b.bot(spec);
        assert!(b.reasons(id).iter().any(|r| r.contains("only buys")), "{name}: {:?}", b.reasons(id));
        b.c().execute("UPDATE exchanges SET type = 'Exchanges::Alpaca'", []).unwrap();
        assert!(!b.reasons(id).iter().any(|r| r.contains("only buys")), "{name}: Alpaca is asked nothing new");
        b.c().execute("UPDATE exchanges SET type = 'Exchanges::TestBroker'", []).unwrap();
    }
    let crypto = seed::insert_bot(b.c(), &b.s, &weekly().weights(&[(b.s.btc, 1.0)]));
    assert!(!b.reasons(crypto).is_empty(), "no crypto");
    let (sells, _) = b.signal_bot(1);
    assert!(b.reasons(sells).iter().any(|r| r.contains("only buys")), "{:?}", b.reasons(sells));
    let (buys, _) = b.signal_bot(0);
    assert_eq!(b.reasons(buys), Vec::<String>::new());
}

/// A bot that ticks although a write skipped the guard: still nothing is sent.
#[tokio::test(flavor = "current_thread")]
async fn an_ineligible_bot_that_ticks_sends_nothing() {
    let b = broker();
    for spec in [weekly().with("limit_ordered", json!(true)).with("limit_order_pcnt_distance", json!(0.01)),
                 weekly().with("rebalance_enabled", json!(true)).with("rebalance_threshold", json!(0.05))] {
        let id = b.bot(spec);
        let t = script(json!({}));
        run(&b, &t, id, T0).await;
        assert_eq!(t.posted_orders(), Vec::<Value>::new());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_sell_webhook_fails_without_a_request() {
    let b = broker();
    let (bot, rule) = b.signal_bot(1);
    model::append_signal_call(b.c(), bot, &model::SignalCall { source: "hook:1".into(), signal_id: rule, triggered_at: at(T0) }).unwrap();
    let t = script(json!({}));
    let prices = PriceCache::default();
    let cx = context(&prices, model::credential_version(b.c(), &model::load_bot(b.c(), bot).unwrap()).unwrap());
    assert_eq!(signal::run_next(b.c(), &venue(&t), bot, &FixedClock(at(T0)), &cx).await.unwrap(), signal::Step::Ran);
    assert_eq!(t.requests().len(), 0);
    assert_eq!(b.c().query_row("SELECT status FROM transactions", [], |r| r.get::<_, i64>(0)).unwrap(), 1, "a failed row says why");
}

/// The broker's listing stops the pair (`stop`) when the first thing after the price was read asks for the time: the order is
/// sized by then and not yet placed.
struct StopsPair<'a> { b: &'a Broker, t: &'a ScriptedTransport, stop: &'static str }
impl deltabadger::engine::Clock for StopsPair<'_> {
    fn now(&self) -> DateTime<Utc> {
        if self.t.requests().iter().any(|r| r.path.contains("/quotes/")) { self.b.c().execute(&format!("UPDATE tickers SET {} WHERE base_asset_id = ?1", self.stop), [self.b.aapl]).unwrap(); }
        at(T0)
    }
}
const STOPS: [&str; 3] = ["available = 0", "trading_enabled = 0", "ticker = '202'"];

/// A pair the listing stopped is not bought, whatever asks: a webhook or an API order that comes after it asks the broker
/// nothing, one already sized is refused under the placement lock, and so is a scheduled buy.
#[tokio::test(flavor = "current_thread")]
async fn a_stopped_pair_is_not_bought_by_any_order() {
    let none = serde_json::Map::new();
    for stop in STOPS {
        for sized in [false, true] {
            if !sized && stop == STOPS[2] { continue; } // read before it is sized, the new code is the pair's own
            let b = broker();
            let t = script(json!({}));
            let clock = StopsPair { b: &b, t: &t, stop };
            if !sized { b.c().execute(&format!("UPDATE tickers SET {stop} WHERE base_asset_id = ?1"), [b.aapl]).unwrap(); }
            let (id, rule) = b.signal_bot(0);
            let bot = model::load_bot(b.c(), id).unwrap();
            let prices = PriceCache::default();
            let cx = context(&prices, model::credential_version(b.c(), &bot).unwrap());
            model::append_signal_call(b.c(), id, &model::SignalCall { source: "hook:1".into(), signal_id: rule, triggered_at: at(T0) }).unwrap();
            let step = signal::run_next(b.c(), &venue(&t), id, &clock, &cx).await.unwrap();
            assert_eq!((step, t.posted_orders()), (if sized { signal::Step::Again } else { signal::Step::Ran }, vec![]), "webhook: {stop}, sized {sized}");
            if !sized { assert_eq!(t.requests().len(), 0, "webhook: {stop}"); }
            if sized && stop != STOPS[2] {
                assert_eq!(signal::run_next(b.c(), &venue(&t), id, &clock, &cx).await.unwrap(), signal::Step::Ran, "the call ends in a failed row");
            }
            b.c().execute("DELETE FROM transactions", []).unwrap();
            if sized { b.c().execute("UPDATE tickers SET available = 1, trading_enabled = 1, ticker = 'AAPL' WHERE base_asset_id = ?1", [b.aapl]).unwrap(); }
            let (bot, fifty) = (model::load_bot(b.c(), id).unwrap(), BigDec::parse("50").unwrap());
            let request_id = api_orders::insert(b.c(), &api_orders::New::Bot { user_id: b.s.user_id, bot: &bot, side: Side::Buy, amount: &fifty, in_base: false, supplied: &none }, at(T0)).unwrap();
            let request = api_orders::take(b.c(), request_id, at(T0)).unwrap().unwrap();
            let t = script(json!({}));
            let prices = PriceCache::default();
            let cx = context(&prices, model::credential_version(b.c(), &bot).unwrap());
            signal::run_api_order(b.c(), &venue(&t), &request, &StopsPair { b: &b, t: &t, stop }, &cx).await.unwrap();
            assert_eq!(t.posted_orders(), Vec::<Value>::new(), "API: {stop}, sized {sized}");
            if !sized { assert_eq!(t.requests().len(), 0, "API: {stop}"); }
        }
        let b = broker();
        let (id, t) = (b.bot(weekly()), script(json!({})));
        tick::tick(b.c(), &venue(&t), id, &StopsPair { b: &b, t: &t, stop }, &mut Attempts::default()).await.unwrap();
        assert!(t.requests().iter().any(|r| r.path.contains("/quotes/")), "it was sized");
        assert_eq!(t.posted_orders(), Vec::<Value>::new(), "scheduled: {stop}");
    }
}

/// REST, with every order tool on: nothing reaches the queue the engine reads.
#[tokio::test(flavor = "current_thread")]
async fn the_api_refuses_before_anything_is_queued() {
    let b = broker();
    let (bot, _) = b.signal_bot(0);
    let c = b.c();
    c.execute("INSERT INTO oauth_applications(name,uid,redirect_uri,confidential,scopes,created_at,updated_at) VALUES ('o','o','http://localhost/cb',0,'mcp api',?1,?1)", [T]).unwrap();
    let application = c.last_insert_rowid();
    c.execute("INSERT INTO oauth_access_tokens(application_id,resource_owner_id,token,scopes,created_at,expires_in) VALUES (?1,?2,'orders-api','api',?3,86400)", params![application, b.s.user_id, T]).unwrap();
    c.execute("INSERT INTO connected_clients(user_id,oauth_application_id,mcp_tools,rest_tools,created_at,updated_at) VALUES (?1,?2,NULL,NULL,?3,?3)", params![b.s.user_id, application, T]).unwrap();
    let on: serde_json::Map<String, Value> = ["market_buy", "market_sell", "limit_buy", "limit_sell"].iter().map(|n| (n.to_string(), json!(true))).collect();
    c.execute("UPDATE users SET mcp_settings=?1,rest_settings=?1,wash_sale_enabled=0", [json!({ "tool_permissions": on }).to_string()]).unwrap();
    let app = b.app();
    let post = |body: Value| { let app = app.clone(); async move {
        let request = Request::builder().method("POST").uri("/api/v1/orders").header("host", "localhost:3000").header("authorization", "Bearer orders-api")
            .header("content-type", "application/json").header("idempotency-key", uuid::Uuid::new_v4().to_string()).body(Body::from(body.to_string())).unwrap();
        let response = deltabadger::web::router(app).oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        (status, serde_json::from_slice::<Value>(&to_bytes(response.into_body(), 1_000_000).await.unwrap()).unwrap())
    } };
    let pair = json!({ "exchange_name": "Test Broker", "base_asset": "AAPL", "quote_asset": "USD" });
    let with = |extra: Value| { let mut o = pair.clone(); o.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone()); o };
    for body in [with(json!({ "type": "market_buy", "amount": 50 })), with(json!({ "type": "market_sell", "amount": 1 })), with(json!({ "type": "limit_buy", "amount": 50, "price": 100 })),
                 json!({ "type": "market_buy", "bot_id": bot, "amount": 1, "amount_type": "base" }), json!({ "type": "market_sell", "bot_id": bot, "amount": 1 })] {
        let (status, answer) = post(body.clone()).await;
        assert_eq!((status, answer["error"]["code"].as_str()), (501, Some("not_ported")), "{body}: {answer}");
        assert_eq!(b.count("rust_api_orders"), 0, "{body}");
    }
    // The one order it takes goes to the queue (and is withdrawn: no engine is attached here).
    let (status, answer) = post(json!({ "type": "market_buy", "bot_id": bot, "amount": 50 })).await;
    assert_eq!((status, answer["error"]["code"].as_str()), (409, Some("venue_busy")), "{answer}");
}

/// A request that got into the queue all the same (written before an upgrade, or past the surfaces): one share is one share,
/// whatever the sizing makes of it, and the broker is asked nothing.
#[tokio::test(flavor = "current_thread")]
async fn a_queued_order_for_a_share_or_without_a_bot_is_answered_without_a_request() {
    let b = broker();
    let (id, _) = b.signal_bot(0);
    let bot = model::load_bot(b.c(), id).unwrap();
    let (none, one) = (serde_json::Map::new(), BigDec::parse("1").unwrap());
    let account = deltabadger::identity::Account::of_bot(b.c(), id).unwrap().unwrap();
    let ticker_id: i64 = b.c().query_row("SELECT id FROM tickers WHERE base_asset_id = ?1", [b.aapl], |r| r.get(0)).unwrap();
    let standalone = || api_orders::Standalone { account, exchange_id: b.s.exchange_id, ticker_id, limit: false, price: None, mcp: false };
    let orders = [
        (api_orders::New::Bot { user_id: b.s.user_id, bot: &bot, side: Side::Buy, amount: &one, in_base: true, supplied: &none }, true),
        (api_orders::New::Bot { user_id: b.s.user_id, bot: &bot, side: Side::Sell, amount: &one, in_base: true, supplied: &none }, true),
        (api_orders::New::Standalone { user_id: b.s.user_id, side: Side::Buy, amount: &one, in_base: false, supplied: &none, standalone: standalone() }, false),
    ];
    for (new, through_bot) in orders {
        let request_id = api_orders::insert(b.c(), &new, at(T0)).unwrap();
        let request = api_orders::take(b.c(), request_id, at(T0)).unwrap().unwrap();
        let (t, prices) = (script(json!({})), PriceCache::default());
        let cx = context(&prices, model::credential_version(b.c(), &bot).unwrap());
        if through_bot { signal::run_api_order(b.c(), &venue(&t), &request, &FixedClock(at(T0)), &cx).await.unwrap(); }
        else { api_orders::place_standalone(b.c(), &venue(&t), &request, &FixedClock(at(T0)), &cx).await.unwrap(); }
        assert_eq!(t.requests().len(), 0);
        assert!(matches!(api_orders::state(b.c(), request_id).unwrap(), Some((s, Some(api_orders::Outcome::Refused { .. }))) if s == "done"), "{:?}", api_orders::state(b.c(), request_id));
    }
    assert_eq!(b.count("transactions"), 0);
}

#[test]
fn liquidation_and_redeploy_are_refused_before_they_are_queued() {
    let b = broker();
    let id = b.bot(BotSpec { status: 2, ..weekly() });
    seed::insert_stock_tx(b.c(), &b.s, id, b.aapl, "AAPL", &TxSpec { status: 0, external_status: Some(2), external_id: Some("held".into()), order_type: 0, amount: Some("1"),
        quote_amount: Some("200"), price: Some("200"), quote_amount_exec: Some("200"), amount_exec: Some("1"), created_at: "2026-08-25 14:00:01".into() });
    b.c().execute("UPDATE users SET wash_sale_enabled=0", []).unwrap();
    let (app, before) = (b.app(), model::load_bot(b.c(), id).unwrap().transient);
    for (write, args) in [(Write::Liquidate, json!({ "symbol": "AAPL" })), (Write::Liquidate, json!({ "symbol": "AAPL", "dry_run": true })), (Write::Redeploy, json!({ "accept": true }))] {
        let res = bot_api::write_result(bot_api::bot_write(b.c(), &app, b.s.user_id, id, write, &ActionParams::from_mcp(args).unwrap()).unwrap());
        assert_eq!(res.code, Some("not_ported"), "{write:?}: {}", res.message);
        assert_eq!(model::load_bot(b.c(), id).unwrap().transient, before);
    }
}

/// An index bot without rebalancing, stored as an index and as a basket's group: a member that left is kept and gets no new money.
#[tokio::test(flavor = "current_thread")]
async fn an_index_bot_buys_its_members_and_keeps_a_dropped_one() {
    for grouped in [false, true] {
        let b = broker();
        seed::insert_index(b.c(), "nasdaq-100", &["AAPL.US", "MSFT.US"], &json!({ "AAPL.US": 5e12, "MSFT.US": 3e12 }));
        let mut id = seed::index_bot(b.c(), &b.s, "nasdaq-100", 2, 0.0, false);
        if grouped {
            b.c().execute("UPDATE bots SET status = 3 WHERE id = ?1", [id]).unwrap();
            id = seed::insert_bot(b.c(), &b.s, &weekly().with("allocations", json!({}))
                .with("index_groups", json!([{ "index_type": "category", "index_category_id": "nasdaq-100", "num_coins": 2, "allocation_flattening": 0.0, "weight": 1.0 }])));
        }
        assert_eq!(b.reasons(id), Vec::<String>::new(), "grouped {grouped}");
        let t = script(json!({}));
        run(&b, &t, id, T0).await;
        let bought = |t: &ScriptedTransport| t.posted_orders().iter().map(|o| (o["side"].as_str().unwrap().to_string(), o["symbol"].as_str().unwrap().to_string())).collect::<Vec<_>>();
        let buys = |symbols: &[&str]| symbols.iter().map(|s| ("buy".to_string(), s.to_string())).collect::<Vec<_>>();
        assert_eq!(bought(&t), buys(&["AAPL", "MSFT"]), "grouped {grouped}");
        // Both filled; MSFT leaves the index before the next week.
        b.c().execute("UPDATE transactions SET external_status = 2, amount_exec = amount, quote_amount_exec = quote_amount", []).unwrap();
        b.c().execute("UPDATE indices SET top_coins = '[\"AAPL.US\"]'", []).unwrap();
        seed::rank_indices(b.c(), at("2026-09-08T13:00:00Z"));
        let t = script(json!({}));
        run(&b, &t, id, "2026-09-08T14:00:01Z").await;
        assert_eq!(bought(&t), buys(&["AAPL"]), "grouped {grouped}: MSFT is neither sold nor bought");
        assert_eq!(b.reasons(id), Vec::<String>::new(), "grouped {grouped}: still admitted");
    }
}

/// An accepted order the broker then rejects. Alpaca keeps today's behaviour: the row stays open. A buy-only broker's row
/// ends with what filled, and the rest of the money is the bot's to spend again.
#[tokio::test(flavor = "current_thread")]
async fn a_rejection_after_acceptance_ends_a_buy_only_brokers_row() {
    for (class, ends) in [("Exchanges::TestBroker", true), ("Exchanges::Alpaca", false)] {
        for filled in ["0", "0.1"] {
            let b = broker();
            b.c().execute("UPDATE exchanges SET type = ?1", [class]).unwrap();
            let id = b.bot(BotSpec::weekly(60.0, "2026-09-01 13:00:00"));
            let tx = seed::insert_stock_tx(b.c(), &b.s, id, b.aapl, "AAPL", &TxSpec { status: 0, external_status: Some(1), external_id: Some("OTX-1".into()), order_type: 0,
                amount: Some("0.3"), quote_amount: Some("60"), price: Some("200"), quote_amount_exec: Some("0"), amount_exec: Some("0"), created_at: "2026-09-01 13:00:01".into() });
            let left = |b: &Broker| deltabadger::engine::accounting::pending_quote_amount(b.c(), &model::load_bot(b.c(), id).unwrap(), at(T0).timestamp_micros()).unwrap();
            let reserved = left(&b);
            let answer = json!({ "id": "OTX-1", "status": "rejected", "symbol": "AAPL", "asset_class": "us_equity", "side": "buy", "type": "market", "notional": "60", "qty": null,
                                 "filled_qty": filled, "filled_avg_price": if filled == "0" { Value::Null } else { json!("200") }, "limit_price": null, "created_at": "2026-09-01T13:00:01Z" });
            let t = script(json!({ "GET /v2/orders/OTX-1": ok(answer.clone()), "GET /v2/orders": ok(json!([answer])) }));
            let v = AlpacaVenue::new(t.clone(), Urls::for_passphrase(Some("paper")));
            let v = if ends { v.with_rules(&venue_rules::TEST_BROKER) } else { v };
            polling::sweep(b.c(), &v, &model::load_bot(b.c(), id).unwrap(), at(T0)).await.unwrap();
            let row: (i64, i64, String) = b.c().query_row("SELECT status, external_status, CAST(amount_exec AS TEXT) FROM transactions WHERE id = ?1", [tx], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
            if ends {
                assert_eq!((row.0, row.1, row.2.as_str()), (0, 3, if filled == "0" { "0" } else { "0.1" }), "{class} {filled}");
                assert_ne!(left(&b), reserved, "{class} {filled}: the unspent money is free again");
            } else { assert_eq!((row.0, row.1), (0, 1), "{class} {filled}: as today"); }
        }
    }
}

/// data-api's asset row for `symbol` with these ISINs, imported as the stock job does.
async fn import_isins(b: &Broker, symbol: &str, isins: &[&str]) {
    let ids: Vec<Value> = isins.iter().map(|i| json!({ "scheme": "isin", "value": i })).collect();
    let row = json!({ "external_id": format!("{symbol}.US"), "type": "stock", "symbol": symbol, "name": symbol, "identifiers": ids });
    let db = Db::new(Connection::open(b.d.path().join("production.sqlite3")).unwrap(), seed::cipher());
    import::import_stock_assets(&db, import::plan_stock_assets(&[row], "https://data.example"), at(T0), None).await.unwrap();
}
fn isin(b: &Broker) -> Option<String> { b.c().query_row("SELECT isin FROM assets WHERE id = ?1", [b.aapl], |r| r.get(0)).unwrap() }
async fn bought(b: &Broker, id: i64) -> Vec<Value> {
    let t = script(json!({ "GET /v2/stocks/101/quotes/latest": ok(json!({ "quote": { "ap": 200.0, "bp": 200.0 } })), "GET /v2/stocks/202/quotes/latest": ok(json!({ "quote": { "ap": 200.0, "bp": 200.0 } })) }));
    run(b, &t, id, T0).await;
    t.posted_orders().iter().map(|o| o["symbol"].clone()).collect()
}

/// A company's ISIN replaced by another one can be another company under a reused symbol: a buy-only broker's bot sends
/// nothing from then on. ISINs also change after a reverse split or a move of domicile, so Alpaca's bot buys on.
#[tokio::test(flavor = "current_thread")]
async fn a_changed_isin_stops_a_new_brokers_pair_and_leaves_alpacas() {
    for (class, stops) in [("Exchanges::TestBroker", true), ("Exchanges::Alpaca", false)] {
        for (isins, changed) in [(vec!["US0378331005"], false), (vec![], false), (vec!["US5949181045"], true), (vec!["US0378331005", "US5949181045"], true)] {
            let b = broker();
            b.c().execute("UPDATE exchanges SET type = ?1", [class]).unwrap();
            import_isins(&b, "AAPL", &["US0378331005"]).await;
            assert_eq!(isin(&b).as_deref(), Some("US0378331005"));
            let id = b.bot(weekly());
            import_isins(&b, "AAPL", &isins).await;
            assert_eq!(isin(&b), Some(if isins.is_empty() { "US0378331005".to_string() } else { isins.join(",") }), "a feed without one keeps the known one");
            let orders = bought(&b, id).await;
            assert_eq!(orders, if stops && changed { vec![] } else { vec![json!("AAPL")] }, "{class} {isins:?}");
        }
    }
}

fn another_installs_cipher() -> deltabadger::crypto::Cipher {
    deltabadger::crypto::Cipher::new(&deltabadger::crypto::EncryptionKeys::resolve(&|_| None, "another-install").unwrap())
}

/// A sandbox that drops its history: a paper key needs a fresh balance read by the current key and a correct key, no ledger.
/// The live key needs the ledger, as Alpaca's does whatever its mode.
#[test]
fn a_paper_key_of_a_broker_whose_sandbox_resets_is_fresh_by_its_balances() {
    let fresh = |class: &str, mode: &str, ledger: bool, balances: bool, status: i64| {
        let b = broker();
        let c = b.c();
        c.execute("UPDATE exchanges SET type = ?1", [class]).unwrap();
        deltabadger::engine::provider::bind_cipher(c, &seed::cipher()).unwrap();
        c.execute("UPDATE api_keys SET passphrase = ?1, status = ?2", params![match mode { "none" => None, "unreadable" => Some(another_installs_cipher().encrypt("paper")), mode => Some(seed::cipher().encrypt(mode)) }, status]).unwrap();
        c.execute("DELETE FROM app_configs WHERE key LIKE 'rust_job.%'", []).unwrap();
        if ledger { seed::fresh_stock_jobs(c, at(T0)); }
        if balances { fresh_balances(c, b.s.api_key_id, at(T0)); }
        let bot = model::load_bot(c, b.bot(weekly())).unwrap();
        let stale = |now: &str| staleness::ledger_stale(c, &bot, at(now)).unwrap().is_some();
        assert!(stale("2026-09-04T14:00:00.5Z"), "{class} {mode}: three days later nothing is fresh");
        !stale("2026-09-01T15:00:00Z")
    };
    let (test, alpaca) = ("Exchanges::TestBroker", "Exchanges::Alpaca");
    assert!(fresh(test, "paper", false, true, 1), "no ledger needed");
    assert!(!fresh(test, "paper", true, false, 1), "the ledger alone says nothing");
    assert!(!fresh(test, "paper", false, true, 2), "a refused key");
    assert!(fresh(test, "none", false, true, 1), "no mode is paper, as it is for the adapter");
    assert!(!fresh(test, "unreadable", false, true, 1), "a mode that cannot be read is not");
    assert!(!fresh(test, "live", false, true, 1) && fresh(test, "live", true, false, 1));
    assert!(!fresh(alpaca, "paper", false, true, 1) && fresh(alpaca, "paper", true, false, 1));
}

/// The broker's listing of these shares (code, symbol, ISIN) on NASDAQ, applied as its adapter will.
async fn list(b: &Broker, rows: &[(&str, &str, Option<&str>)]) -> Result<usize, String> {
    let rows: Vec<Listed> = rows.iter().map(|(code, symbol, isin)| Listed { code: code.to_string(), symbol: Some(symbol.to_string()), exchange: Some("NASDAQ".into()),
        kind: Some("stock".into()), isin: isin.map(String::from), ..Default::default() }).collect();
    let listing = Complete::read(move |_| { let rows = rows.clone(); async move { Ok((rows, None)) } }).await?;
    let db = Db::new(Connection::open(b.d.path().join("production.sqlite3")).unwrap(), seed::cipher());
    broker_listings::publish(&db, b.s.exchange_id, listing, at(T0)).await
}
/// A broker whose own listing made its pairs: AAPL is 101, MSFT is 300.
async fn listed() -> Broker {
    let b = broker();
    b.c().execute("DELETE FROM tickers", []).unwrap();
    b.c().execute("UPDATE assets SET country_exchange = 'NASDAQ:' || symbol WHERE category = 'Stock'", []).unwrap();
    assert_eq!(list(&b, &[("101", "AAPL", None), ("300", "MSFT", None)]).await, Ok(2));
    b
}
fn pair(b: &Broker, asset: i64) -> (String, bool) { b.c().query_row("SELECT ticker, available FROM tickers WHERE base_asset_id = ?1", [asset], |r| Ok((r.get(0)?, r.get(1)?))).unwrap() }

/// The broker drops 101 and lists 202 with the same symbol, exchange and type: the bot that holds the share sends neither
/// code, however often the listing is read. The owner takes the share out of the bot; the next listing writes the new code;
/// the bot that gets the share again buys that one.
#[tokio::test(flavor = "current_thread")]
async fn a_pair_a_bot_holds_never_gets_another_code() {
    let b = listed().await;
    let id = b.bot(weekly());
    assert_eq!(bought(&b, id).await, [json!("101")], "the control");
    b.c().execute_batch("DELETE FROM transactions; UPDATE bots SET transient_data = '{}'").unwrap();
    let new = [("202", "AAPL", None), ("300", "MSFT", None)];
    for _ in 0..2 {
        list(&b, &new).await.unwrap();
        assert_eq!(pair(&b, b.aapl), ("101".into(), false));
        assert_eq!(bought(&b, id).await, Vec::<Value>::new());
    }
    list(&b, &[("101", "AAPL", None), ("300", "MSFT", None)]).await.unwrap();
    assert_eq!(pair(&b, b.aapl), ("101".into(), false), "the old code back is no reason to buy again by itself");
    // A stopped bot holds the share too, a deleted one does not.
    let allocations = |asset: i64| b.c().execute("UPDATE bots SET settings = json_set(settings, '$.allocations', json(?1)) WHERE id = ?2", params![json!({ asset.to_string(): 1.0 }).to_string(), id]).unwrap();
    let other = b.bot(BotSpec { status: 2, ..weekly() });
    allocations(b.msft);
    list(&b, &new).await.unwrap();
    assert_eq!(pair(&b, b.aapl), ("101".into(), false));
    b.c().execute("UPDATE bots SET status = 3 WHERE id = ?1", [other]).unwrap();
    list(&b, &new).await.unwrap();
    assert_eq!(pair(&b, b.aapl), ("202".into(), true), "no bot holds it: the new code");
    allocations(b.aapl);
    assert_eq!(bought(&b, id).await, [json!("202")], "the owner picked it again");
    // A member an index dropped can come back without its owner: it is held for as long as the bot is there.
    let index = b.bot(BotSpec { status: 2, ..weekly().with("allocations", json!({})).with("index_groups", json!([{ "index_type": "category" }])) });
    b.c().execute("UPDATE bots SET settings = json_set(settings, '$.allocations', json('{}')), status = 3 * (id != ?1)", [index]).unwrap();
    b.c().execute("INSERT INTO bot_index_assets (bot_id, asset_id, ticker_id, in_index, created_at, updated_at) SELECT ?1, base_asset_id, id, 0, ?2, ?2 FROM tickers WHERE base_asset_id = ?3", params![index, T, b.aapl]).unwrap();
    list(&b, &[("303", "AAPL", None)]).await.unwrap();
    assert_eq!(pair(&b, b.aapl), ("202".into(), false));
}

/// 101 comes back as another company: the pair stops, the code stays, and the other company gets no pair while a bot holds it.
/// A share the listing leaves out keeps its pair, and so does one it says too little about.
#[tokio::test(flavor = "current_thread")]
async fn a_code_that_names_another_share_stops_and_a_missing_one_stays() {
    for (rows, buys) in [
        (vec![("101", "MSFT", None)], false),
        (vec![("101", "ZZZ", None)], false),
        (vec![("101", "MSFT", Some("US0378331005"))], false), // the ISIN of the pair's own share, the listing of another
        (vec![("101", "AAPL", Some("US5949181045"))], false),
        (vec![("101", "", None)], true),
        (vec![], true),
        (vec![("300", "MSFT", None)], true),
    ] {
        let b = listed().await;
        import_isins(&b, "AAPL", &["US0378331005"]).await;
        let id = b.bot(weekly());
        let rows: Vec<_> = rows.into_iter().map(|(c, s, i)| if s.is_empty() { (c, " ", i) } else { (c, s, i) }).collect();
        list(&b, &rows).await.unwrap();
        assert_eq!(pair(&b, b.aapl), ("101".into(), buys), "{rows:?}");
        assert_eq!(pair(&b, b.msft), ("300".into(), true), "{rows:?}");
        assert_eq!(bought(&b, id).await, if buys { vec![json!("101")] } else { vec![] }, "{rows:?}");
    }
}

/// After a changed ISIN the pair stays unavailable while a bot holds it, even when the listing agrees with the new one.
#[tokio::test(flavor = "current_thread")]
async fn a_listing_does_not_bring_a_pair_back_after_its_isin_changed() {
    let b = listed().await;
    import_isins(&b, "AAPL", &["US0378331005"]).await;
    let id = b.bot(weekly());
    import_isins(&b, "AAPL", &["US5949181045"]).await;
    list(&b, &[("101", "AAPL", Some("US5949181045"))]).await.unwrap();
    assert_eq!(pair(&b, b.aapl), ("101".into(), false));
    b.c().execute("UPDATE bots SET status = 3 WHERE id = ?1", [id]).unwrap();
    list(&b, &[("101", "AAPL", Some("US5949181045"))]).await.unwrap();
    assert_eq!(pair(&b, b.aapl), ("101".into(), true));
}

#[tokio::test(flavor = "current_thread")]
async fn alpacas_pairs_are_not_written_from_a_brokers_listing() {
    let b = listed().await;
    b.c().execute("UPDATE exchanges SET type = 'Exchanges::Alpaca'", []).unwrap();
    assert!(list(&b, &[("202", "AAPL", None)]).await.is_err());
    assert_eq!(pair(&b, b.aapl), ("101".into(), true));
}

// ---------------------------------------------------------------------------------------------------------------------
// The pages: what the engine refuses on a buy-only exchange is not shown there, and is on Alpaca.

const BOTH: [(&str, bool); 2] = [("Exchanges::TestBroker", false), ("Exchanges::Alpaca", true)];
const STREAM: &[(&str, &str)] = &[("origin", "http://localhost:3000"), ("accept", "text/vnd.turbo-stream.html, text/html")];

/// An install whose stock exchange is `class`, and its owner's browser; `wizard` is the wizard's state in the session.
fn site(class: &str, wizard: Option<Value>) -> (Broker, App, web::Browser) {
    use deltabadger::web::{csrf, figure::loading::Source, session};
    let b = broker();
    let c = b.c();
    c.execute("UPDATE exchanges SET type = ?1", [class]).unwrap();
    c.execute("UPDATE users SET confirmed_at = created_at, setup_completed = 1, wash_sale_enabled = 0", []).unwrap();
    let app = b.app().with_figure_source(Source::Script(json!({}))).unwrap();
    let hash: String = c.query_row("SELECT encrypted_password FROM users WHERE id = ?1", [b.s.user_id], |r| r.get(0)).unwrap();
    let token = csrf::new_token();
    let data = session::SessionData { user: Some((b.s.user_id, hash.chars().take(29).collect())), csrf: Some(token.clone()), bot_config: wizard, ..Default::default() };
    let browser = web::Browser { cookie: Some(session::seal(&app.keys.session, &data, app.now())), page: Some(format!("<meta name=\"csrf-token\" content=\"{}\">", csrf::masked(&token))) };
    (b, app, browser)
}
fn stopped() -> BotSpec { BotSpec { status: 2, ..weekly() } }
fn pair_bot(b: &Broker, spec: BotSpec) -> i64 { seed::insert_bot(b.c(), &b.s, &spec.weights(&[(b.aapl, 0.5), (b.msft, 0.5)])) }
fn index(b: &Broker) -> i64 {
    seed::insert_index(b.c(), "nasdaq-100", &["AAPL.US", "MSFT.US"], &json!({ "AAPL.US": 5e12, "MSFT.US": 3e12 }));
    let id = seed::index_bot(b.c(), &b.s, "nasdaq-100", 2, 0.0, false);
    b.c().execute("UPDATE bots SET status = 2 WHERE id = ?1", [id]).unwrap();
    id
}
fn group(b: &Broker) -> i64 {
    let id = index(b);
    b.c().execute("UPDATE bots SET status = 3 WHERE id = ?1", [id]).unwrap();
    seed::insert_bot(b.c(), &b.s, &stopped().with("allocations", json!({}))
        .with("index_groups", json!([{ "index_type": "category", "index_category_id": "nasdaq-100", "num_coins": 2, "allocation_flattening": 0.0, "weight": 1.0 }])))
}
fn signals(b: &Broker) -> i64 {
    let (id, _) = b.signal_bot(0);
    b.c().execute("UPDATE bots SET status = 2 WHERE id = ?1", [id]).unwrap();
    b.c().execute("INSERT INTO bot_signals (bot_id, direction, amount_type, amount, enabled, token, created_at, updated_at) VALUES (?1, 1, 0, '7', 0, 'sells', ?2, ?2)", params![id, T]).unwrap();
    id
}
/// The page of each of these bots: `control` is on it on Alpaca and not on the test broker; `kept` is on both.
async fn only_on_alpaca(control: &str, kept: &str, bots: &[fn(&Broker) -> i64]) {
    for (class, shown) in BOTH {
        for (n, make) in bots.iter().enumerate() {
            let (b, app, mut browser) = site(class, None);
            let id = make(&b);
            let page = browser.get(&app, &format!("/bots/{id}")).await;
            assert_eq!(page.status, 200, "{class} bot {n}: {}", page.body.chars().take(600).collect::<String>());
            assert!(page.body.contains(kept), "{class} bot {n}: {kept} is there");
            assert_eq!(page.body.contains(control), shown, "{class} bot {n}: {control}");
        }
    }
}
const AMOUNT: &str = "[quote_amount]";
fn one(b: &Broker) -> i64 { b.bot(stopped()) }
fn two(b: &Broker) -> i64 { pair_bot(b, stopped()) }
fn running(b: &Broker) -> i64 { b.bot(weekly()) }

#[tokio::test(flavor = "current_thread")]
async fn the_page_has_no_switch_to_selling() { only_on_alpaca("class=\"reverse-toggle", AMOUNT, &[one, two, group, running]).await }
#[tokio::test(flavor = "current_thread")]
async fn the_page_has_no_limit_orders() { only_on_alpaca("[limit_ordered]", AMOUNT, &[one, two, group, index]).await }
#[tokio::test(flavor = "current_thread")]
async fn the_page_has_no_rebalancing() { only_on_alpaca("[rebalance_enabled]", AMOUNT, &[two, group, index]).await }
#[tokio::test(flavor = "current_thread")]
async fn no_rule_of_the_page_turns_to_selling() { only_on_alpaca("value=\"flip\"", "[price_limited]", &[one, two, group]).await }
#[tokio::test(flavor = "current_thread")]
async fn the_page_has_no_rule_that_needs_candles() {
    for rule in ["[price_drop_limited]", "[moving_average_limited]", "[indicator_limited]"] { only_on_alpaca(rule, "[price_limited]", &[one, two, group, index]).await; }
}
#[tokio::test(flavor = "current_thread")]
async fn a_signal_bots_page_has_no_sell_rule() {
    only_on_alpaca("/hook/sells", "/hook/tok-", &[signals]).await;
    only_on_alpaca("bot_signal[direction]", "bot_signal[amount]", &[signals]).await;
    only_on_alpaca("[sell_price_limited]", "[price_limited]", &[signals]).await;
}

/// The answer to a save redraws the same forms.
#[tokio::test(flavor = "current_thread")]
async fn a_redraw_does_not_bring_them_back() {
    for (class, shown) in BOTH {
        let (b, app, mut browser) = site(class, None);
        let id = two(&b);
        let answer = browser.send(&app, "PATCH", &format!("/bots/{id}"), Some(&[("bots_dca_multi_asset[quote_amount]", "70")]), web::Csrf::Header, STREAM).await;
        assert!(answer.status == 200 && answer.body.contains(AMOUNT), "{class}: {} {}", answer.status, answer.body);
        for control in ["reverse-toggle", "[limit_ordered]", "[rebalance_enabled]", "value=\"flip\"", "[indicator_limited]"] { assert_eq!(answer.body.contains(control), shown, "{class}: {control}"); }
        let id = signals(&b);
        let answer = browser.send(&app, "POST", &format!("/bots/{id}/bot_signals"), Some(&[]), web::Csrf::Header, STREAM).await;
        assert!(answer.status == 200 && answer.body.contains("bot_signal[amount]"), "{class}: {} {}", answer.status, answer.body);
        for control in ["/hook/sells", "bot_signal[direction]", "[sell_price_limited]"] { assert_eq!(answer.body.contains(control), shown, "{class}: {control}"); }
    }
}

/// A stopped AAPL and MSFT bot that holds AAPL and a share it dropped, and has money from a past sale.
fn holder(b: &Broker) -> i64 {
    let c = b.c();
    let id = pair_bot(b, stopped());
    deltabadger::engine::basket::refresh_composition(c, &model::load_bot(c, id).unwrap(), at("2026-09-01T09:00:00Z")).unwrap().unwrap();
    let (nvda, _) = seed::add_alpaca_stock(c, &b.s, "NVDA");
    let tx = |asset: i64, symbol: &str, n: &str, time: &str| seed::insert_stock_tx(c, &b.s, id, asset, symbol, &TxSpec { status: 0, external_status: Some(2), external_id: Some(n.into()), order_type: 0,
        amount: Some("1"), quote_amount: Some("200"), price: Some("200"), quote_amount_exec: Some("200"), amount_exec: Some("1"), created_at: time.into() });
    tx(b.aapl, "AAPL", "H1", "2026-08-25 14:00:01");
    tx(nvda, "NVDA", "H2", "2026-08-25 14:00:02");
    tx(nvda, "NVDA", "H3", "2026-08-25 14:00:03");
    let sold = tx(nvda, "NVDA", "H4", "2026-08-25 14:00:04");
    c.execute("UPDATE transactions SET side = 1, transaction_type = 'LIQUIDATION' WHERE id = ?1", [sold]).unwrap();
    id
}

#[test]
fn the_figures_have_no_sell_link_and_no_offer_to_reinvest() {
    for (class, shown) in BOTH {
        let (b, ..) = site(class, None);
        let id = holder(&b);
        let trade = |p: i64| json!({ "latestTrade": { "p": p } });
        let market = deltabadger::figures::scripted::Scripted::new(&json!({ "GET data.alpaca.markets/v2/stocks/snapshots": { "body": { "AAPL": trade(200), "MSFT": trade(400), "NVDA": trade(200) } } }), None);
        let panel = deltabadger::web::figure::metrics_panel(b.c(), id, &market, deltabadger::figures::at::At::from_sql("2026-09-01 14:00:00").unwrap(), "en", "").unwrap();
        assert!(panel.contains("AAPL") && panel.contains("NVDA"), "{class}: {panel}");
        for control in ["/liquidation/new", "redeploy-prompt"] { assert_eq!(panel.contains(control), shown, "{class}: {control}: {panel}"); }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn no_dialog_sells_or_offers_to_reinvest() {
    for (class, shown) in BOTH {
        let (b, app, mut browser) = site(class, None);
        let id = holder(&b);
        let sale = browser.get(&app, &format!("/bots/{id}/liquidation/new?symbol=AAPL")).await;
        assert_eq!((sale.status == 200, sale.body.contains(&format!("/bots/{id}/liquidation?"))), (shown, shown), "{class}: {}", sale.status);
        let split = browser.get(&app, &format!("/bots/split/new?ids%5B%5D={id}")).await;
        assert_eq!((split.status, split.body.contains(&format!("/bots/{id}/redeploy"))), (200, shown), "{class}: {}", split.body);
    }
}

/// The wash-sale question is for a bot that can sell.
#[tokio::test(flavor = "current_thread")]
async fn a_bot_that_cannot_sell_asks_no_wash_sale_question() {
    for (class, shown) in BOTH {
        let (b, app, mut browser) = site(class, None);
        b.c().execute("UPDATE users SET wash_sale_enabled = NULL", []).unwrap();
        let id = holder(&b);
        let page = browser.get(&app, &format!("/bots/{id}")).await;
        assert_eq!((page.status, page.body.contains("wash_sale_prompt/new")), (200, shown), "{class}");
    }
}

/// get_bot_details names the tools that sell or reinvest only where the bot can.
#[test]
fn the_api_names_no_tool_the_bot_cannot_use() {
    for (class, shown) in BOTH {
        let (b, app, _) = site(class, None);
        let id = holder(&b);
        let deltabadger::web::mcp::tools::Called::Done(answer) = deltabadger::web::mcp::reads::plan(b.c(), &app, b.s.user_id, "get_bot_details", &json!({ "bot_id": id })).unwrap() else { panic!("details ask no exchange") };
        let text = answer.to_string();
        assert!(text.contains("Holdings") && text.contains("AAPL"), "{class}: {text}");
        for tool in ["liquidate_exited_asset", "answer_redeploy_offer"] { assert_eq!(text.contains(tool), shown, "{class}: {tool}: {text}"); }
    }
}

/// The signal wizard: no direction to pick, and a sell rule made for another exchange does not come along.
#[tokio::test(flavor = "current_thread")]
async fn the_signal_wizard_offers_no_sell_rule() {
    for (class, shown) in BOTH {
        let (seeded, ..) = site(class, None); // the same ids in every install
        let (exchange, aapl, quote) = (seeded.s.exchange_id, seeded.aapl, seeded.s.quote);
        let config = json!({ "exchange_id": exchange.to_string(), "settings": { "base_asset_id": aapl, "quote_asset_id": quote },
                             "signals": [{ "direction": "sell", "amount": 7, "enabled": true }, { "direction": "buy", "amount": 9, "enabled": true }] });
        let (_b, app, mut browser) = site(class, Some(config));
        let picked = browser.send(&app, "POST", "/bots/signals/pick_exchange", Some(&[("bots_signal[exchange_id]", &exchange.to_string())]), web::Csrf::Header, STREAM).await;
        assert!(picked.status < 400, "{class}: {} {}", picked.status, picked.body);
        let page = browser.get(&app, "/bots/signals/confirm_settings/new").await;
        assert!(page.status == 200 && page.body.contains("name=\"amount\"") && amount_shown(&page.body, "9"), "{class}: {} {}", page.status, page.body);
        assert_eq!((page.body.contains("name=\"direction\""), amount_shown(&page.body, "7")), (shown, shown), "{class}");
    }
}

/// Adds the test broker beside Alpaca, with its own pairs and key.
fn second_exchange(b: &Broker) -> i64 {
    let c = b.c();
    for (table, place) in [("exchanges", "type = 'Exchanges::TestBroker', name = 'Test Broker'"), ("tickers", "exchange_id = (SELECT max(id) FROM exchanges)"), ("api_keys", "exchange_id = (SELECT max(id) FROM exchanges)")] {
        c.execute_batch(&format!("CREATE TEMP TABLE copy AS SELECT * FROM {table}; UPDATE copy SET id = id + 1000, {place}; INSERT INTO {table} SELECT * FROM copy; DROP TABLE copy;")).unwrap();
    }
    c.query_row("SELECT max(id) FROM exchanges", [], |r| r.get(0)).unwrap()
}
/// A stopped bot with every one of them on.
fn everything() -> BotSpec {
    let mut spec = stopped().with("limit_ordered", json!(true)).with("limit_order_pcnt_distance", json!(0.01)).with("rebalance_enabled", json!(true)).with("rebalance_threshold", json!(0.05))
        .with("price_limited", json!(true)).with("price_limit", json!(150)).with("price_limit_action", json!("start_selling"));
    for rule in ["price_drop_limited", "moving_average_limited", "indicator_limited"] { spec = spec.with(rule, json!(true)).with(&format!("sell_{rule}"), json!(true)); }
    spec
}
async fn switch(app: &App, browser: &mut web::Browser, key: &str, id: i64, exchange: i64, also: &[(&str, &str)]) -> web::Answer {
    let exchange = exchange.to_string();
    let mut form = vec![(format!("{key}[exchange_id]"), exchange)];
    form.extend(also.iter().map(|(k, v)| (format!("{key}[{k}]"), v.to_string())));
    let form: Vec<(&str, &str)> = form.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    browser.send(app, "PATCH", &format!("/bots/{id}"), Some(&form), web::Csrf::Header, STREAM).await
}

/// A bot moved to a buy-only exchange takes none of them along: it can start there. Moved back, they are off and shown.
#[tokio::test(flavor = "current_thread")]
async fn a_move_to_a_buy_only_exchange_switches_them_off() {
    let (b, app, mut browser) = site("Exchanges::Alpaca", None);
    let id = pair_bot(&b, everything());
    let to = second_exchange(&b);
    let answer = switch(&app, &mut browser, "bots_dca_multi_asset", id, to, &[]).await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    let bot = model::load_bot(b.c(), id).unwrap();
    assert_eq!(bot.exchange_id, to);
    b.c().execute("UPDATE bots SET status = 1 WHERE id = ?1", [id]).unwrap();
    assert_eq!(b.reasons(id), Vec::<String>::new());
    b.c().execute("UPDATE bots SET status = 2 WHERE id = ?1", [id]).unwrap();
    assert!(!answer.body.contains("[limit_ordered]"), "redrawn without them");
    let back = switch(&app, &mut browser, "bots_dca_multi_asset", id, b.s.exchange_id, &[]).await;
    assert!(back.status == 200 && back.body.contains("[limit_ordered]") && back.body.contains("value=\"flip\""), "{}", back.body);
    assert_eq!(model::load_bot(b.c(), id).unwrap().settings["limit_ordered"], json!(false));
}

/// A bot that sells is not turned into one that buys: the move is refused, and the page it stays on has the switch.
#[tokio::test(flavor = "current_thread")]
async fn a_selling_bot_does_not_move_to_a_buy_only_exchange() {
    let (b, app, mut browser) = site("Exchanges::Alpaca", None);
    let id = b.bot(stopped().with("direction", json!("selling")).with("sell_denomination", json!("quote")).with("sell_quote_amount", json!(10)).with("sell_interval", json!("week")));
    let to = second_exchange(&b);
    let answer = switch(&app, &mut browser, "bots_dca_multi_asset", id, to, &[]).await;
    assert!(answer.status == 422 && answer.body.contains("Switch the bot back to buying first."), "{} {}", answer.status, answer.body);
    assert!(answer.body.contains("class=\"reverse-toggle") && answer.body.contains("[limit_ordered]"), "drawn as it is stored, with the switch: {}", answer.body);
    assert!(answer.body.contains(&format!("value=\"{to}\"")), "and the other exchange is still one to move to");
    assert_eq!(model::load_bot(b.c(), id).unwrap().exchange_id, b.s.exchange_id);
}

#[tokio::test(flavor = "current_thread")]
async fn a_signal_bot_moved_to_a_buy_only_exchange_keeps_no_sell_rule_on() {
    let (b, app, mut browser) = site("Exchanges::Alpaca", None);
    let id = signals(&b);
    b.c().execute("UPDATE bot_signals SET enabled = 1", []).unwrap();
    let to = second_exchange(&b);
    let answer = switch(&app, &mut browser, "bots_signal", id, to, &[]).await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    let on: Vec<(i64, bool)> = b.c().prepare("SELECT direction, enabled FROM bot_signals WHERE bot_id = ?1 ORDER BY direction").unwrap().query_map([id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect();
    assert_eq!(on, [(0, true), (1, false)]);
    b.c().execute("UPDATE bots SET status = 1 WHERE id = ?1", [id]).unwrap();
    assert_eq!(b.reasons(id), Vec::<String>::new());
}

/// What a page drawn before the move still posts: a stopped bot is not set to sell where nothing would show it.
#[tokio::test(flavor = "current_thread")]
async fn a_stale_page_cannot_set_a_buy_only_bot_to_sell() {
    for (class, taken) in BOTH {
        let (b, app, mut browser) = site(class, None);
        let id = one(&b);
        browser.send(&app, "POST", &format!("/bots/{id}/reverse"), Some(&[]), web::Csrf::Header, STREAM).await;
        assert_eq!(model::load_bot(b.c(), id).unwrap().selling(), taken, "{class}");
        let id = signals(&b);
        let rule: i64 = b.c().query_row("SELECT id FROM bot_signals WHERE bot_id = ?1 AND direction = 0", [id], |r| r.get(0)).unwrap();
        browser.send(&app, "PATCH", &format!("/bots/{id}/bot_signals/{rule}"), Some(&[("bot_signal[direction]", "sell")]), web::Csrf::Header, STREAM).await;
        assert_eq!(b.c().query_row("SELECT direction FROM bot_signals WHERE id = ?1", [rule], |r| r.get::<_, i64>(0)).unwrap() == 1, taken, "{class}");
    }
}

/// An index bot and the API move the same way.
#[tokio::test(flavor = "current_thread")]
async fn an_index_bot_and_an_api_move_switch_them_off_too() {
    for api in [false, true] {
        let (b, app, mut browser) = site("Exchanges::Alpaca", None);
        let id = index(&b);
        b.c().execute("UPDATE bots SET settings = json_set(settings, '$.limit_ordered', json('true'), '$.limit_order_pcnt_distance', 0.01, '$.rebalance_enabled', json('true'), '$.rebalance_threshold', 0.05) WHERE id = ?1", [id]).unwrap();
        let to = second_exchange(&b);
        if api {
            let res = bot_api::write_result(bot_api::bot_write(b.c(), &app, b.s.user_id, id, Write::Settings, &ActionParams::from_mcp(json!({ "exchange_id": to })).unwrap()).unwrap());
            assert_eq!(res.code, None, "{}", res.message);
        } else {
            let answer = switch(&app, &mut browser, "bots_dca_index", id, to, &[]).await;
            assert_eq!(answer.status, 200, "{}", answer.body);
        }
        let bot = model::load_bot(b.c(), id).unwrap();
        assert_eq!((bot.exchange_id, &bot.settings["limit_ordered"], &bot.settings["rebalance_enabled"]), (to, &json!(false), &json!(false)), "api {api}");
    }
}

/// A save that switches one of them on itself is refused and nothing of it is kept, on a stopped bot too.
#[tokio::test(flavor = "current_thread")]
async fn a_save_that_switches_one_on_is_refused() {
    for (class, taken) in BOTH {
        let (b, app, mut browser) = site(class, None);
        let id = two(&b);
        for (field, value) in [("limit_ordered", "1"), ("rebalance_enabled", "1"), ("indicator_limited", "1"), ("price_limit_mode", "flip")] {
            let answer = browser.send(&app, "PATCH", &format!("/bots/{id}"), Some(&[(&format!("bots_dca_multi_asset[{field}]"), value)]), web::Csrf::Header, STREAM).await;
            assert_eq!(answer.status, if taken { 200 } else { 422 }, "{class} {field}: {}", answer.body);
        }
        let settings = model::load_bot(b.c(), id).unwrap().settings;
        assert_eq!((settings["limit_ordered"] == true, settings["price_limit_action"] == "start_selling"), (taken, taken), "{class}");
    }
}

/// A wizard that passed an exchange with limit orders only leaves no limit orders on a buy-only one.
#[test]
fn a_wizard_leaves_no_limit_orders_from_another_exchange() {
    for (class, kept) in BOTH {
        let (b, ..) = site(class, None);
        let mut config = json!({ "exchange_id": b.s.exchange_id, "settings": { "limit_ordered": true } });
        deltabadger::web::wizard::create::lock_limit_orders(b.c(), &mut config).unwrap();
        assert_eq!(config["settings"]["limit_ordered"], json!(kept), "{class}");
    }
}

/// After the move, a page drawn before it cannot switch the sell rule back on; it can still be switched off and deleted.
#[tokio::test(flavor = "current_thread")]
async fn a_sell_rule_is_not_switched_back_on() {
    for (class, taken) in BOTH {
        let (b, app, mut browser) = site(class, None);
        let id = signals(&b);
        let rule: i64 = b.c().query_row("SELECT id FROM bot_signals WHERE bot_id = ?1 AND direction = 1", [id], |r| r.get(0)).unwrap();
        let path = format!("/bots/{id}/bot_signals/{rule}");
        let on = || b.c().query_row("SELECT enabled FROM bot_signals WHERE id = ?1", [rule], |r| r.get::<_, bool>(0)).unwrap();
        browser.send(&app, "PATCH", &path, Some(&[("bot_signal[enabled]", "1")]), web::Csrf::Header, STREAM).await;
        assert_eq!(on(), taken, "{class}");
        b.c().execute("UPDATE bot_signals SET enabled = 1", []).unwrap();
        let off = browser.send(&app, "PATCH", &path, Some(&[("bot_signal[enabled]", "0")]), web::Csrf::Header, STREAM).await;
        assert_eq!((off.status, on()), (200, false), "{class}");
        assert_eq!(browser.send(&app, "DELETE", &path, None, web::Csrf::Header, STREAM).await.status, 200, "{class}");
        assert_eq!(b.count("bot_signals"), 1, "{class}");
    }
}

/// The one buy rule the page shows cannot be deleted because of a sell rule it does not show; one that is off can be switched on.
#[tokio::test(flavor = "current_thread")]
async fn the_last_buy_rule_stays() {
    for (class, several) in BOTH {
        let (b, app, mut browser) = site(class, None);
        let id = signals(&b);
        let rule: i64 = b.c().query_row("SELECT id FROM bot_signals WHERE bot_id = ?1 AND direction = 0", [id], |r| r.get(0)).unwrap();
        let path = format!("/bots/{id}/bot_signals/{rule}");
        let (delete, toggle) = (format!("class=\"sbutton sbutton--danger sbutton--small\" href=\"{path}\""), "type=\"checkbox\" value=\"1\" name=\"bot_signal[enabled]\"");
        let page = browser.get(&app, &format!("/bots/{id}")).await.body;
        assert_eq!((page.contains(&delete), page.contains(toggle)), (several, several), "{class}");
        b.c().execute("UPDATE bot_signals SET enabled = 0", []).unwrap();
        let page = browser.get(&app, &format!("/bots/{id}")).await.body;
        assert_eq!((page.contains(&delete), page.contains(toggle)), (several, true), "{class}: off");
        let answer = browser.send(&app, "DELETE", &path, None, web::Csrf::Header, STREAM).await;
        assert_eq!((answer.status, b.count("bot_signals")), if several { (200, 1) } else { (422, 2) }, "{class}");
    }
}

/// A switch stored as 2.x may have left it (1, "true") is switched off by the move as well.
#[tokio::test(flavor = "current_thread")]
async fn a_switch_stored_as_a_number_or_a_word_goes_off_too() {
    for stored in [json!(1), json!("true"), json!(true)] {
        let (b, app, mut browser) = site("Exchanges::Alpaca", None);
        let id = pair_bot(&b, stopped().with("rebalance_enabled", stored.clone()).with("rebalance_threshold", json!(0.05)));
        let to = second_exchange(&b);
        let answer = switch(&app, &mut browser, "bots_dca_multi_asset", id, to, &[]).await;
        assert_eq!(answer.status, 200, "{stored}: {}", answer.body);
        assert_eq!(model::load_bot(b.c(), id).unwrap().settings["rebalance_enabled"], json!(false), "{stored}");
    }
    // The rule switches, over the API (the page refuses such a row): the engine refuses each of these values.
    for stored in [json!(1), json!("true")] {
        let (b, app, _) = site("Exchanges::Alpaca", None);
        let id = one(&b);
        b.c().execute("UPDATE bots SET settings = json_set(settings, '$.indicator_limited', json(?1)) WHERE id = ?2", params![stored.to_string(), id]).unwrap();
        let to = second_exchange(&b);
        let res = bot_api::write_result(bot_api::bot_write(b.c(), &app, b.s.user_id, id, Write::Settings, &ActionParams::from_mcp(json!({ "exchange_id": to })).unwrap()).unwrap());
        assert_eq!((res.code, &model::load_bot(b.c(), id).unwrap().settings["indicator_limited"]), (None, &json!(false)), "{stored}: {}", res.message);
    }
}

/// Whether an amount field of the wizard's page starts with `digit`. By the field: a page's random tokens start with any.
fn amount_shown(page: &str, digit: &str) -> bool { page.contains(&format!("<input value=\"{digit}")) }

/// The wizard's last step left open from another exchange: an edit to sell changes nothing in the session.
#[tokio::test(flavor = "current_thread")]
async fn the_signal_wizard_takes_no_edit_to_sell() {
    for (class, taken) in BOTH {
        let (seeded, ..) = site(class, None); // the same ids in every install
        let config = json!({ "exchange_id": seeded.s.exchange_id.to_string(), "settings": { "base_asset_id": seeded.aapl, "quote_asset_id": seeded.s.quote },
                             "signals": [{ "direction": "buy", "amount": 9, "enabled": true }] });
        let (_b, app, mut browser) = site(class, Some(config));
        let edit = |direction: &'static str, amount: &'static str| [("direction", direction), ("amount", amount)];
        let path = "/bots/signals/confirm_settings/update_signal?signal_index=0";
        let answer = browser.send(&app, "PATCH", path, Some(&edit("sell", "8")), web::Csrf::Header, STREAM).await;
        assert_eq!(answer.status, if taken { 200 } else { 422 }, "{class}");
        let page = browser.get(&app, "/bots/signals/confirm_settings/new").await.body;
        assert_eq!((amount_shown(&page, "8"), page.contains("selected=\"selected\" value=\"sell\"")), (taken, taken), "{class}");
        assert_eq!(browser.send(&app, "PATCH", path, Some(&edit("buy", "5")), web::Csrf::Header, STREAM).await.status, 200, "{class}");
    }
}
