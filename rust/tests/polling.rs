mod common;
use chrono::{DateTime, Utc};
use common::seed::{self, BotSpec, TxSpec};
use deltabadger::engine::polling::{self, PollFailure};
use deltabadger::engine::model;
use deltabadger::store::{self, Paths};
use deltabadger::venue::fake::FakeVenue;
use serde_json::json;

fn now() -> DateTime<Utc> { "2026-09-30T12:00:00Z".parse().unwrap() }
fn setup(transient: serde_json::Value) -> (tempfile::TempDir, store::Opened, seed::Seeded, i64) {
    let dir = common::baseline_install();
    let o = store::open(&Paths::from_env(&|_| None, dir.path())).unwrap();
    let s = seed::seed_kraken(&o.primary, &seed::cipher());
    let mut spec = BotSpec::weekly(60.0, "2026-09-01 10:00:00");
    spec.transient = transient;
    let bot = seed::insert_bot(&o.primary, &s, &spec);
    (dir, o, s, bot)
}
fn open_market(created: &str, id: &str) -> TxSpec {
    TxSpec { status: 0, external_status: Some(0), external_id: Some(id.into()), order_type: 0, amount: Some("0.0012"), quote_amount: Some("60"),
             price: Some("50000"), quote_amount_exec: None, amount_exec: None, created_at: created.into() }
}
fn closed_raw(price: &str, vol_exec: &str, cost: &str) -> serde_json::Value {
    json!({ "status": "closed", "price": price, "vol": "60", "vol_exec": vol_exec, "cost": cost, "oflags": "viqc", "descr": { "type": "buy", "ordertype": "market", "price": "0" } })
}
fn bot(o: &store::Opened, id: i64) -> model::Bot { model::load_bot(&o.primary, id).unwrap() }

