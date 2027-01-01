//! The OKX spot adapter (venue::okx, PLAN-okx). OKX is Rust-only: no 2.x recordings exist, so the bodies follow OKX's v5
//! documentation (https://www.okx.com/docs-v5/en/) and the plan's decisions (D3-D9, A1-A5, B1-B5).
mod common;
use deltabadger::engine::model::{self, Ticker};
use deltabadger::engine::venue_rules::OKX as RULES;
use deltabadger::v2::BigDec;
use deltabadger::venue::binance::Pairs;
use deltabadger::venue::http::ScriptedTransport;
use deltabadger::venue::okx::{self, OkxVenue, URL};
use deltabadger::venue::{NewOrder, OrderKind, OrderStatus, PriceSide, Side, Venue, VenueError};
use serde_json::{json, Value};

fn bd(s: &str) -> BigDec { BigDec::parse(s).unwrap() }
fn btc_usdt() -> Ticker {
    Ticker { id: 1, ticker: "BTC-USDT".into(), base_code: "BTC".into(), quote_code: "USDT".into(), base_symbol: "BTC".into(), quote_symbol: "USDT".into(),
             exchange_name: "OKX".into(), base_asset_id: 1, quote_asset_id: 2, base_decimals: 8, quote_decimals: 1, price_decimals: 1,
             minimum_base_size: bd("0.00001"), minimum_quote_size: bd("0"), trading_enabled: true, available: true, crypto: true }
}
fn venue(script: Value) -> (ScriptedTransport, OkxVenue<ScriptedTransport>) {
    let t = ScriptedTransport::from_script(&script);
    let mut p = Pairs::default();
    for code in ["BTC", "USDT"] { p.assets.insert(code.into(), code.into()); }
    (t.clone(), OkxVenue::new(t, URL).with_pairs(p))
}
fn ok(body: Value) -> Value { json!([{ "status": 200, "body": body }]) }
fn replies(bodies: &[Value]) -> Value { Value::Array(bodies.iter().map(|b| json!({ "status": 200, "body": b })).collect()) }
fn envelope(data: Value) -> Value { json!({ "code": "0", "msg": "", "data": data }) }
const CL: &str = "5f1c1f3e-2b8f-4c4e-9a59-0d9c3f1b6a01";
const WIRE_CL: &str = "5f1c1f3e2b8f4c4e9a590d9c3f1b6a01";
fn order(kind: OrderKind, quote: bool, volume: &str, side: Side) -> NewOrder {
    NewOrder { pair: "BTC-USDT".into(), side, kind, volume: volume.into(), quote_volume: quote, cl_ord_id: CL.into(),
               deadline: "2026-09-01T10:00:10Z".parse().unwrap(), day: false }
}
fn placed(cl: &str, s_code: &str, s_msg: &str, ord_id: &str) -> Value {
    json!({ "code": if s_code == "0" { "0" } else { "1" }, "msg": "", "data": [{ "clOrdId": cl, "ordId": ord_id, "tag": "", "sCode": s_code, "sMsg": s_msg }] })
}
fn row(state: &str, acc: &str, avg: &str) -> Value {
    json!({ "instId": "BTC-USDT", "ordId": "680800019749904384", "clOrdId": WIRE_CL, "ordType": "market", "side": "buy", "tdMode": "cash",
            "tgtCcy": "quote_ccy", "sz": "100", "px": "", "state": state, "accFillSz": acc, "avgPx": avg, "cTime": "1788256805000", "tradeQuoteCcy": "USDT" })
}
const ID: &str = "BTC-USDT-680800019749904384";

#[tokio::test(flavor = "current_thread")]
async fn a_market_order_names_its_unit_and_is_never_amended() {
    let (t, v) = venue(json!({ "POST /api/v5/trade/order": ok(placed(WIRE_CL, "0", "", "680800019749904384")) }));
    assert_eq!(v.add_order(&order(OrderKind::Market, true, "100", Side::Buy)).await, Ok(ID.into()));
    let sent = &t.requests()[0];
    assert_eq!(sent.body.as_ref().unwrap().to_string(),
               format!(r#"{{"instId":"BTC-USDT","tdMode":"cash","side":"buy","ordType":"market","sz":"100","tgtCcy":"quote_ccy","banAmend":true,"tradeQuoteCcy":"USDT","clOrdId":"{WIRE_CL}"}}"#));
    // A2: the transport's `expTime` is the order's deadline itself.
    assert_eq!(sent.not_after, Some("2026-09-01T10:00:10Z".parse().unwrap()));
    let (t, v) = venue(json!({ "POST /api/v5/trade/order": ok(placed(WIRE_CL, "0", "", "1")) }));
    v.add_order(&order(OrderKind::Market, false, "0.001", Side::Sell)).await.unwrap();
    assert_eq!(t.requests()[0].body.as_ref().unwrap()["tgtCcy"], "base_ccy");
    let (t, v) = venue(json!({ "POST /api/v5/trade/order": ok(placed(WIRE_CL, "0", "", "2")) }));
    v.add_order(&order(OrderKind::Limit { price: "64000.1".into() }, false, "0.001", Side::Buy)).await.unwrap();
    let body = t.requests()[0].body.clone().unwrap();
    assert_eq!((body["ordType"].as_str(), body["px"].as_str(), body.get("tgtCcy")), (Some("limit"), Some("64000.1"), None));
    assert_eq!(body["tradeQuoteCcy"], "USDT", "PLAN-okx-eea D8: the instId's quote, named");
}

/// D4: definitive only for a documented pre-trade refusal of this very order; anything else keeps the intent.
#[tokio::test(flavor = "current_thread")]
async fn only_a_refusal_of_this_very_order_is_definitive() {
    let place = |reply: Value| async move { venue(json!({ "POST /api/v5/trade/order": reply })).1.add_order(&order(OrderKind::Market, true, "100", Side::Buy)).await };
    let Err(VenueError::Rejected(e)) = place(ok(placed(WIRE_CL, "51008", "Order failed. Insufficient USDT balance in account.", ""))).await else { panic!() };
    assert_eq!(RULES.failure_kind(&e), Some("insufficient_funds"));
    assert!(matches!(place(ok(placed(WIRE_CL, "51020", "Your order should meet or exceed the minimum order amount.", ""))).await, Err(VenueError::Rejected(_))));
    // PLAN-okx-eea R3.5: a quote currency OKX's account cannot trade the pair in (51000 on our clOrdId) is a refusal too.
    assert!(matches!(place(ok(placed(WIRE_CL, "51000", "Parameter tradeQuoteCcy error", ""))).await, Err(VenueError::Rejected(_))));
    // A row without our echo, another order's row, a success without an id, an unknown code, a throttle and a 5xx prove nothing.
    for reply in [ok(placed("", "51008", "x", "")), ok(json!({ "code": "50111", "msg": "Invalid OK-ACCESS-KEY", "data": {} })), ok(placed("someoneelse", "51008", "x", "")), ok(placed(WIRE_CL, "0", "", "")), ok(placed(WIRE_CL, "51999", "new", "")),
                  ok(placed(WIRE_CL, "50001", "Service temporarily unavailable", "")), json!([{ "status": 429, "body": { "code": "50011", "msg": "Too Many Requests", "data": [] } }]),
                  json!([{ "status": 503, "body": "<html>" }]), json!([{ "status": 200, "body": "" }]), json!([{ "network": "post_send", "message": "timeout" }])] {
        assert!(matches!(place(reply.clone()).await, Err(VenueError::Ambiguous(_))), "{reply}");
    }
    // An auth refusal in the envelope (no row) is definitive.
    assert!(matches!(place(ok(json!({ "code": "50111", "msg": "Invalid OK-ACCESS-KEY", "data": [] }))).await, Err(VenueError::Rejected(_))));
    // So is an instrument the key may not trade (a Crypto list without it): OKX answers it in the envelope, with no row.
    let restricted = json!({ "code": "50033", "msg": "Instrument restricted. Remove restrictions in your trading permission settings (web only). ", "data": [] });
    assert!(matches!(place(ok(restricted)).await, Err(VenueError::Rejected(_))));
}

/// D6, A4, B4: an order's fill is read, never assumed.
#[test]
fn an_order_reads_its_fill_or_is_unreadable() {
    let o = okx::parse_order(ID, &row("filled", "0.0015", "64000")).unwrap();
    assert_eq!((o.status, o.amount_exec.to_s_f(), o.quote_amount_exec.unwrap().to_s_f(), o.quote_amount.unwrap().to_s_f()), (OrderStatus::Closed, "0.0015".into(), "96.0".into(), "100.0".into()));
    let o = okx::parse_order(ID, &row("canceled", "0.0005", "64000")).unwrap();
    assert_eq!((o.status, o.amount_exec.to_s_f()), (OrderStatus::Cancelled, "0.0005".into()), "a partly filled cancel keeps what filled");
    assert_eq!(okx::parse_order(ID, &row("live", "0", "")).unwrap().status, OrderStatus::Open);
    for bad in [row("filled", "0.0015", ""), row("canceled", "0.0005", "0"), row("canceled", "", ""), row("filled", "0", ""), row("partially_filled", "0", "")] {
        assert!(okx::parse_order(ID, &bad).is_err(), "{bad}");
    }
}

/// D5, A3, B5: recovery finds only the order the intent sent.
#[tokio::test(flavor = "current_thread")]
async fn recovery_finds_only_the_intents_own_order() {
    let intent = json!({ "cl_ord_id": CL, "at": "2026-09-01T10:00:00Z", "deadline": "2026-09-01T10:00:10Z", "limit": false, "side": "buy", "quote_type": true, "volume": "100", "price": "64000" });
    let find = |found: Value| { let intent = intent.clone(); async move {
        venue(json!({ "GET /api/v5/trade/order": ok(found) })).1.recovery_with(&intent, CL, "BTC-USDT", "2026-09-01T10:00:00Z".parse().unwrap()).await } };
    let hit = find(envelope(json!([row("filled", "0.0015", "64000")]))).await.unwrap().unwrap();
    assert_eq!(hit.txid, ID);
    assert_eq!(find(json!({ "code": "51603", "msg": "Order does not exist", "data": [] })).await, Ok(None));
    let edit = |k: &str, v: Value| { let mut r = row("filled", "0.0015", "64000"); r[k] = v; envelope(json!([r])) };
    for (k, v) in [("sz", json!("99")), ("tgtCcy", json!("base_ccy")), ("side", json!("sell")), ("tdMode", json!("cross")), ("tradeQuoteCcy", json!("USDC")),
                   ("cTime", json!("1788256000000")), ("ordType", json!("ioc")), ("tgtCcy", Value::Null), ("clOrdId", json!("other")), ("instId", json!("ETH-USDT"))] {
        assert!(find(edit(k, v.clone())).await.is_err(), "{k} = {v}: the intent stays");
    }
    // An order the owner names is held to the same (its id among them): a client id can be used again.
    let name = |intent: Value, found: Value| async move {
        let r = deltabadger::venue::OrderRef { external_id: ID.into(), record: None };
        venue(json!({ "GET /api/v5/trade/order": ok(found) })).1.named_order(&intent, &r).await };
    assert_eq!(name(intent.clone(), envelope(json!([row("filled", "0.0015", "64000")]))).await.unwrap().unwrap(), hit);
    for (k, v) in [("sz", json!("99")), ("tgtCcy", json!("base_ccy")), ("side", json!("sell")), ("tdMode", json!("cross")), ("tradeQuoteCcy", json!("USDC")), ("cTime", json!("1788256000000")),
                   ("ordType", json!("ioc")), ("clOrdId", json!("other")), ("clOrdId", json!("")), ("instId", json!("ETH-USDT")), ("ordId", json!("1"))] {
        assert!(name(intent.clone(), edit(k, v.clone())).await.is_err(), "{k} = {v}: not the order that was sent");
    }
    let mut limit = intent.clone();
    limit["limit"] = json!(true); limit["quote_type"] = json!(false); limit["volume"] = json!("0.0015");
    let resting = |px: &str| { let mut r = row("live", "0", ""); r["ordType"] = json!("limit"); r["tgtCcy"] = json!(""); r["sz"] = json!("0.0015"); r["px"] = json!(px); envelope(json!([r])) };
    assert!(name(limit.clone(), resting("64000")).await.unwrap().is_some());
    assert!(name(limit, resting("63000")).await.is_err(), "another limit price");
}

/// D5a: an accepted cancel is only a request; `Ok` once the order reads final.
#[tokio::test(flavor = "current_thread")]
async fn a_cancel_ends_only_in_a_final_order() {
    let cancelled = envelope(json!([{ "clOrdId": "", "ordId": "680800019749904384", "sCode": "0", "sMsg": "" }]));
    let (t, v) = venue(json!({ "POST /api/v5/trade/cancel-order": ok(cancelled.clone()), "GET /api/v5/trade/order": ok(envelope(json!([row("canceled", "0", "")]))) }));
    assert_eq!(v.cancel(ID).await, Ok(()));
    assert_eq!(t.requests()[0].body.as_ref().unwrap().to_string(), r#"{"instId":"BTC-USDT","ordId":"680800019749904384"}"#);
    let (_, v) = venue(json!({ "POST /api/v5/trade/cancel-order": ok(cancelled), "GET /api/v5/trade/order": ok(envelope(json!([row("live", "0", "")]))) }));
    assert!(matches!(v.cancel(ID).await, Err(VenueError::Transient(_))));
    // 51400: already over (filled), then read.
    let (_, v) = venue(json!({ "POST /api/v5/trade/cancel-order": ok(json!({ "code": "1", "msg": "", "data": [{ "ordId": "680800019749904384", "sCode": "51400", "sMsg": "Cancellation failed" }] })),
                               "GET /api/v5/trade/order": ok(envelope(json!([row("filled", "0.0015", "64000")]))) }));
    assert_eq!(v.cancel(ID).await, Ok(()));
}

#[tokio::test(flavor = "current_thread")]
async fn prices_balances_and_holdings() {
    let ticker = envelope(json!([{ "instId": "BTC-USDT", "last": "64000.1", "askPx": "64000.2", "bidPx": "64000.0" }]));
    let (_, v) = venue(json!({ "GET /api/v5/market/ticker": ok(ticker) }));
    assert_eq!(v.price(&btc_usdt(), PriceSide::Ask).await, Ok(bd("64000.2")));
    assert_eq!(v.price(&btc_usdt(), PriceSide::Bid).await, Ok(bd("64000.0")));
    // A5: OKX's documented balance shape in a margin mode: eq and availBal carry unrealized P&L; holdings are cash.
    let detail = |upl: &str, eq: &str| json!({ "code": "0", "msg": "", "data": [{ "details": [{ "ccy": "USDT", "cashBal": "1000", "ordFrozen": "100",
        "availBal": "900", "frozenBal": "100", "eq": eq, "upl": upl }] }] });
    let a = okx::trading_holdings(&detail("0", "1000")).unwrap();
    let b = okx::trading_holdings(&detail("-7.5456", "1142.4544")).unwrap();
    assert_eq!(a, b, "a derivatives P&L never moves spot units");
    assert_eq!(a, vec![("USDT".into(), bd("900"), bd("100"))]);
    let (_, v) = venue(json!({ "GET /api/v5/account/balance": ok(detail("0", "1000")) }));
    assert_eq!(v.settled_quote_balance(&btc_usdt(), || unreachable!()).await, Ok(bd("900")), "spendable is availBal");
}

#[tokio::test(flavor = "current_thread")]
async fn candles_page_back_from_now() {
    let page = |from: i64, n: i64| envelope(Value::Array((0..n).map(|i| json!([(from - i * 60_000).to_string(), "1", "2", "0.5", "1.5", "10", "0", "0", "1"])).collect()));
    let start: chrono::DateTime<chrono::Utc> = chrono::DateTime::from_timestamp_millis(1_788_200_000_000 - 400 * 60_000).unwrap();
    let (t, v) = venue(json!({ "GET /api/v5/market/history-candles": replies(&[page(1_788_200_000_000, 300), page(1_788_200_000_000 - 300 * 60_000, 300)]) }));
    let got = v.candles(&btc_usdt(), start, deltabadger::engine::candles::Timeframe::Minute).await.unwrap();
    assert_eq!(t.requests().len(), 2, "the second page reaches the start");
    assert_eq!(got.len(), 401);
    assert!(got.windows(2).all(|w| w[0].at < w[1].at));
    assert!(t.requests()[1].query.iter().any(|(k, v)| *k == "after" && v == &(1_788_200_000_000i64 - 299 * 60_000).to_string()));
    assert!(t.requests()[0].query.iter().any(|(k, v)| *k == "bar" && v == "1m"));
}

/// D13: only a pair stepping by 10^-n is tradable.
#[test]
fn the_catalogue_trades_only_decimal_steps() {
    let p = |inst: &str, lot: &str, tick: &str, state: &str| json!({ "instId": inst, "baseCcy": inst.split('-').next().unwrap(), "quoteCcy": "USDT",
        "minSz": "0.00001", "maxLmtSz": "9999999999", "lotSz": lot, "tickSz": tick, "state": state });
    let rows = deltabadger::venue::catalogue::parse_okx(&envelope(json!([p("BTC-USDT", "0.00000001", "0.1", "live"), p("XYZ-USDT", "0.05", "0.1", "live"),
        p("TEN-USDT", "10", "0.1", "live"), p("OLD-USDT", "1", "0.1", "suspend"), json!({ "instId": "", "baseCcy": "", "quoteCcy": "" })]))).unwrap();
    let enabled: Vec<(String, bool)> = rows.iter().map(|r| (r["ticker"].as_str().unwrap().to_string(), r["trading_enabled"].as_bool().unwrap())).collect();
    assert_eq!(enabled, [("BTC-USDT".into(), true), ("XYZ-USDT".into(), false), ("TEN-USDT".into(), false), ("OLD-USDT".into(), false)]);
    assert_eq!((rows[0]["base_decimals"].as_i64(), rows[0]["price_decimals"].as_i64(), rows[0]["minimum_base_size"].as_str()), (Some(8), Some(1), Some("0.00001")));
    assert!(deltabadger::venue::catalogue::parse_okx(&json!({ "code": "50011", "msg": "Too Many Requests", "data": [] })).is_err());
}

/// D11: the key check reads /account/config.
#[tokio::test(flavor = "current_thread")]
async fn the_key_check_reads_permissions_and_account_mode() {
    use deltabadger::web::settings::key_check::{okx_check, OkxCause, Verdict};
    let check = |body: Value, kind: i64| async move {
        let t = ScriptedTransport::from_script(&json!({ "GET /api/v5/account/config": ok(body) }));
        okx_check(&t, URL, okx::EEA_URL, kind, okx::OkxRegion::Global).await.verdict
    };
    let config = |perm: &str, lv: &str| envelope(json!([{ "uid": "1", "acctLv": lv, "perm": perm, "posMode": "net_mode" }]));
    assert_eq!(check(config("read_only,trade", "1"), 0).await, Verdict::Valid(true));
    assert_eq!(check(config("read_only,trade", "2"), 0).await, Verdict::Valid(true));
    assert_eq!(check(config("read_only", "1"), 0).await, Verdict::Permissions { missing: vec!["trade".into()], forbidden: vec![] });
    assert_eq!(check(config("read_only,trade", "3"), 0).await, Verdict::Okx(OkxCause::Mode));
    assert_eq!(check(config("read_only,trade", "4"), 0).await, Verdict::Okx(OkxCause::Mode));
    assert_eq!(check(config("read_only", "4"), 2).await, Verdict::Valid(true), "reading works in every mode");
    // R4.2: no acctLv (or an unknown one) is an unreadable config, never the mode message.
    for body in [envelope(json!([{ "uid": "1", "perm": "read_only,trade" }])), config("read_only,trade", "9")] {
        assert_eq!(check(body, 0).await, Verdict::Failure("OKX sent an unreadable account configuration".into()));
    }
    assert!(matches!(check(json!({ "code": "50011", "msg": "Too Many Requests", "data": [] }), 0).await, Verdict::Failure(_)), "no verdict");
}

/// PLAN-okx-eea D2: the global host first; the EEA host only after 50119, and its answer decides.
#[tokio::test(flavor = "current_thread")]
async fn the_key_check_finds_an_eea_key_on_the_eea_host() {
    use deltabadger::venue::okx::OkxRegion::{Eea, Global};
    use deltabadger::web::settings::key_check::{okx_check, OkxCause, OkxChecked, Verdict};
    let refused = |code: &str, msg: &str| json!({ "status": 401, "body": { "code": code, "msg": msg, "data": [] } });
    let config = |perm: &str| json!({ "status": 200, "body": envelope(json!([{ "uid": "1", "acctLv": "1", "perm": perm }])) });
    let run = |replies: Vec<Value>, kind: i64| async move {
        let t = ScriptedTransport::from_script(&json!({ "GET /api/v5/account/config": replies }));
        let checked: OkxChecked = okx_check(&t, URL, okx::EEA_URL, kind, Global).await;
        let hosts: Vec<String> = t.requests().iter().map(|r| r.base.clone()).collect();
        (checked.verdict.clone(), checked.region(), hosts)
    };
    let both = vec![URL.to_string(), okx::EEA_URL.to_string()];
    let mismatch = || refused("50119", "API key doesn't exist");
    assert_eq!(run(vec![mismatch(), config("read_only,trade")], 0).await, (Verdict::Valid(true), Some(Eea), both.clone()));
    // The EEA host's own failures are its verdict, never a fall back to the global one's.
    let ip = run(vec![mismatch(), refused("50110", "Your IP 203.0.113.7 is not included in your API key's IP whitelist.")], 0).await;
    assert_eq!(ip, (Verdict::Okx(OkxCause::IpNotTrusted(Some("203.0.113.7".parse().unwrap()))), None, both.clone()));
    assert_eq!(run(vec![mismatch(), config("read_only")], 0).await, (Verdict::Permissions { missing: vec!["trade".into()], forbidden: vec![] }, Some(Eea), both.clone()));
    let (timeout, region, hosts) = run(vec![mismatch(), json!({ "network": "post_send", "message": "timeout" })], 0).await;
    assert!(matches!(timeout, Verdict::Failure(_)) && region.is_none() && hosts == both, "no verdict");
    // An invalid key on the global host is invalid: an EEA key there answers 50119 (seen live), so no other host is asked.
    assert_eq!(run(vec![refused("50111", "Invalid OK-ACCESS-KEY")], 0).await, (Verdict::Valid(false), None, vec![URL.to_string()]));
    assert_eq!(run(vec![mismatch(), mismatch()], 0).await, (Verdict::Okx(OkxCause::Region), None, both.clone()));
    assert_eq!(OkxCause::Region.text(), "OKX didn't recognize this key on okx.com or my.okx.com. Check the key. Keys from app.okx.com (US, Australia) aren't supported.");
    // 50110 and 50101 on the global host decide there: one request.
    assert_eq!(run(vec![refused("50110", "IP not trusted")], 0).await, (Verdict::Okx(OkxCause::IpNotTrusted(None)), None, vec![URL.to_string()]));
    let demo = run(vec![refused("50101", "APIKey does not match current environment.")], 0).await;
    assert_eq!(demo, (Verdict::Okx(OkxCause::Demo), None, vec![URL.to_string()]));
    assert_eq!(OkxCause::Demo.text(), "This is a demo-trading key. Create a key for your live OKX account.");
    assert_eq!(run(vec![config("read_only")], 2).await, (Verdict::Valid(true), Some(Global), vec![URL.to_string()]));
    // R3.1: a host authenticates only with HTTP 2xx, code "0" and a readable config.
    let (v, region, _) = run(vec![json!({ "status": 401, "body": envelope(json!([{ "perm": "read_only", "acctLv": "1" }])) })], 2).await;
    assert!(matches!(v, Verdict::Failure(_)) && region.is_none(), "{v:?}");
    let (v, region, _) = run(vec![json!({ "status": 200, "body": envelope(json!([null])) })], 2).await;
    assert!(matches!(v, Verdict::Failure(_)) && region.is_none(), "{v:?}");
    // A trading config with no (or an unknown) acctLv authenticates nothing.
    for lv in [json!(null), json!("9")] {
        let (v, region, _) = run(vec![json!({ "status": 200, "body": envelope(json!([{ "uid": "1", "acctLv": lv, "perm": "read_only,trade" }])) })], 0).await;
        assert!(matches!(v, Verdict::Failure(_)) && region.is_none(), "{v:?}");
    }
    // A throttle or a server error is no verdict whatever code it carries, and asks no other host.
    let status = |status: u16, code: &str| json!({ "status": status, "body": { "code": code, "msg": "x", "data": [] } });
    let (v, region, hosts) = run(vec![status(429, "50119")], 0).await;
    assert!(matches!(v, Verdict::Failure(_)) && region.is_none() && hosts == vec![URL.to_string()], "{v:?} {hosts:?}");
    let (v, region, hosts) = run(vec![mismatch(), status(503, "50111")], 0).await;
    assert!(matches!(v, Verdict::Failure(_)) && region.is_none() && hosts == both, "{v:?} {hosts:?}");
}

/// A stored EEA key is asked on the EEA host first: the global host timing out never takes it out of sync; EEA's 50119
/// asks the global host as discovery asks EEA.
#[tokio::test(flavor = "current_thread")]
async fn a_stored_eea_key_is_asked_on_its_own_host_first() {
    use deltabadger::venue::okx::OkxRegion::{Eea, Global};
    use deltabadger::venue::http::{HttpRequest, HttpResponse, Transport, TransportError};
    use deltabadger::web::settings::key_check::{okx_check, Verdict};
    #[derive(Clone, Default)]
    struct GlobalTimesOut(std::rc::Rc<std::cell::RefCell<Vec<String>>>);
    impl Transport for GlobalTimesOut {
        async fn send(&self, r: &HttpRequest) -> Result<HttpResponse, TransportError> {
            self.0.borrow_mut().push(r.base.clone());
            if r.base == URL { return Err(TransportError::MaybeSent("timeout".into())); }
            Ok(HttpResponse { status: 200, body: envelope(json!([{ "uid": "1", "acctLv": "1", "perm": "read_only,trade" }])).to_string() })
        }
    }
    let t = GlobalTimesOut::default();
    let checked = okx_check(&t, URL, okx::EEA_URL, 0, Eea).await;
    assert_eq!((checked.verdict.clone(), checked.region(), t.0.borrow().clone()), (Verdict::Valid(true), Some(Eea), vec![okx::EEA_URL.to_string()]));
    let t = ScriptedTransport::from_script(&json!({ "GET /api/v5/account/config": [
        { "status": 401, "body": { "code": "50119", "msg": "x", "data": [] } },
        { "status": 200, "body": envelope(json!([{ "uid": "1", "acctLv": "1", "perm": "read_only,trade" }])) }] }));
    let checked = okx_check(&t, URL, okx::EEA_URL, 0, Eea).await;
    let hosts: Vec<String> = t.requests().iter().map(|r| r.base.clone()).collect();
    assert_eq!((checked.verdict.clone(), checked.region(), hosts), (Verdict::Valid(true), Some(Global), vec![okx::EEA_URL.to_string(), URL.to_string()]));
}

/// R4.1: 50110 names the IP OKX saw when its message has one, else says which address to add; never other venue text.
#[test]
fn the_untrusted_ip_message_names_the_address_okx_saw() {
    use deltabadger::web::settings::key_check::OkxCause;
    let text = |ip: Option<&str>| OkxCause::IpNotTrusted(ip.map(|ip| ip.parse().unwrap())).text();
    assert_eq!(text(Some("203.0.113.7")), "OKX refused this key from our IP address. Add 203.0.113.7 to the key's Trusted IP addresses.");
    assert_eq!(text(Some("2001:db8::1")), "OKX refused this key from our IP address. Add 2001:db8::1 to the key's Trusted IP addresses.");
    assert_eq!(text(None), "OKX refused this key from our IP address. Add the public IP address Deltabadger uses to reach OKX to the key's Trusted IP addresses.");
}

/// An OKX bot with one placement intent begun (not yet sent), on a venue whose answers the test scripts.
fn okx_intent() -> (tempfile::TempDir, deltabadger::store::Opened, model::Bot, ScriptedTransport, OkxVenue<ScriptedTransport>, deltabadger::engine::placement::Intent) {
    use common::seed::{self, BotSpec};
    use deltabadger::engine::{amount::{self, Sizing}, placement, FixedClock};
    let at: chrono::DateTime<chrono::Utc> = "2026-10-30T12:00:00Z".parse().unwrap();
    let dir = common::baseline_install();
    let o = deltabadger::store::open(&deltabadger::store::Paths::from_env(&|_| None, dir.path())).unwrap();
    let s = seed::seed_kraken(&o.primary, &seed::cipher());
    o.primary.execute("DELETE FROM exchanges WHERE type = 'Exchanges::Okx' AND id <> ?1", [s.exchange_id]).unwrap();
    o.primary.execute("UPDATE exchanges SET type = 'Exchanges::Okx', name = 'OKX' WHERE id = ?1", [s.exchange_id]).unwrap();
    o.primary.execute_batch("UPDATE tickers SET ticker = 'BTC-USDT', base = 'BTC'").unwrap();
    let bot = model::load_bot(&o.primary, seed::insert_bot(&o.primary, &s, &BotSpec::weekly(60.0, "2026-09-01 10:00:00"))).unwrap();
    let ticker = model::ticker_for(&o.primary, &bot).unwrap().unwrap();
    let Sizing::Place(plan) = amount::size(&bot, &ticker, &BigDec::from_i64(60), &BigDec::from_i64(50_000), &RULES).unwrap() else { panic!() };
    let t = ScriptedTransport::default();
    t.set_now(at);
    let v = OkxVenue::new(t.clone(), URL);
    let placement::Begun::Intent(intent) = placement::begin_identified(&o.primary, &bot, &plan, v.placement_identity(), &FixedClock(at)).unwrap() else { panic!() };
    (dir, o, bot, t, v, *intent)
}

/// The order row OKX would report for what the adapter POSTed (its size, unit and client id), in `state` with `acc` base
/// filled at `avg`.
fn as_posted(posted: &Value, state: &str, acc: &str, avg: &str) -> Value {
    json!({ "instId": posted["instId"], "ordId": "680800019749904384", "clOrdId": posted["clOrdId"], "ordType": posted["ordType"], "side": posted["side"],
            "tdMode": posted["tdMode"], "tgtCcy": posted["tgtCcy"], "sz": posted["sz"], "px": "", "state": state, "accFillSz": acc, "avgPx": avg,
            "cTime": "1793361600000", "tradeQuoteCcy": "USDT" })
}

/// An OKX bot holding one placed market buy, its reversal cancel entry and its registered reserve (as reversal::record writes
/// them); and the body it POSTed.
async fn placed_buy() -> (tempfile::TempDir, deltabadger::store::Opened, model::Bot, ScriptedTransport, OkxVenue<ScriptedTransport>, i64, Value) {
    use deltabadger::engine::{placement, reversal, FixedClock};
    let at: chrono::DateTime<chrono::Utc> = "2026-10-30T12:00:00Z".parse().unwrap();
    let (dir, o, bot, t, v, intent) = okx_intent();
    let wire = okx::client_order_id(&intent.cl_ord_id).unwrap();
    t.reply("POST /api/v5/trade/order", 200, placed(&wire, "0", "", "680800019749904384"));
    assert!(matches!(placement::send_recorded(&o.primary, &v, &bot, &intent, &FixedClock(at)).await.unwrap(), placement::Sent::Accepted(_)));
    let posted = t.requests()[0].body.clone().unwrap();
    let id: i64 = o.primary.query_row("SELECT id FROM transactions WHERE external_id = ?1", [ID], |r| r.get(0)).unwrap();
    o.primary.execute(&format!("UPDATE bots SET transient_data = json_set(transient_data, '$.{}', json(?1), '$.{}', json(?2)) WHERE id = ?3", reversal::CANCELS, reversal::RESERVE_PENDING),
                      rusqlite::params![json!([{ "id": id, "registered": true, "sent": false }]).to_string(), json!([id]).to_string(), bot.id]).unwrap();
    (dir, o, bot, t, v, id, posted)
}

/// PLAN-okx B1: an OKX reversal's cancel ends only in the order's final state, booked in the same write that ends the
/// cancel entry and settles the reserve (no restart can find the entry gone and the fill unbooked); until then both stay.
/// The 60 USDT buy filled 32 USDT before its cancel: exactly 28 return, once.
#[tokio::test(flavor = "current_thread")]
async fn a_reversal_cancel_books_the_final_state_in_the_write_that_ends_it() {
    use deltabadger::engine::reversal;
    let now: chrono::DateTime<chrono::Utc> = "2026-10-30T12:05:00Z".parse().unwrap();
    let (dir, o, bot, t, v, id, posted) = placed_buy().await;
    let c = rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap();
    let work = |c: &rusqlite::Connection| reversal::work(&model::load_bot(c, bot.id).unwrap());
    let carry = |c: &rusqlite::Connection| model::load_bot(c, bot.id).unwrap().transient["missed_quote_amount"].as_str().map(bd)
        .or_else(|| model::load_bot(c, bot.id).unwrap().transient["missed_quote_amount"].as_f64().map(|f| bd(&f.to_string()))).unwrap_or_else(BigDec::zero);
    let before = carry(&c);
    let cancelled = envelope(json!([{ "clOrdId": "", "ordId": "680800019749904384", "sCode": "0", "sMsg": "" }]));
    // Accepted, but the order still reads live: the entry and the reserve stay.
    t.reply("POST /api/v5/trade/cancel-order", 200, cancelled);
    t.reply("GET /api/v5/trade/order", 200, envelope(json!([as_posted(&posted, "live", "0", "")])));
    assert!(reversal::cancel_captured(&o.primary, &deltabadger::venue::Handle::for_bot(&v, &o.primary, &bot).unwrap(), bot.id, now).await.unwrap().is_empty());
    assert_eq!(work(&c), (vec![id], vec![id]));
    assert_eq!(carry(&c), before);
    // A repeat OKX answers with a 504 while the order reads cancelled with 32 USDT filled: booked with the entry's end.
    let t2 = ScriptedTransport::default();
    t2.reply("POST /api/v5/trade/cancel-order", 504, json!("<html>gateway timeout</html>"));
    t2.reply("GET /api/v5/trade/order", 200, envelope(json!([as_posted(&posted, "canceled", "0.00064", "50000")])));
    let v2 = OkxVenue::new(t2, URL);
    assert_eq!(reversal::cancel_captured(&c, &deltabadger::venue::Handle::for_bot(&v2, &c, &bot).unwrap(), bot.id, now).await.unwrap(), vec![id]);
    let (status, exec): (Option<i64>, Option<f64>) = c.query_row("SELECT external_status, amount_exec FROM transactions WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!((status, exec), (Some(3), Some(0.00064)), "the partial fill is booked");
    assert_eq!(work(&c), (vec![], vec![]), "the entry ended and the reserve settled, together");
    assert_eq!(&carry(&c) - &before, bd("28"), "60 reserved, 32 spent");
    assert!(reversal::cancel_captured(&c, &deltabadger::venue::Handle::for_bot(&v2, &c, &bot).unwrap(), bot.id, now).await.unwrap().is_empty());
    assert_eq!(&carry(&c) - &before, bd("28"), "credited once");
}

/// D5/A3 through the engine: a POST whose answer is lost leaves the intent; a lookup that finds another order under the
/// same client id, or none (51603: absence proves nothing on OKX), keeps it across a reopen, and nothing is sent again.
#[tokio::test(flavor = "current_thread")]
async fn a_lost_placement_is_recovered_only_by_its_own_order_and_never_resent() {
    use deltabadger::engine::{placement, FixedClock};
    let at: chrono::DateTime<chrono::Utc> = "2026-10-30T12:00:00Z".parse().unwrap();
    let (dir, o, bot, t, v, intent) = okx_intent();
    let _ = &o;
    t.network("POST /api/v5/trade/order", "post_send", "connection reset");
    assert!(matches!(placement::send_recorded(&o.primary, &v, &bot, &intent, &FixedClock(at)).await.unwrap(), placement::Sent::Ambiguous(_)));
    let posted = t.requests()[0].body.clone().unwrap();
    let posts = |t: &ScriptedTransport| t.requests().iter().filter(|r| r.method == "POST").count();
    let later = FixedClock("2026-10-30T13:00:00Z".parse().unwrap());
    let mut other = as_posted(&posted, "filled", "0.002", "50000");
    other["sz"] = json!("0.002");
    // Each lookup on its own scripted venue (a reopened process), the POST count read across all of them.
    let lookup = |answer: Value| { let t = ScriptedTransport::from_script(&json!({ "GET /api/v5/trade/order": ok(answer) })); (t.clone(), OkxVenue::new(t, URL)) };
    for answer in [envelope(json!([other])), json!({ "code": "51603", "msg": "Order does not exist", "data": [] })] {
        let c = rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap();
        let bot = model::load_bot(&c, bot.id).unwrap();
        let (t2, v2) = lookup(answer.clone());
        assert!(matches!(placement::recover_since(&c, &v2, &bot, &later, at).await.unwrap(), placement::Recovery::Pending), "{answer}");
        assert!(model::load_bot(&c, bot.id).unwrap().rust_placement().is_some(), "the intent stays: {answer}");
        assert_eq!((posts(&t), posts(&t2)), (1, 0), "never sent again");
    }
    // Its own order, as POSTed, is recorded.
    let c = rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap();
    let (t2, v2) = lookup(envelope(json!([as_posted(&posted, "filled", "0.0012", "50000")])));
    let got = placement::recover_since(&c, &v2, &model::load_bot(&c, bot.id).unwrap(), &later, at).await.unwrap();
    assert!(matches!(got, placement::Recovery::Recorded(_)), "{got:?}");
    assert_eq!((posts(&t), posts(&t2)), (1, 0));
}

/// An OKX key (the Alpaca seed's, its exchange made OKX), and its credentials as stored.
fn okx_key() -> (tempfile::TempDir, deltabadger::store::Opened, common::seed::Seeded) {
    let (dir, o, s) = common::install_alpaca();
    o.primary.execute("DELETE FROM exchanges WHERE type = 'Exchanges::Okx' AND id <> ?1", [s.exchange_id]).unwrap();
    o.primary.execute("UPDATE exchanges SET type = 'Exchanges::Okx', name = 'OKX' WHERE id = ?1", [s.exchange_id]).unwrap();
    o.primary.execute("UPDATE api_keys SET passphrase = ?1 WHERE id = ?2", rusqlite::params![common::seed::cipher().encrypt("okx-pass"), s.api_key_id]).unwrap();
    (dir, o, s)
}
fn eea_rows(c: &rusqlite::Connection) -> i64 { c.query_row("SELECT count(*) FROM okx_eea_keys", [], |r| r.get(0)).unwrap() }

/// PLAN-okx-eea D3/D4, R3.3: a global key's stamp is today's; the EEA host changes it (and the credentials say so); replaced
/// material and a deleted key take their row with them; a key of another venue never reads the table.
#[tokio::test(flavor = "current_thread")]
async fn an_okx_keys_host_is_part_of_its_stamp_and_goes_with_its_material() {
    use deltabadger::venue::okx::OkxRegion::{Eea, Global};
    let (dir, o, s) = okx_key();
    let (c, cipher, key) = (&o.primary, common::seed::cipher(), s.api_key_id);
    let today = model::prepared_credential_version(key, &deltabadger::sync::credential_columns(c, key).unwrap());
    let global = model::credential_version_by_id(c, key).unwrap().unwrap();
    assert_eq!(global, today, "Global is today's stamp");
    assert_eq!(deltabadger::sync::credentials(c, &cipher, key).unwrap().okx_region, Global);
    okx::set_key_region(c, key, Eea).unwrap();
    let eea = model::credential_version_by_id(c, key).unwrap().unwrap();
    assert_ne!(eea, global, "EEA is another stamp");
    assert_eq!(eea, global.clone().with_okx_region(Eea));
    assert_eq!(eea.clone().with_okx_region_moved(Eea, Global), global, "the move is its own inverse");
    let held = deltabadger::sync::credentials(c, &cipher, key).unwrap();
    assert_eq!(held.okx_region, Eea);
    // R2.2: a job holding the key read as Global cannot capture its version once the host moved.
    let db = deltabadger::jobs::Db::new(rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap(), cipher.clone());
    assert!(deltabadger::sync::capture_bound_version(&db, key, &held).await.is_ok());
    let stale = deltabadger::crypto::Credentials { okx_region: Global, ..held.clone() };
    assert!(deltabadger::sync::capture_bound_version(&db, key, &stale).await.is_err(), "a host-only change is another credential");
    // Replaced material never inherits the host; the same material written again keeps it.
    let stored = |col: &str| c.query_row(&format!("SELECT {col} FROM api_keys WHERE id = ?1"), [key], |r| r.get::<_, Option<String>>(0)).unwrap();
    let (k, sec) = (stored("key"), stored("secret"));
    deltabadger::identity::write_credential(c, &cipher, key, k.as_deref(), sec.as_deref(), Some(&cipher.encrypt("okx-pass")), chrono::Utc::now()).unwrap();
    assert_eq!(eea_rows(c), 1, "same material");
    deltabadger::identity::write_credential(c, &cipher, key, k.as_deref(), sec.as_deref(), Some(&cipher.encrypt("another-pass")), chrono::Utc::now()).unwrap();
    assert_eq!(eea_rows(c), 0, "a passphrase-only replacement clears the host");
    okx::set_key_region(c, key, Eea).unwrap();
    c.execute("DELETE FROM api_keys WHERE id = ?1", [key]).unwrap();
    assert_eq!(eea_rows(c), 0, "the row goes with its key");
    // R3.3: a database without the table still reads another venue's key as today.
    let (_d2, o2, s2) = common::install_alpaca();
    let other = &o2.primary;
    other.execute_batch("DROP TABLE okx_eea_keys").unwrap();
    let today = model::prepared_credential_version(s2.api_key_id, &deltabadger::sync::credential_columns(other, s2.api_key_id).unwrap());
    assert_eq!(model::credential_version_by_id(other, s2.api_key_id).unwrap().unwrap(), today);
    other.execute("UPDATE exchanges SET type = 'Exchanges::Okx' WHERE id = ?1", [s2.exchange_id]).unwrap();
    assert!(model::credential_version_by_id(other, s2.api_key_id).is_err(), "an OKX key's lookup error propagates");
}

/// PLAN-okx-eea D4: the live venue, the balance sync and the ledger sync of an EEA key send to the EEA host.
#[tokio::test(flavor = "current_thread")]
async fn an_eea_keys_venue_calls_the_eea_host() {
    use deltabadger::venue::okx::OkxRegion::{Eea, Global};
    use deltabadger::venue::VenueFactory;
    let creds = |okx_region| deltabadger::crypto::Credentials { key: "k".into(), secret: "s".into(), passphrase: Some("p".into()), redaction_values: vec![], okx_region };
    for (region, host) in [(Global, URL), (Eea, okx::EEA_URL)] {
        let deltabadger::venue::live::LiveVenue::Okx(v) = deltabadger::venue::alpaca::LiveFactory::new().for_bot(okx::OKX, Some(creds(region))) else { panic!("an OKX venue") };
        assert_eq!(v.placement_identity().unwrap()["host"], host);
    }
    // The ledger sync (the balance sync builds its venue the same way, from the same credentials).
    let (dir, o, s) = okx_key();
    okx::set_key_region(&o.primary, s.api_key_id, Eea).unwrap();
    let held = deltabadger::sync::credentials(&o.primary, &common::seed::cipher(), s.api_key_id).unwrap();
    let db = deltabadger::jobs::Db::new(rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap(), common::seed::cipher());
    // Every request is recorded and refused (an invalid key), so each sync stops at its first.
    #[derive(Clone, Default)]
    struct Hosts(std::rc::Rc<std::cell::RefCell<Vec<String>>>);
    impl deltabadger::venue::http::Transport for Hosts {
        async fn send(&self, r: &deltabadger::venue::http::HttpRequest) -> Result<deltabadger::venue::http::HttpResponse, deltabadger::venue::http::TransportError> {
            self.0.borrow_mut().push(r.base.clone());
            Ok(deltabadger::venue::http::HttpResponse { status: 401, body: r#"{"code":"50111","msg":"Invalid OK-ACCESS-KEY","data":[]}"#.into() })
        }
    }
    let t = Hosts::default();
    let clock = deltabadger::engine::FixedClock("2026-09-20T02:00:00Z".parse().unwrap());
    let _ = deltabadger::sync::okx_ledger::sync(&db, t.clone(), s.api_key_id, &held, &clock).await;
    let ledger = t.0.borrow().len();
    let _ = deltabadger::sync::balances::sync_okx(&db, t.clone(), &deltabadger::sync::balances::NoPrices, s.api_key_id, &held, &clock).await;
    let hosts = t.0.borrow().clone();
    assert!(ledger > 0 && hosts.len() > ledger, "both syncs asked OKX: {hosts:?}");
    assert!(hosts.iter().all(|h| h == okx::EEA_URL), "every request on the EEA host: {hosts:?}");
}

/// PLAN-okx-eea R2.1, R3.2: the background check of a pending EEA key finds its host, saves it with the correct status and
/// returns the version it left, so the run is its own success; a later check that authenticates nowhere leaves the host.
#[tokio::test(flavor = "current_thread")]
async fn the_background_check_records_an_eea_keys_host() {
    use deltabadger::jobs::{Cx, Job, Outcome, Wakers};
    use wiremock::{matchers::{method, path}, Mock, MockServer, ResponseTemplate};
    struct Egress(String);
    impl deltabadger::sync::jobs::Connect for Egress {
        type T = deltabadger::venue::http::ReqwestTransport;
        fn connect(&self, c: &deltabadger::crypto::Credentials) -> deltabadger::venue::alpaca::AlpacaVenue<Self::T> {
            deltabadger::venue::alpaca::AlpacaVenue::new(deltabadger::venue::http::ReqwestTransport::new(deltabadger::venue::http::client(), c.key.clone(), c.secret.clone()),
                                                         deltabadger::venue::alpaca::Urls { trading: self.0.clone(), data: self.0.clone() })
        }
        fn key_check_egress(&self, _: &str, _: Option<String>) -> Result<(String, reqwest::Client), String> { Ok((self.0.clone(), deltabadger::venue::http::client())) }
    }
    let (dir, o, s) = okx_key();
    let (c, key) = (&o.primary, s.api_key_id);
    c.execute("UPDATE api_keys SET status = 0 WHERE id = ?1", [key]).unwrap();
    let server = MockServer::start().await;
    let refused = |code: &str| ResponseTemplate::new(401).set_body_json(json!({ "code": code, "msg": "x", "data": [] }));
    Mock::given(method("GET")).and(path(okx::CONFIG_PATH)).respond_with(refused("50119")).up_to_n_times(1).with_priority(1).mount(&server).await;
    Mock::given(method("GET")).and(path(okx::CONFIG_PATH)).respond_with(ResponseTemplate::new(200).set_body_json(
        envelope(json!([{ "uid": "1", "acctLv": "1", "perm": "read_only,trade" }])))).with_priority(2).mount(&server).await;
    let clock = deltabadger::engine::FixedClock("2026-09-20T02:00:00Z".parse().unwrap());
    let run = |wakers: Wakers| {
        let cx = Cx { db: deltabadger::jobs::Db::new(rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap(), common::seed::cipher()), clock: &clock, wakers };
        let job = deltabadger::sync::jobs::Validator { venues: Egress(server.uri()), key_id: key };
        async move { job.run_attributed(cx, vec![]).await }
    };
    let wakers = Wakers::default();
    let ran = run(wakers.clone()).await;
    assert_eq!(ran.value, Outcome::Done);
    assert_eq!(c.query_row("SELECT status FROM api_keys WHERE id = ?1", [key], |r| r.get::<_, i64>(0)).unwrap(), 1);
    assert_eq!(okx::key_region(c, key).unwrap(), okx::OkxRegion::Eea);
    assert!(model::credential_is_current(c, ran.origin().as_ref().unwrap()).unwrap(), "the run's result is current: recorded as its success");
    assert!(!wakers.pending().iter().any(|(job, _)| job == deltabadger::sync::jobs::API_KEY_VALIDATOR), "no second check");
    // 50110 on the global host (no EEA call) authenticates nowhere: the host stays.
    server.reset().await;
    Mock::given(method("GET")).and(path(okx::CONFIG_PATH)).respond_with(refused("50110")).mount(&server).await;
    run(Wakers::default()).await;
    assert_eq!(okx::key_region(c, key).unwrap(), okx::OkxRegion::Eea, "kept through a check with no host");
    // The stored EEA key is asked on EEA first: one answer, and it stays correct and EEA.
    server.reset().await;
    Mock::given(method("GET")).and(path(okx::CONFIG_PATH)).respond_with(ResponseTemplate::new(200).set_body_json(
        envelope(json!([{ "uid": "1", "acctLv": "1", "perm": "read_only,trade" }])))).mount(&server).await;
    run(Wakers::default()).await;
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    assert_eq!(c.query_row("SELECT status FROM api_keys WHERE id = ?1", [key], |r| r.get::<_, i64>(0)).unwrap(), 1);
    assert_eq!(okx::key_region(c, key).unwrap(), okx::OkxRegion::Eea, "a revalidation on its own host");
    // A trading config without acctLv after the region hop authenticates nothing: a global key stays global.
    okx::set_key_region(c, key, okx::OkxRegion::Global).unwrap();
    server.reset().await;
    Mock::given(method("GET")).and(path(okx::CONFIG_PATH)).respond_with(refused("50119")).up_to_n_times(1).with_priority(1).mount(&server).await;
    Mock::given(method("GET")).and(path(okx::CONFIG_PATH)).respond_with(ResponseTemplate::new(200).set_body_json(
        envelope(json!([{ "uid": "1", "perm": "read_only,trade" }])))).with_priority(2).mount(&server).await;
    run(Wakers::default()).await;
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    assert_eq!(okx::key_region(c, key).unwrap(), okx::OkxRegion::Global, "an unreadable config moves no host");
}