#[tokio::test(flavor = "current_thread")]
async fn a_closed_fill_updates_the_row_and_leaves_the_carry_alone() {
    let (_d, o, s, b) = setup(json!({ "missed_quote_amount": "100.0" }));
    let tx = seed::insert_tx(&o.primary, &s, b, &open_market("2026-09-29 10:00:00", "OTX-1"));
    let v = FakeVenue::new().order("OTX-1", closed_raw("50010.5", "0.00119975", "60.0"));
    polling::sweep(&o.primary, &v, &bot(&o, b), now()).await.unwrap();
    let (ext, price, qexec): (i64, f64, f64) = o.primary.query_row("SELECT external_status, price, quote_amount_exec FROM transactions WHERE id = ?1", [tx], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
    assert_eq!((ext, price, qexec), (2, 50010.5, 60.0));
    assert_eq!(bot(&o, b).transient["missed_quote_amount"], json!("100.0"), "2.x (#448): a fill is credited by its own row, never by the carry");
}

#[tokio::test(flavor = "current_thread")]
async fn an_unchanged_order_is_not_rewritten() {
    let (_d, o, s, b) = setup(json!({}));
    let tx = seed::insert_tx(&o.primary, &s, b, &TxSpec { external_status: Some(1), order_type: 1, quote_amount: None, amount_exec: Some("0"),
        quote_amount_exec: Some("0"), ..open_market("2026-09-29 10:00:00", "OTX-3") });
    let v = FakeVenue::new().order("OTX-3", json!({ "status": "open", "price": "0", "vol": "0.0012", "vol_exec": "0", "cost": "0", "oflags": "",
                                                     "descr": { "type": "buy", "ordertype": "limit", "price": "50000" } }));
    let before: String = o.primary.query_row("SELECT updated_at FROM transactions WHERE id = ?1", [tx], |r| r.get(0)).unwrap();
    polling::sweep(&o.primary, &v, &bot(&o, b), now()).await.unwrap();
    let after: String = o.primary.query_row("SELECT updated_at FROM transactions WHERE id = ?1", [tx], |r| r.get(0)).unwrap();
    assert_eq!(before, after, "2.x's update with no changes writes nothing");
}

#[tokio::test(flavor = "current_thread")]
async fn an_unknown_status_fails_the_sweep_with_v2_message() {
    let (_d, o, s, b) = setup(json!({}));
    seed::insert_tx(&o.primary, &s, b, &open_market("2026-09-29 10:00:00", "OTX-4"));
    let v = FakeVenue::new().order("OTX-4", json!({ "status": "pending", "price": "0", "vol": "60", "vol_exec": "0", "cost": "0", "oflags": "viqc", "descr": { "ordertype": "market" } }));
    assert_eq!(polling::sweep(&o.primary, &v, &bot(&o, b), now()).await, Err(PollFailure::General("Order OTX-4 status is unknown.".into())));
}

#[tokio::test(flavor = "current_thread")]
async fn a_kraken_error_is_classified_like_fetch_and_update_open_orders_job() {
    let (_d, o, s, b) = setup(json!({}));
    seed::insert_tx(&o.primary, &s, b, &open_market("2026-09-29 10:00:00", "OTX-5"));
    let with = |err: &str| FakeVenue::from_script(&json!({ "http": { "/0/private/QueryOrders": [{ "error": [err] }] } }));
    assert_eq!(polling::sweep(&o.primary, &with("EAPI:Rate limit exceeded"), &bot(&o, b), now()).await, Err(PollFailure::RateLimited("EAPI:Rate limit exceeded".into())));
    assert_eq!(polling::sweep(&o.primary, &with("EService:Unavailable"), &bot(&o, b), now()).await, Err(PollFailure::Transient("EService:Unavailable".into())));
    assert_eq!(polling::sweep(&o.primary, &with("EOrder:Invalid order"), &bot(&o, b), now()).await,
               Err(PollFailure::General("Failed to fetch orders OTX-5. Result: [\"EOrder:Invalid order\"]".into())));
}

#[tokio::test(flavor = "current_thread")]
async fn a_missing_order_is_abandoned_only_after_fourteen_days() {
    let (_d, o, s, b) = setup(json!({}));
    let young = seed::insert_tx(&o.primary, &s, b, &open_market("2026-09-20 10:00:00", "OTX-Y"));
    let old = seed::insert_tx(&o.primary, &s, b, &open_market("2026-09-10 10:00:00", "OTX-O"));
    polling::sweep(&o.primary, &FakeVenue::new(), &bot(&o, b), now()).await.unwrap();
    let ext = |id: i64| -> i64 { o.primary.query_row("SELECT external_status FROM transactions WHERE id = ?1", [id], |r| r.get(0)).unwrap() };
    assert_eq!((ext(young), ext(old)), (0, 4));
    let logged: String = o.primary.query_row("SELECT details FROM bot_activity_logs WHERE event = 'order_abandoned'", [], |r| r.get(0)).unwrap();
    assert_eq!(serde_json::from_str::<serde_json::Value>(&logged).unwrap(), json!({ "order_id": "OTX-O" }));
}

/// 387d9df90: an order QueryOrders dropped and a capped TradesHistory walk did not see, in a window of more than 1,000 trades,
/// may have filled further back. The sweep keeps it waiting however old; the follow-up fails as 2.x's get_order does.
#[tokio::test(flavor = "current_thread")]
async fn an_order_beyond_the_trades_walk_reach_is_never_abandoned() {
    let (_d, o, s, b) = setup(json!({}));
    let old = seed::insert_tx(&o.primary, &s, b, &open_market("2026-09-10 10:00:00", "OTX-FAR"));
    let v = FakeVenue::from_script(&json!({ "http": { "/0/private/TradesHistory": [{ "error": [], "result": { "count": 5000, "trades": {} } }] } }));
    polling::sweep(&o.primary, &v, &bot(&o, b), now()).await.unwrap();
    let ext: i64 = o.primary.query_row("SELECT external_status FROM transactions WHERE id = ?1", [old], |r| r.get(0)).unwrap();
    assert_eq!(ext, 0, "still waiting");
    let logged: i64 = o.primary.query_row("SELECT count(*) FROM bot_activity_logs WHERE event = 'order_abandoned'", [], |r| r.get(0)).unwrap();
    assert_eq!(logged, 0);
    match polling::follow_up(&o.primary, &v, b, old, now()).await {
        Err(PollFailure::General(m)) => assert_eq!(m, format!(r#"Failed to fetch order {old}. Result: ["Kraken could not tell whether order OTX-FAR filled"]"#)),
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_follow_up_recovers_a_fill_queryorders_dropped_from_trades_history() {
    let (_d, o, s, b) = setup(json!({}));
    seed::insert_tx(&o.primary, &s, b, &open_market("2026-09-29 10:00:00", "OTX-7"));
    let v = FakeVenue::from_script(&json!({ "http": { "/0/private/TradesHistory": [{ "error": [], "result": { "count": 1, "trades": {
        "T1": { "ordertxid": "OTX-7", "vol": "0.0012", "cost": "60", "fee": "0.156", "type": "buy", "ordertype": "market" } } } }] } }));
    let tx: i64 = o.primary.query_row("SELECT id FROM transactions WHERE external_id = 'OTX-7'", [], |r| r.get(0)).unwrap();
    polling::follow_up(&o.primary, &v, b, tx, now()).await.unwrap();
    let ext: i64 = o.primary.query_row("SELECT external_status FROM transactions WHERE external_id = 'OTX-7'", [], |r| r.get(0)).unwrap();
    assert_eq!(ext, 2);
}

#[tokio::test(flavor = "current_thread")]
async fn a_follow_up_polls_only_its_own_order() {
    let (_d, o, s, b) = setup(json!({}));
    let mine = seed::insert_tx(&o.primary, &s, b, &open_market("2026-09-29 10:00:00", "OTX-M"));
    let other = seed::insert_tx(&o.primary, &s, b, &open_market("2026-09-29 10:00:00", "OTX-OTHER"));
    // OTX-OTHER is missing from QueryOrders and its TradesHistory fallback fails: batched, that would lose OTX-M's fill.
    let v = FakeVenue::from_script(&json!({ "http": {
        "/0/private/QueryOrders": [{ "error": [], "result": { "OTX-M": { "status": "closed", "price": "50000", "vol": "0.0012", "vol_exec": "0.0012",
            "cost": "60", "oflags": "", "descr": { "type": "buy", "ordertype": "market", "price": "0" } } } }],
        "/0/private/TradesHistory": [{ "error": ["EService:Unavailable"] }] } }));
    polling::follow_up(&o.primary, &v, b, mine, now()).await.unwrap();
    let ext = |id: i64| -> i64 { o.primary.query_row("SELECT external_status FROM transactions WHERE id = ?1", [id], |r| r.get(0)).unwrap() };
    assert_eq!((ext(mine), ext(other)), (2, 0), "OTX-OTHER is its own job's business");
}

#[tokio::test(flavor = "current_thread")]
async fn a_sell_reported_by_the_exchange_stays_a_sell() {
    let (_d, o, s, b) = setup(json!({}));
    let tx = seed::insert_tx(&o.primary, &s, b, &open_market("2026-09-29 10:00:00", "OTX-8"));
    o.primary.execute("UPDATE transactions SET side = 1 WHERE id = ?1", [tx]).unwrap();
    let v = FakeVenue::new().order("OTX-8", json!({ "status": "closed", "price": "50000", "vol": "0.0012", "vol_exec": "0.0012", "cost": "60", "oflags": "",
                                                     "descr": { "type": "sell", "ordertype": "market", "price": "0" } }));
    polling::sweep(&o.primary, &v, &bot(&o, b), now()).await.unwrap();
    let side: i64 = o.primary.query_row("SELECT side FROM transactions WHERE id = ?1", [tx], |r| r.get(0)).unwrap();
    assert_eq!(side, 1);
}

#[tokio::test(flavor = "current_thread")]
async fn imported_rows_are_never_polled_and_a_follow_up_ignores_unknown() {
    let (_d, o, s, b) = setup(json!({}));
    seed::insert_tx(&o.primary, &s, b, &open_market("2026-09-01 10:00:00", "imported_123"));
    polling::sweep(&o.primary, &FakeVenue::new(), &bot(&o, b), now()).await.unwrap();
    let ext: i64 = o.primary.query_row("SELECT external_status FROM transactions", [], |r| r.get(0)).unwrap();
    assert_eq!(ext, 0, "not abandoned either");
    let tx = seed::insert_tx(&o.primary, &s, b, &open_market("2026-09-29 10:00:00", "OTX-6"));
    let v = FakeVenue::new().order("OTX-6", json!({ "status": "pending", "vol": "60", "price": "0", "vol_exec": "0", "cost": "0", "oflags": "viqc", "descr": { "ordertype": "market" } }));
    polling::follow_up(&o.primary, &v, b, tx, now()).await.unwrap(); // `unknown` is skipped; nothing changes
    let ext: i64 = o.primary.query_row("SELECT external_status FROM transactions WHERE external_id = 'OTX-6'", [], |r| r.get(0)).unwrap();
    assert_eq!(ext, 0);
}

#[tokio::test(flavor = "current_thread")]
async fn a_poll_writes_nothing_to_the_bot() {
    let (_d, o, s, b) = setup(json!({ "missed_quote_amount": "100.0" }));
    seed::insert_tx(&o.primary, &s, b, &TxSpec { external_status: Some(1), order_type: 1, quote_amount: None, amount_exec: Some("0"),
        quote_amount_exec: Some("0"), ..open_market("2026-09-29 10:00:00", "OTX-C") });
    let v = FakeVenue::new().order("OTX-C", json!({ "status": "open", "price": "0", "vol": "0.0012", "vol_exec": "0", "cost": "0", "oflags": "",
                                                     "descr": { "type": "buy", "ordertype": "limit", "price": "50000" } }));
    let before: String = o.primary.query_row("SELECT json_array(updated_at, transient_data) FROM bots WHERE id = ?1", [b], |r| r.get(0)).unwrap();
    polling::sweep(&o.primary, &v, &bot(&o, b), now()).await.unwrap();
    let after: String = o.primary.query_row("SELECT json_array(updated_at, transient_data) FROM bots WHERE id = ?1", [b], |r| r.get(0)).unwrap();
    assert_eq!(after, before, "2.x's polls (#448) no longer rewrite the carry, so the bot row is untouched");
}

#[tokio::test(flavor = "current_thread")]
async fn an_unreadable_created_at_fails_the_sweep_and_abandons_nothing() {
    let (_d, o, s, b) = setup(json!({}));
    let tx = seed::insert_tx(&o.primary, &s, b, &open_market("2026-09-29 10:00:00", "OTX-G"));
    o.primary.execute("UPDATE transactions SET created_at = 'garbage' WHERE id = ?1", [tx]).unwrap();
    assert!(matches!(polling::sweep(&o.primary, &FakeVenue::new(), &bot(&o, b), now()).await, Err(PollFailure::General(_))));
    let ext: i64 = o.primary.query_row("SELECT external_status FROM transactions WHERE id = ?1", [tx], |r| r.get(0)).unwrap();
    assert_eq!(ext, 0);
}

#[test]
fn a_blank_row_is_filled_from_the_orders_own_pair_never_the_bots_first_member() {
    use deltabadger::v2::BigDec;
    use deltabadger::venue::{OrderState, OrderStatus};
    let (_d, o, s) = common::install_alpaca();
    let (eth, _) = seed::add_eth_sol(&o.primary, &s);
    let id = seed::insert_bot(&o.primary, &s, &BotSpec::weekly(60.0, "2026-09-01 10:00:00").weights(&[(s.btc, 0.7), (eth, 0.3)]));
    o.primary.execute("INSERT INTO transactions (bot_id, exchange_id, external_id, status, external_status, side, order_type, quote_amount, bot_interval, \
                       bot_quote_amount, transaction_type, error_messages, created_at, updated_at) \
                       VALUES (?1, ?2, 'OLEGACY', 0, 0, 0, 0, 18, 'week', 60, 'REGULAR', '[]', '2026-09-01 10:00:01', '2026-09-01 10:00:01')",
                      rusqlite::params![id, s.exchange_id]).unwrap();
    let tx = o.primary.last_insert_rowid();
    let state = |pair: &str| OrderState { client_id: None, own_id: None, zero_fill_at: None, asset_class: Some("crypto".into()), txid: "OLEGACY".into(), status: OrderStatus::Open, price: Some(BigDec::from_i64(2500)), amount: None,
        quote_amount: Some(BigDec::from_i64(18)), amount_exec: BigDec::zero(), quote_amount_exec: Some(BigDec::zero()), limit: false, sell: false, pair: Some(pair.into()) };
    let row = || -> (Option<String>, Option<String>, Option<i64>, Option<i64>) { o.primary.query_row(
        "SELECT base, quote, base_asset_id, quote_asset_id FROM transactions WHERE id = ?1", [tx], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap() };
    { let unit=o.primary.unchecked_transaction().unwrap(); let fenced=deltabadger::engine::model::check_credential_result(&unit,&None).unwrap();
    polling::apply_in(&fenced, id, tx, &state("XRP/USD"), true, now()).unwrap();
    unit.commit().unwrap(); }
    assert_eq!(row(), (None, None, None, None), "a pair this venue does not list fills nothing (order_data[:ticker] is nil)");
    { let unit=o.primary.unchecked_transaction().unwrap(); let fenced=deltabadger::engine::model::check_credential_result(&unit,&None).unwrap();
    polling::apply_in(&fenced, id, tx, &state("ETH/USD"), true, now()).unwrap();
    unit.commit().unwrap(); }
    assert_eq!(row(), (Some("ETH".into()), Some("USD".into()), Some(eth), Some(s.quote)), "the order's own pair, not BTC");
}

#[tokio::test(flavor = "current_thread")]
async fn an_unreadable_kraken_fill_fails_the_sweep_and_records_no_zero_fill() {
    for bad in ["NaN", "Infinity", "garbage"] {
        let (_d, o, s, b) = setup(json!({ "missed_quote_amount": "100.0" }));
        let tx = seed::insert_tx(&o.primary, &s, b, &open_market("2026-09-29 10:00:00", "OTX-NAN"));
        let v = FakeVenue::new().order("OTX-NAN", closed_raw("50010.5", bad, "60.0"));
        assert!(polling::sweep(&o.primary, &v, &bot(&o, b), now()).await.is_err(), "{bad}");
        let (ext, exec): (i64, Option<f64>) = o.primary.query_row("SELECT external_status, amount_exec FROM transactions WHERE id = ?1", [tx], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((ext, exec), (0, None), "{bad}: the row is untouched");
        assert_eq!(bot(&o, b).transient["missed_quote_amount"], json!("100.0"), "{bad}: the carry is untouched");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn stored_trade_lookup_time_out_of_range_is_refused() {
    let (_d, o, s, b) = setup(json!({}));
    let created = deltabadger::codec::format_time(DateTime::<Utc>::MIN_UTC);
    seed::insert_tx(&o.primary, &s, b, &open_market(&created, "OTX-edge"));
    let result = polling::sweep(&o.primary, &FakeVenue::new(), &bot(&o, b), now()).await;
    assert!(matches!(result, Err(PollFailure::General(ref message)) if message.contains("time is outside the representable range")), "{result:?}");
    assert_eq!(o.primary.query_row("SELECT external_status FROM transactions WHERE external_id='OTX-edge'",[],|r|r.get::<_,i64>(0)).unwrap(),0);
}

/// A venue that never names missing ids (Exchanges::Binance#get_orders answers `missing: []`): FakeVenue's answers under
/// BINANCE's rules.
struct NoMissing(FakeVenue);
impl deltabadger::venue::Venue for NoMissing {
    fn rules(&self) -> &'static deltabadger::engine::venue_rules::VenueRules { &deltabadger::engine::venue_rules::BINANCE }
    async fn price(&self, t: &model::Ticker, s: deltabadger::venue::PriceSide) -> Result<deltabadger::v2::BigDec, deltabadger::venue::VenueError> { self.0.price(t, s).await }
    async fn add_order(&self, o: &deltabadger::venue::NewOrder) -> Result<String, deltabadger::venue::VenueError> { self.0.add_order(o).await }
    async fn orders(&self, ids: &[String]) -> Result<Vec<deltabadger::venue::OrderState>, deltabadger::venue::VenueError> { self.0.orders(ids).await }
    async fn order_by_client_id(&self, id: &str, symbol: &str, since: DateTime<Utc>) -> Result<Option<deltabadger::venue::OrderState>, deltabadger::venue::VenueError> { self.0.order_by_client_id(id, symbol, since).await }
    async fn fills_from_trades(&self, ids: &[String], since: DateTime<Utc>) -> Result<Vec<deltabadger::venue::OrderState>, deltabadger::venue::VenueError> { self.0.fills_from_trades(ids, since).await }
    async fn balance(&self, s: &str, c: bool) -> Result<deltabadger::v2::BigDec, deltabadger::venue::VenueError> { self.0.balance(s, c).await }
}

#[tokio::test(flavor = "current_thread")]
async fn a_venue_that_names_no_missing_ids_leaves_an_unreported_row_waiting_even_when_stale() {
    let (_d, o, s, b) = setup(json!({}));
    let old = seed::insert_tx(&o.primary, &s, b, &open_market("2026-08-01 10:00:00", "OLD-1"));
    let v = NoMissing(FakeVenue::new());
    polling::sweep(&o.primary, &v, &bot(&o, b), now()).await.unwrap();
    let ext: i64 = o.primary.query_row("SELECT external_status FROM transactions WHERE id = ?1", [old], |r| r.get(0)).unwrap();
    assert_eq!(ext, 0, "2.x never abandons a Binance row get_orders did not return");
    assert_eq!(v.0.calls("/0/private/TradesHistory"), 0, "no trade recovery for an id the venue did not name missing");
    // Under Kraken's rules the same row is abandoned (the contrast that makes the flag matter).
    polling::sweep(&o.primary, &FakeVenue::new(), &bot(&o, b), now()).await.unwrap();
    let ext: i64 = o.primary.query_row("SELECT external_status FROM transactions WHERE id = ?1", [old], |r| r.get(0)).unwrap();
    assert_eq!(ext, 4);
}

#[test]
fn a_fill_with_no_stated_quote_amount_leaves_the_column_as_it_is() {
    use deltabadger::v2::BigDec;
    use deltabadger::venue::{OrderState, OrderStatus};
    let (_d, o, s, b) = setup(json!({}));
    let tx = seed::insert_tx(&o.primary, &s, b, &TxSpec { quote_amount_exec: Some("12.5"), amount_exec: Some("0"), ..open_market("2026-09-29 10:00:00", "OHIST-1") });
    // Exchanges::Binance#parse_order_data on a historical order: executedQty 0, cummulativeQuoteQty negative → nil.
    let state = OrderState { client_id: None, own_id: None, zero_fill_at: None, asset_class: None, txid: "OHIST-1".into(), status: OrderStatus::Cancelled, price: None, amount: None,
        quote_amount: Some(BigDec::from_i64(60)), amount_exec: BigDec::zero(), quote_amount_exec: None, limit: false, sell: false, pair: None };
    { let unit=o.primary.unchecked_transaction().unwrap(); let fenced=model::check_credential_result(&unit,&None).unwrap();
      polling::apply_in(&fenced, b, tx, &state, true, now()).unwrap(); unit.commit().unwrap(); }
    let (ext, qexec, exec): (i64, f64, f64) = o.primary.query_row("SELECT external_status, quote_amount_exec, amount_exec FROM transactions WHERE id = ?1", [tx],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
    assert_eq!((ext, qexec, exec), (3, 12.5, 0.0), "nil is omitted (update(...).compact), never written as 0");
}

#[tokio::test(flavor = "current_thread")]
async fn a_binance_follow_up_asks_for_its_one_order_and_records_the_fill_rebuilt_from_its_trades() {
    use deltabadger::venue::{binance::BinanceVenue, http::ScriptedTransport};
    let (_d, o, s, b) = setup(json!({}));
    let tx = seed::insert_tx(&o.primary, &s, b, &open_market("2026-09-29 10:00:00", "BTCUSDT-28457"));
    let t = ScriptedTransport::from_script(&json!({
        "GET /api/v3/order": [{ "status": 200, "body": { "symbol": "BTCUSDT", "orderId": 28457, "price": "0.00000000", "origQty": "0.00000000",
            "origQuoteOrderQty": "60.00000000", "executedQty": "0.00119000", "cummulativeQuoteQty": "59.99000000", "status": "FILLED",
            "type": "MARKET", "side": "BUY" } }],
        "GET /api/v3/myTrades": [{ "status": 200, "body": [
            { "symbol": "BTCUSDT", "id": 7, "orderId": 28457, "price": "50410.00", "qty": "0.00119000", "quoteQty": "59.98790000",
              "commission": "0.00000119", "commissionAsset": "BTC", "isBuyer": true, "isMaker": false }] }] }));
    let v = BinanceVenue::new(t.clone(), "https://api.binance.com", "s");
    assert_eq!(polling::follow_up(&o.primary, &v, b, tx, now()).await, Ok(polling::FollowUp::Done));
    let keys: Vec<String> = t.requests().iter().map(|r| format!("{} {}", r.method, r.path)).collect();
    assert_eq!(keys, ["GET /api/v3/order", "GET /api/v3/myTrades"], "Exchange#get_order, never allOrders");
    let (ext, price, exec, qexec): (i64, f64, f64, f64) = o.primary.query_row(
        "SELECT external_status, price, amount_exec, quote_amount_exec FROM transactions WHERE id = ?1", [tx], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
    assert_eq!((ext, price, exec, qexec), (2, 50410.0, 0.00118881, 59.9879), "net of the base commission");
}

// PLAN-dashboard-bot-actions slice F: a Merge or Split moves a waiting row to another bot while a poll's venue answer is in
// flight. The answer is never applied against the deleted source: the poll reports the row's current owner, and the poll
// under that owner settles it.
fn rewrite(db: &str, tx: i64, from: i64, to: i64) {
    let c = rusqlite::Connection::open(db).unwrap();
    c.execute("UPDATE transactions SET bot_id = ?1 WHERE id = ?2", [to, tx]).unwrap();
    c.execute("UPDATE bots SET status = 3 WHERE id = ?1", [from]).unwrap();
}
fn moved_setup() -> (tempfile::TempDir, store::Opened, seed::Seeded, i64, i64) {
    let (d, o, s, b) = setup(json!({}));
    let to = seed::insert_bot(&o.primary, &s, &BotSpec { status: 2, ..BotSpec::weekly(60.0, "2026-09-01 10:00:00") });
    (d, o, s, b, to)
}
fn row(o: &store::Opened, tx: i64) -> (i64, i64, String) {
    o.primary.query_row("SELECT bot_id, external_status, updated_at FROM transactions WHERE id = ?1", [tx], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap()
}
fn logs(o: &store::Opened, bot: i64) -> i64 { o.primary.query_row("SELECT count(*) FROM bot_activity_logs WHERE bot_id = ?1", [bot], |r| r.get(0)).unwrap() }

#[tokio::test(flavor = "current_thread")]
async fn a_fill_answered_across_a_rewrite_settles_under_the_new_owner() {
    let (_d, o, s, from, to) = moved_setup();
    let tx = seed::insert_tx(&o.primary, &s, from, &open_market("2026-09-29 10:00:00", "OTX-MV"));
    let db = o.primary.path().unwrap().to_string();
    let v = FakeVenue::new().order("OTX-MV", closed_raw("50000", "0.0012", "60")).on_query(move || rewrite(&db, tx, from, to));
    let before = row(&o, tx);
    assert_eq!(polling::follow_up(&o.primary, &v, from, tx, now()).await, Ok(polling::FollowUp::OwnerChanged(to)));
    assert_eq!(row(&o, tx), (to, before.1, before.2), "nothing written for the deleted source");
    assert_eq!(polling::follow_up(&o.primary, &v, to, tx, now()).await, Ok(polling::FollowUp::Done));
    assert_eq!(row(&o, tx).1, 2, "settled under the new owner");
}

#[tokio::test(flavor = "current_thread")]
async fn an_abandonment_answered_across_a_rewrite_writes_nothing_against_the_source() {
    let (_d, o, s, from, to) = moved_setup();
    let tx = seed::insert_tx(&o.primary, &s, from, &open_market("2026-09-10 10:00:00", "OTX-AB"));
    o.primary.execute("UPDATE bots SET transient_data = json_set(transient_data, '$.flip_reserve_pending', json_array(?1)) WHERE id = ?2", [tx, from]).unwrap();
    let source = |o: &store::Opened| -> String { o.primary.query_row("SELECT transient_data FROM bots WHERE id = ?1", [from], |r| r.get(0)).unwrap() };
    let held = source(&o);
    let db = o.primary.path().unwrap().to_string();
    let v = FakeVenue::new().on_query(move || rewrite(&db, tx, from, to));
    assert_eq!(polling::follow_up(&o.primary, &v, from, tx, now()).await, Ok(polling::FollowUp::OwnerChanged(to)));
    assert_eq!(row(&o, tx).1, 0, "not abandoned under the source");
    assert_eq!((logs(&o, from), logs(&o, to)), (0, 0), "no order_abandoned against the source");
    assert_eq!(source(&o), held, "the source's reserve is not settled by a row it no longer owns");
    assert_eq!(polling::follow_up(&o.primary, &v, to, tx, now()).await, Ok(polling::FollowUp::Done));
    assert_eq!((row(&o, tx).1, logs(&o, from), logs(&o, to)), (4, 0, 1), "abandoned and logged under the new owner");
}

#[tokio::test(flavor = "current_thread")]
async fn an_unknown_order_moved_across_a_poll_is_never_dropped() {
    let (_d, o, s, from, to) = moved_setup();
    let tx = seed::insert_tx(&o.primary, &s, from, &open_market("2026-09-29 10:00:00", "OTX-UN"));
    let db = o.primary.path().unwrap().to_string();
    let pending = json!({ "status": "pending", "vol": "60", "price": "0", "vol_exec": "0", "cost": "0", "oflags": "viqc", "descr": { "ordertype": "market" } });
    let v = FakeVenue::new().order("OTX-UN", pending).on_query(move || rewrite(&db, tx, from, to));
    assert_eq!(polling::follow_up(&o.primary, &v, from, tx, now()).await, Ok(polling::FollowUp::OwnerChanged(to)), "kept, not Done");
    // Moved before a poll for the old owner even starts: still handed to the new owner, without asking the venue.
    let asked = v.calls("/0/private/QueryOrders");
    assert_eq!(polling::follow_up(&o.primary, &v, from, tx, now()).await, Ok(polling::FollowUp::OwnerChanged(to)));
    assert_eq!(v.calls("/0/private/QueryOrders"), asked);
    let v = v.order("OTX-UN", closed_raw("50000", "0.0012", "60"));
    assert_eq!(polling::follow_up(&o.primary, &v, to, tx, now()).await, Ok(polling::FollowUp::Done));
    assert_eq!(row(&o, tx).1, 2);
}

#[tokio::test(flavor = "current_thread")]
async fn terminal_refresh_keeps_confirmed_execution_when_the_answer_has_no_positive_fill() {
    for status in ["open", "pending", "closed", "canceled"] {
        let (_d,o,s,b)=setup(json!({}));
        let tx=seed::insert_tx(&o.primary,&s,b,&TxSpec {external_status:Some(3),amount_exec:Some("0.001"),
            quote_amount_exec:Some("50"),..open_market("2026-09-01 10:00:00","LATE")});
        let v=FakeVenue::new().order("LATE",json!({"status":status,"vol":"0.002","vol_exec":"0","cost":"0","price":"0","oflags":"",
            "descr":{"type":"buy","ordertype":"market"}}));
        polling::refresh_terminal(&o.primary,&v,b,tx,now()).await.unwrap();
        let row=o.primary.query_row("SELECT external_status,amount_exec,quote_amount_exec FROM transactions WHERE id=?1",[tx],
            |r|Ok((r.get::<_,i64>(0)?,r.get::<_,f64>(1)?,r.get::<_,f64>(2)?))).unwrap();
        assert_eq!(row,(3,0.001,50.0),"{status}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn terminal_refresh_does_not_turn_missing_execution_into_zero() {
    let (_d,o,s,b)=setup(json!({}));
    let tx=seed::insert_tx(&o.primary,&s,b,&TxSpec {external_status:Some(2),..open_market("2026-09-01 10:00:00","LATE")});
    let v=FakeVenue::new().order("LATE",closed_raw("0","0","0"));
    polling::refresh_terminal(&o.primary,&v,b,tx,now()).await.unwrap();
    let row=o.primary.query_row("SELECT amount_exec,quote_amount_exec FROM transactions WHERE id=?1",[tx],
        |r|Ok((r.get::<_,Option<f64>>(0)?,r.get::<_,Option<f64>>(1)?))).unwrap();
    assert_eq!(row,(None,None));
}

#[tokio::test(flavor = "current_thread")]
async fn terminal_refresh_uses_binances_single_order_lookup() {
    use deltabadger::venue::{binance::BinanceVenue, http::ScriptedTransport};
    let (_d,o,s,b)=setup(json!({}));
    let tx=seed::insert_tx(&o.primary,&s,b,&TxSpec {external_status:Some(3),amount_exec:Some("0.001"),
        ..open_market("2026-09-01 10:00:00","BTCUSDT-28457")});
    o.primary.execute("UPDATE transactions SET side=1,transaction_type='LIQUIDATION' WHERE id=?1",[tx]).unwrap();
    let t=ScriptedTransport::from_script(&json!({
        "GET /api/v3/order":[{"status":200,"body":{"symbol":"BTCUSDT","orderId":28457,"price":"64000","origQty":"0.002",
            "origQuoteOrderQty":"128","executedQty":"0.001","cummulativeQuoteQty":"64","status":"CANCELED","type":"MARKET","side":"SELL"}}],
        "GET /api/v3/myTrades":[{"status":200,"body":[{"symbol":"BTCUSDT","id":7,"orderId":28457,"price":"64000","qty":"0.001",
            "quoteQty":"64","commission":"0","commissionAsset":"BTC","isBuyer":false,"isMaker":false}]}]
    }));
    let v=BinanceVenue::new(t.clone(),"https://api.binance.com","s");
    polling::refresh_terminal(&o.primary,&v,b,tx,now()).await.unwrap();
    assert_eq!(t.requests().iter().map(|r|r.path.clone()).collect::<Vec<_>>(),["/api/v3/order","/api/v3/myTrades"]);
    let row=o.primary.query_row("SELECT external_status,amount_exec,quote_amount_exec,price,amount FROM transactions WHERE id=?1",[tx],
        |r|Ok((r.get::<_,i64>(0)?,r.get::<_,f64>(1)?,r.get::<_,f64>(2)?,r.get::<_,f64>(3)?,r.get::<_,f64>(4)?))).unwrap();
    assert_eq!(row,(3,0.001,64.0,50000.0,0.0012));
}

// ---- a replaced key (polling::UNVERIFIED_KEY): an order the new key's account does not know is cancelled in the bot

fn mark(o: &store::Opened, bot_id: i64, ids: &[i64]) {
    o.primary.execute("UPDATE bots SET transient_data = json_set(transient_data, '$.rust_orders_unverified', json(?2)) WHERE id = ?1", rusqlite::params![bot_id, json!(ids).to_string()]).unwrap();
}
fn marked(o: &store::Opened, bot_id: i64) -> serde_json::Value { bot(o, bot_id).transient.get("rust_orders_unverified").cloned().unwrap_or(serde_json::Value::Null) }
fn open_limit(created: &str, id: &str, exec: &'static str) -> TxSpec {
    TxSpec { external_status: Some(1), order_type: 1, quote_amount: None, amount_exec: Some(exec), quote_amount_exec: Some("0"), ..open_market(created, id) }
}
fn lines(o: &store::Opened, event: &str) -> Vec<serde_json::Value> {
    let mut s = o.primary.prepare("SELECT details FROM bot_activity_logs WHERE event = ?1 ORDER BY id").unwrap();
    s.query_map([event], |r| r.get::<_, String>(0)).unwrap().map(|d| serde_json::from_str(&d.unwrap()).unwrap()).collect()
}

#[tokio::test(flavor = "current_thread")]
async fn a_marked_order_unknown_to_the_new_key_is_abandoned_at_once_with_one_line() {
    let (_d, o, s, b) = setup(json!({ "missed_quote_amount": "100.0" }));
    let a = seed::insert_tx(&o.primary, &s, b, &open_limit("2026-09-29 10:00:00", "OTX-A", "0.0004"));
    let z = seed::insert_tx(&o.primary, &s, b, &open_limit("2026-09-29 11:00:00", "OTX-Z", "0"));
    let young = seed::insert_tx(&o.primary, &s, b, &open_limit("2026-09-29 12:00:00", "OTX-NEW", "0"));
    mark(&o, b, &[a, z]);
    // QueryOrders does not know either (omitted); the whole trades history has none of them.
    let v = FakeVenue::from_script(&json!({ "http": { "/0/private/TradesHistory": [{ "error": [], "result": { "count": 0, "trades": {} } }] } }));
    polling::sweep(&o.primary, &v, &bot(&o, b), now()).await.unwrap();
    let row = |id: i64| -> (i64, f64) { o.primary.query_row("SELECT external_status, amount_exec FROM transactions WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap() };
    assert_eq!((row(a), row(z)), ((4, 0.0004), (4, 0.0)), "abandoned now, the known fill kept");
    assert_eq!(row(young).0, 1, "an order placed under the new key keeps today's rule: young, it waits");
    assert_eq!(lines(&o, "orders_cancelled_new_key"), vec![json!({ "order_ids": "OTX-A, OTX-Z" })]);
    assert!(lines(&o, "order_abandoned").is_empty());
    assert_eq!(marked(&o, b), serde_json::Value::Null, "the set is spent");
    assert_eq!(bot(&o, b).transient["missed_quote_amount"], json!("100.0"), "money follows the abandonment as it always does");
    polling::sweep(&o.primary, &v, &bot(&o, b), now()).await.unwrap();
    assert_eq!(lines(&o, "orders_cancelled_new_key").len(), 1, "once");
}

#[tokio::test(flavor = "current_thread")]
async fn an_order_the_new_key_identified_once_is_never_cancelled_as_the_previous_accounts() {
    let (_d, o, s, b) = setup(json!({}));
    let a = seed::insert_tx(&o.primary, &s, b, &open_limit("2026-09-29 10:00:00", "OTX-A", "0"));
    let other = seed::insert_tx(&o.primary, &s, b, &open_limit("2026-09-29 10:00:00", "OTX-B", "0"));
    mark(&o, b, &[a, other]);
    // OTX-A is answered open; OTX-B is missing and its trades read fails: the sweep fails, A's identification stands.
    let v = FakeVenue::from_script(&json!({ "http": {
        "/0/private/QueryOrders": [{ "error": [], "result": { "OTX-A": { "status": "open", "price": "0", "vol": "0.0012", "vol_exec": "0", "cost": "0", "oflags": "",
            "descr": { "type": "buy", "ordertype": "limit", "price": "50000" } } } }],
        "/0/private/TradesHistory": [{ "error": ["EService:Unavailable"] }] } }));
    assert!(polling::sweep(&o.primary, &v, &bot(&o, b), now()).await.is_err());
    assert_eq!(marked(&o, b), json!([other]));
    // Now both are missing, with an empty history: B is the previous account's, A (seen) is young and waits.
    let v = FakeVenue::from_script(&json!({ "http": { "/0/private/TradesHistory": [{ "error": [], "result": { "count": 0, "trades": {} } }] } }));
    polling::sweep(&o.primary, &v, &bot(&o, b), now()).await.unwrap();
    let ext = |id: i64| -> i64 { o.primary.query_row("SELECT external_status FROM transactions WHERE id = ?1", [id], |r| r.get(0)).unwrap() };
    assert_eq!((ext(a), ext(other)), (1, 4));
}

/// A trades walk that cannot reach back far enough proves nothing: the marked order keeps waiting, as any other would.
#[tokio::test(flavor = "current_thread")]
async fn a_marked_order_beyond_the_trades_walk_reach_keeps_waiting() {
    let (_d, o, s, b) = setup(json!({}));
    let a = seed::insert_tx(&o.primary, &s, b, &open_limit("2026-09-29 10:00:00", "OTX-A", "0"));
    mark(&o, b, &[a]);
    let v = FakeVenue::from_script(&json!({ "http": { "/0/private/TradesHistory": [{ "error": [], "result": { "count": 5000, "trades": {} } }] } }));
    polling::sweep(&o.primary, &v, &bot(&o, b), now()).await.unwrap();
    let ext: i64 = o.primary.query_row("SELECT external_status FROM transactions WHERE id = ?1", [a], |r| r.get(0)).unwrap();
    assert_eq!(ext, 1);
    assert_eq!(marked(&o, b), json!([a]), "still unverified");
}

/// A stopped bot's order is read again by its follow-up: the same rule applies there, and a trade found clears the mark.
#[tokio::test(flavor = "current_thread")]
async fn a_follow_up_cancels_a_marked_order_or_records_its_fill() {
    let (_d, o, s, b) = setup(json!({}));
    let gone = seed::insert_tx(&o.primary, &s, b, &open_limit("2026-09-29 10:00:00", "OTX-G", "0"));
    let filled = seed::insert_tx(&o.primary, &s, b, &open_market("2026-09-29 10:00:00", "OTX-F"));
    mark(&o, b, &[gone, filled]);
    let v = FakeVenue::from_script(&json!({ "http": { "/0/private/TradesHistory": [{ "error": [], "result": { "count": 1, "trades": {
        "T1": { "ordertxid": "OTX-F", "vol": "0.0012", "cost": "60", "fee": "0.156", "type": "buy", "ordertype": "market" } } } }] } }));
    polling::follow_up(&o.primary, &v, b, gone, now()).await.unwrap();
    polling::follow_up(&o.primary, &v, b, filled, now()).await.unwrap();
    let ext = |id: i64| -> i64 { o.primary.query_row("SELECT external_status FROM transactions WHERE id = ?1", [id], |r| r.get(0)).unwrap() };
    assert_eq!((ext(gone), ext(filled)), (4, 2));
    assert_eq!(lines(&o, "orders_cancelled_new_key"), vec![json!({ "order_ids": "OTX-G" })]);
    assert_eq!(marked(&o, b), serde_json::Value::Null);
}

// ---- the owner's rule for a bot that changes account (polling::left_orders): orders left on another account are cancelled
// in the bot, and a late answer from that account writes nothing

fn two_setup() -> (tempfile::TempDir, store::Opened, common::two_accounts::Two) {
    let dir = common::baseline_install();
    let o = store::open(&Paths::from_env(&|_| None, dir.path())).unwrap();
    let two = common::two_accounts::Two::kraken(&o.primary, &seed::cipher());
    (dir, o, two)
}
fn move_to_second(c: &rusqlite::Connection, two: &common::two_accounts::Two) {
    deltabadger::identity::place_bot(c, two.bots[0], two.seeded.user_id, two.seeded.exchange_id, Some(two.accounts[1]), now()).unwrap();
}

/// A poll that read account 1's order before the bot moved to account 2, and is answered after: the order was cancelled in
/// the bot by the move, and the old account's answer (a fill) writes nothing.
#[tokio::test(flavor = "current_thread")]
async fn a_poll_paused_across_the_move_writes_nothing() {
    let (_d, o, two) = two_setup();
    let c = &o.primary;
    let tx = two.order(c, 0, "OTX-P", 0, Some(1));
    let path = c.path().unwrap().to_string();
    let (bot, user, exchange, second) = (two.bots[0], two.seeded.user_id, two.seeded.exchange_id, two.accounts[1]);
    let v = FakeVenue::new().order("OTX-P", closed_raw("50000", "0.0012", "60")).on_query(move || {
        let other = rusqlite::Connection::open(&path).unwrap();
        deltabadger::identity::place_bot(&other, bot, user, exchange, Some(second), now()).unwrap();
        polling::left_orders(&other, &[bot], second, now()).unwrap();
    });
    let _ = polling::sweep(c, &v, &model::load_bot(c, two.bots[0]).unwrap(), now()).await;
    let (ext, exec): (i64, Option<f64>) = c.query_row("SELECT external_status, amount_exec FROM transactions WHERE id = ?1", [tx], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!((ext, exec), (4, None), "cancelled in the bot by the move; the old account's fill is not written");
    assert_eq!(lines(&o, "orders_cancelled_left_account").len(), 1);
}

/// A KuCoin row's hold on its bot (an obligation, or an adopted row's unproven route) ends with the order cancelled in
/// the bot; the order kept on the account the bot moves to keeps its own.
#[test]
fn an_order_left_on_another_account_no_longer_holds_its_bot() {
    let (_d, o, two) = two_setup();
    let c = &o.primary;
    let bot = two.bots[0];
    let unresolved = two.order(c, 0, "OTX-U", 0, Some(1));
    let adopted = two.order(c, 0, "OTX-O", 0, Some(1));
    let at = now();
    deltabadger::app_config::set_plain(c, &format!("{}{adopted}", deltabadger::engine::reconcile::ORIGIN), r#"{"origin":"unproven"}"#, at).unwrap();
    assert_eq!(deltabadger::engine::reconcile::barrier(c, bot).unwrap().map(|b| b.0), Some(adopted), "the unproven route holds the bot");
    deltabadger::app_config::set_plain(c, &format!("{}{unresolved}", deltabadger::engine::reconcile::UNRESOLVED), r#"{"why":"x"}"#, at).unwrap();
    assert_eq!(deltabadger::engine::reconcile::barrier(c, bot).unwrap().map(|b| b.0), Some(unresolved));
    move_to_second(c, &two);
    let left = polling::left_orders(c, &[bot], two.accounts[1], at).unwrap();
    assert_eq!(left, vec!["Kraken 1".to_string()]);
    assert_eq!(deltabadger::engine::reconcile::barrier(c, bot).unwrap(), None);
    assert_eq!(lines(&o, "orders_cancelled_left_account"), vec![json!({ "account": "Kraken 1", "destination": "Kraken 2", "order_ids": "OTX-U, OTX-O" })]);
}

/// A poll paused while the bot moves to account 2 and back to account 1: the order the first move cancelled in the bot stays
/// cancelled, whatever account 1's late answer says, and owes no KuCoin obligation.
#[tokio::test(flavor = "current_thread")]
async fn a_poll_paused_across_a_move_and_back_leaves_the_order_cancelled() {
    let (_d, o, two) = two_setup();
    let c = &o.primary;
    let tx = two.order(c, 0, "OTX-B", 0, Some(1));
    let path = c.path().unwrap().to_string();
    let (bot, user, exchange, first, second) = (two.bots[0], two.seeded.user_id, two.seeded.exchange_id, two.accounts[0], two.accounts[1]);
    let v = FakeVenue::new().order("OTX-B", closed_raw("50000", "0.0012", "60")).on_query(move || {
        let other = rusqlite::Connection::open(&path).unwrap();
        polling::left_orders(&other, &[bot], second, now()).unwrap();
        deltabadger::identity::place_bot(&other, bot, user, exchange, Some(second), now()).unwrap();
        deltabadger::identity::place_bot(&other, bot, user, exchange, Some(first), now()).unwrap();
    });
    let _ = polling::sweep(c, &v, &model::load_bot(c, bot).unwrap(), now()).await;
    let (ext, exec): (i64, Option<f64>) = c.query_row("SELECT external_status, amount_exec FROM transactions WHERE id = ?1", [tx], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!((ext, exec), (4, None));
    assert_eq!(deltabadger::engine::reconcile::barrier(c, bot).unwrap(), None);
}
