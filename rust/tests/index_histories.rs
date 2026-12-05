//! B2b: Alpaca index bots whose history holds REBALANCE, LIQUIDATION and REDEPLOY rows, against the 2.x oracle
//! (fixtures/index_histories.json). Each scenario is built as 2.x built it; the clock is
//! the oracle's own instant.
mod common;
use chrono::{DateTime, Utc};
use common::scripted::{ok, script, venue};
use common::seed;
use deltabadger::engine::{accounting, amount, basket, eligibility, model, tick, FixedClock};
use deltabadger::figures::{at::At, db, walk};
use deltabadger::v2::{from_sql, BigDec};
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::BTreeMap;

const SYMBOLS: [&str; 4] = ["AAA", "BBB", "CCC", "DDD"];
const EXTERNAL: [&str; 5] = ["unknown", "open", "closed", "cancelled", "abandoned"];

fn fixture() -> &'static Value {
    static V: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    V.get_or_init(|| serde_json::from_str(include_str!("fixtures/index_histories.json")).unwrap())
}
fn cipher() -> &'static deltabadger::crypto::Cipher {
    static C: std::sync::OnceLock<deltabadger::crypto::Cipher> = std::sync::OnceLock::new();
    C.get_or_init(seed::cipher)
}
fn time(iso: &str) -> DateTime<Utc> { iso.parse().unwrap() }
fn at() -> DateTime<Utc> { time(fixture()["universe"]["at"].as_str().unwrap()) }
fn stored(iso: &str) -> String { deltabadger::codec::format_time(time(iso)) }
fn scenario(name: &str) -> &'static Value {
    fixture()["scenarios"].as_array().unwrap().iter().find(|s| s["name"] == name).unwrap_or_else(|| panic!("{name}"))
}

/// What the engine keeps refusing, and the reason `check` names. 2.x trades on it (RULING-B2B-R1 item 1): its fill is
/// unknown, so the next split could spend the same money twice. A swap pending in its selling or buying phase is admitted
/// since 6b T8, liquidations since 6c-2 and redeploys since 6c-4: the tick stands down as 2.x's does (STOOD_DOWN). An
/// abandoned redeploy counts what it asked for and halts only when this engine's own sweep abandons it, as 2.x's does.
const REFUSED: [(&str, &str); 1] = [("rebalance_abandoned", "abandoned REBALANCE")];
/// 2.x's tick skipped these (dca_skipped_*_pending): no split is computed, nothing is placed.
const STOOD_DOWN: [&str; 10] = ["rebalance_selling", "rebalance_buying", "liquidation_waiting", "liquidation_partly_filled_open",
    "liquidation_unknown", "liquidation_placing_intent", "liquidation_ambiguous", "liquidation_abandoned_unresolved", "redeploy_waiting", "redeploy_ambiguous"];
fn refusal(name: &str) -> Option<&'static str> { REFUSED.iter().find(|(n, _)| *n == name).map(|(_, r)| *r) }

struct Built { _d: tempfile::TempDir, o: deltabadger::store::Opened, id: i64, assets: BTreeMap<String, i64> }

/// The scenario's install: four Alpaca stocks with the oracle's ticker defaults, data-api's ranking of exactly the stored
/// in-index members (cap = target × 10, pure cap weight, so the tick's refresh rewrites nothing), the bot, its members,
/// rows and transient data as IndexOracle#build writes them.
fn build(sc: &Value) -> Built {
    let u = &fixture()["universe"];
    let (d, o, s) = common::install_alpaca();
    let c = &o.primary;
    let mut assets = BTreeMap::new();
    let mut tickers = BTreeMap::new();
    for sym in SYMBOLS {
        let (a, t) = seed::add_alpaca_stock(c, &s, sym);
        assets.insert(sym.to_string(), a);
        tickers.insert(sym.to_string(), t);
    }
    let members = sc["members"].as_array().unwrap();
    let ranked: Vec<&Value> = members.iter().filter(|m| m["in_index"] == true).collect();
    let top: Vec<String> = ranked.iter().map(|m| format!("{}.US", m["symbol"].as_str().unwrap())).collect();
    let caps: serde_json::Map<String, Value> = ranked.iter().map(|m| {
        (format!("{}.US", m["symbol"].as_str().unwrap()), json!((m["target"].as_str().unwrap().parse::<f64>().unwrap() * 10.0).round()))
    }).collect();
    seed::insert_index(c, "nasdaq-100", &top.iter().map(String::as_str).collect::<Vec<_>>(), &Value::Object(caps));
    let id = seed::index_bot(c, &s, "nasdaq-100", 3, 0.0, false);
    let started = stored(u["started_at"].as_str().unwrap());
    c.execute("UPDATE bots SET started_at = ?1, settings_changed_at = NULL, redeploy_declined_offset = ?2 WHERE id = ?3",
              params![started, sc["declined_offset"].as_str().unwrap(), id]).unwrap();
    for m in members {
        let sym = m["symbol"].as_str().unwrap();
        let in_index = m["in_index"] == true;
        c.execute("INSERT INTO bot_index_assets (bot_id, asset_id, ticker_id, target_allocation, in_index, entered_at, exited_at, created_at, updated_at) \
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?6, ?6)",
                  params![id, assets[sym], tickers[sym], m["target"].as_str(), in_index, started, (!in_index).then_some("2026-08-11 15:00:00")]).unwrap();
    }
    for (i, r) in sc["rows"].as_array().unwrap().iter().enumerate() {
        let text = |k: &str| r[k].as_str();
        let status = ["submitted", "failed", "skipped"].iter().position(|s| r["status"] == *s).unwrap() as i64;
        let ext = EXTERNAL.iter().position(|s| r["external_status"] == *s).unwrap() as i64;
        let sym = text("base").unwrap();
        c.execute(
            "INSERT INTO transactions (bot_id, exchange_id, external_id, status, external_status, side, order_type, amount, quote_amount, price, \
             amount_exec, quote_amount_exec, base, quote, base_asset_id, quote_asset_id, bot_interval, bot_quote_amount, transaction_type, \
             error_messages, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?8, ?9, ?10, ?11, ?12, 'USD', ?13, ?14, 'week', 60, ?15, '[]', ?16, ?16)",
            params![id, s.exchange_id, format!("ORD-{}", i + 1), status, ext, i64::from(r["side"] == "sell"), text("amount"), text("quote_amount"),
                    text("price"), text("amount_exec"), text("quote_amount_exec"), sym, assets[sym], s.quote, text("transaction_type"),
                    stored(text("created_at").unwrap())]).unwrap();
    }
    let mut transient = sc["transient"].clone();
    if transient["rebalance_pending"]["sell_transaction_id"] == "last row" {
        let last: i64 = c.query_row("SELECT max(id) FROM transactions WHERE bot_id = ?1", [id], |r| r.get(0)).unwrap();
        transient["rebalance_pending"]["sell_transaction_id"] = json!(last);
    }
    if sc["resolve_abandoned"] == true {
        let mut q = c.prepare("SELECT id FROM transactions WHERE bot_id = ?1 AND transaction_type = 'LIQUIDATION' AND external_status = 4").unwrap();
        let ids: Vec<i64> = q.query_map([id], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        transient["liquidation_resolved_orders"] = json!(ids);
    }
    c.execute("UPDATE bots SET transient_data = ?1 WHERE id = ?2", params![transient.to_string(), id]).unwrap();
    seed::fresh_stock_jobs(c, at());
    Built { _d: d, o, id, assets }
}

fn d(v: Option<BigDec>) -> String { v.unwrap_or_else(BigDec::zero).to_s_f() }

/// The oracle's ask prices, an open market, accepted orders and a funded account.
fn transport() -> deltabadger::venue::http::ScriptedTransport {
    let mut m = json!({
        "GET /v2/clock": [ok(json!({ "timestamp": "2026-08-24T10:00:01-04:00", "is_open": true, "next_open": "2099-01-02T09:30:00-05:00", "next_close": "2099-01-01T16:00:00-05:00" }))],
        "POST /v2/orders": (1..=5).map(|n| json!({ "status": 200, "body": { "id": format!("OTX-{n}"), "status": "accepted" } })).collect::<Vec<_>>(),
        "GET /v2/account": [ok(json!({ "cash": "100000", "buying_power": "200000", "non_marginable_buying_power": "100000" }))],
        "GET /v2/positions": [ok(json!([]))],
    });
    for (sym, ask) in fixture()["universe"]["ask_prices"].as_object().unwrap() {
        m[format!("GET /v2/stocks/{sym}/quotes/latest")] = json!([ok(json!({ "quote": { "ap": ask.as_str().unwrap().parse::<f64>().unwrap(), "bp": 1 } }))]);
    }
    script(m)
}

/// D-REBALANCE-REALISES: the histories whose rebalance sales move a holding's cost or the realised P/L, with this build's
/// realised P/L and each holding's cost. In each a rebalance sale of 0.1 AAA (average cost 100) fetched 15: 5 realised,
/// and the asset bought with it costs the 15 (2.x: the 10 it carried over, nothing realised).
/// (history, realised P/L, [(asset, cost)]).
type Pinned = (&'static str, &'static str, &'static [(&'static str, &'static str)]);
const REALISES: [Pinned; 6] = [
    ("rebalance_completed", "5.0", &[("AAA", "80.0"), ("BBB", "54.0"), ("CCC", "51.0")]),
    ("rebalance_dust_then_regular", "5.0", &[("AAA", "80.0"), ("BBB", "36.0"), ("CCC", "37.5")]),
    ("rebalance_sell_only_completed", "5.0", &[("AAA", "50.0"), ("BBB", "36.0"), ("CCC", "24.0")]),
    // Its later liquidation and scheduled sale realise the rest; BBB's cost keeps the digits of a scheduled sale's release (2.x's rule).
    ("full_cycle", "7.599999999999999999999999999999989", &[("AAA", "80.0"), ("BBB", "46.999999999999999999999999999999989"), ("CCC", "0.0"), ("DDD", "34.0")]),
    ("rebalance_buying", "5.0", &[("AAA", "50.0"), ("BBB", "36.0"), ("CCC", "24.0")]),
    ("rebalance_abandoned", "5.0", &[("AAA", "50.0"), ("BBB", "36.0"), ("CCC", "24.0")]),
];

/// Units per held asset (engine walk and figures walk), and every figure-page book, against `metrics(force: true)`; the
/// redeploy banked/spent against Redeployable. Every scenario, in flight or not: the walk itself is what 2.x walks.
#[test]
fn walks_and_books_match_v2_for_every_index_history() {
    let scenarios = fixture()["scenarios"].as_array().unwrap();
    assert_eq!(scenarios.len(), 42);
    for sc in scenarios {
        let name = sc["name"].as_str().unwrap();
        let b = build(sc);
        let c = &b.o.primary;
        let v2 = &sc["expected"]["walk"];
        let bot = model::load_bot(c, b.id).unwrap();
        let w = basket::walk(c, &bot, at()).unwrap_or_else(|e| panic!("{name}: engine walk {e:?}"));
        for (sym, want) in v2["holdings"].as_object().unwrap() {
            assert_eq!(BigDec::parse(&d(w.amounts.get(&b.assets[sym]).cloned())).unwrap(), BigDec::parse(want["amount"].as_str().unwrap()).unwrap(),
                       "{name}: engine units of {sym}");
        }
        let subject = db::Subject::load(c, b.id).unwrap();
        let m = walk::metrics(c, &subject, At::from_utc(at()).unwrap()).unwrap_or_else(|e| panic!("{name}: figures walk {e:?}"));
        let num = |n: &deltabadger::figures::num::Num| n.to_d().unwrap().to_s_f();
        let symbol_of = |key: &str| -> String {
            let id = m.key_assets.iter().find(|(k, _)| k == key).and_then(|(_, id)| *id).unwrap();
            b.assets.iter().find(|(_, a)| **a == id).map(|(s, _)| s.clone()).unwrap()
        };
        let holdings: BTreeMap<String, Value> = m.asset_breakdown.iter()
            .map(|(k, h)| (symbol_of(k), json!({ "amount": num(&h.amount), "invested": num(&h.quote_invested) }))).collect();
        let walked = m.walked.as_ref().unwrap();
        let mut got = json!({
            "contributed": num(&m.total_quote_amount_invested), "uninvested_cash": num(&m.rebalance_cash), "realised_cash": num(&walked.realised_cash),
            "estimated_proceeds": num(&m.estimated_proceeds), "realised_pnl": num(&m.realised_pnl), "external_sales": walked.external_sales,
            "holdings": holdings,
        });
        let mut want = v2.clone();
        if let Some((_, realised, costs)) = REALISES.iter().find(|(n, ..)| *n == name) {
            // D-REBALANCE-REALISES: the units are 2.x's; each holding's cost and the realised P/L are this build's, pinned,
            // and they account for every unit of money exactly: cost held plus cash held, less what was realised, is what
            // came in.
            assert_eq!(got["realised_pnl"], *realised, "{name}: realised P/L");
            let pinned: BTreeMap<String, Value> = costs.iter().map(|(sym, cost)| (sym.to_string(), json!(cost))).collect();
            let held: BTreeMap<String, Value> = got["holdings"].as_object().unwrap().iter().map(|(sym, h)| (sym.clone(), h["invested"].clone())).collect();
            assert_eq!(held, pinned, "{name}: each holding's cost");
            use deltabadger::figures::dec::Dec;
            let dec = |v: &Value| Dec::parse(v.as_str().unwrap()).unwrap();
            let held = got["holdings"].as_object().unwrap().values().fold(Dec::zero(), |sum, h| (&sum + &dec(&h["invested"])).unwrap());
            assert_eq!((&(&held + &dec(&got["uninvested_cash"])).unwrap() - &dec(&got["realised_pnl"])).unwrap(), dec(&got["contributed"]), "{name}: books balance");
            assert_ne!(got["realised_pnl"], want["realised_pnl"], "{name}: 2.x realised no rebalance sale");
            for books in [&mut got, &mut want] {
                books.as_object_mut().unwrap().remove("realised_pnl");
                for h in books["holdings"].as_object_mut().unwrap().values_mut() { h.as_object_mut().unwrap().remove("invested"); }
            }
        }
        assert_eq!(got, want, "{name}: books");
        let (banked, spent) = accounting::index_redeploy_totals(&db::orders(c, b.id).unwrap()).unwrap();
        // Redeployable#redeploy_spent sums the proceeds the venue reported, so a closed redeploy reporting 0 spends nothing
        // in 2.x; Rust values it at price × units (0.03 × 400) like every buy. The offer is capped at the walk's realised
        // cash, 14.4 on both sides, so it is 2.x's offer; a decline writes 12.0 less (it can only under-offer later).
        let spent_want = if name == "redeploy_zero_quote" { "12.0" } else { sc["expected"]["redeploy"]["spent"].as_str().unwrap() };
        assert_eq!((banked.to_s_f(), spent.to_s_f()), (sc["expected"]["redeploy"]["banked"].as_str().unwrap().into(), spent_want.into()),
                   "{name}: redeploy banked/spent");
        assert_eq!(amount::pending_quote_amount(c, &bot, at().timestamp_micros()).unwrap().to_s_f(), sc["expected"]["pending_quote_amount"], "{name}: carry");
        // D-6C-9: the one offer the engine, the panel and MCP read; 2.x's clamp to zero and its smallest-minimum floor.
        let offer = deltabadger::engine::redeploy::offer(c, &subject, &m).unwrap();
        assert_eq!(BigDec::parse(&offer.to_s_f()).unwrap(), BigDec::parse(sc["expected"]["redeploy"]["offer"].as_str().unwrap()).unwrap(), "{name}: offer");
        // Bot::DeclineRedeployJob: refused while in flight, else the offset that reads the offer as zero now. B2-1/MQ7 above:
        // the zero-quote redeploy is spent at its executed value here, so the offset it writes is 12.0 lower.
        let declined = deltabadger::engine::redeploy::decline(c, b.id, bot.user_id, at()).unwrap();
        let v2_decline = &sc["expected"]["decline"];
        assert_eq!(declined == deltabadger::engine::redeploy::Declined::Declined, v2_decline["result"] == "success", "{name}: decline");
        let offset: String = c.query_row("SELECT CAST(redeploy_declined_offset AS TEXT) FROM bots WHERE id = ?1", [b.id], |r| r.get(0)).unwrap();
        let want = if name == "redeploy_zero_quote" { "14.4" } else { v2_decline["offset"].as_str().unwrap() };
        assert_eq!(BigDec::parse(&offset).unwrap(), BigDec::parse(want).unwrap(), "{name}: declined offset");
    }
}

/// Settled histories pass `check` and the write guard; every in-flight or unknown-fill state is refused by name.
#[test]
fn settled_histories_are_eligible_and_in_flight_ones_refused_by_name() {
    for sc in fixture()["scenarios"].as_array().unwrap() {
        let name = sc["name"].as_str().unwrap();
        let b = build(sc);
        let report = eligibility::check_install(&b.o.primary).unwrap();
        assert!(report.unreadable.is_empty(), "{name}: {:?}", report.unreadable);
        match refusal(name) {
            None => {
                assert!(report.problems.is_empty(), "{name}: {:?}", report.problems);
                assert_eq!(report.eligible, vec![b.id], "{name}");
                let tx = model::immediate(&b.o.primary).unwrap();
                tx.execute("UPDATE bots SET transient_data = json_set(transient_data, '$.unrelated', 'kept') WHERE id = ?1", [b.id]).unwrap();
                eligibility::guard(&tx, cipher(), Some(b.id)).unwrap_or_else(|e| panic!("{name}: {e:?}"));
            }
            Some(reason) => {
                assert!(report.problems.iter().any(|p| p.contains(reason)), "{name}: {reason} not in {:?}", report.problems);
                assert!(report.eligible.is_empty(), "{name}");
            }
        }
    }
}

/// The next tick of every eligible scenario: 2.x's legs exactly (member, BigDecimal quote with its division digits), the
/// orders on the wire, and the rows written. A refused scenario places nothing.
#[tokio::test(flavor = "current_thread")]
async fn next_ticks_match_v2_and_refused_states_place_nothing() {
    for sc in fixture()["scenarios"].as_array().unwrap() {
        let name = sc["name"].as_str().unwrap();
        let b = build(sc);
        let c = &b.o.primary;
        let v2 = &sc["expected"]["tick"];
        let bot = model::load_bot(c, b.id).unwrap();
        let stood_down = STOOD_DOWN.contains(&name);
        assert_eq!(stood_down, v2["activity"].as_array().unwrap().iter().any(|a| matches!(a["event"].as_str(), Some("dca_skipped_rebalance_pending" | "dca_skipped_liquidation_pending" | "dca_skipped_redeploy_pending"))), "{name}");
        if refusal(name).is_none() && !stood_down {
            // The split as get_orders_data computes it, before any rounding.
            let holdings = basket::walk(c, &bot, at()).unwrap().amounts;
            let asks = &fixture()["universe"]["ask_prices"];
            let priced: Vec<basket::Priced> = basket::members(c, &bot, &[]).unwrap().into_iter().map(|member| {
                let ask = BigDec::parse(asks[member.ticker.base_symbol.as_str()].as_str().unwrap()).unwrap();
                basket::Priced { price: amount::order_price(&bot, &member.ticker, &ask, &deltabadger::engine::venue_rules::ALPACA).unwrap(), reference: ask, member }
            }).collect();
            let x = amount::pending_quote_amount(c, &bot, at().timestamp_micros()).unwrap();
            let legs: Vec<Value> = basket::split(&priced, &holdings, &basket::reserved(c, &bot).unwrap(), &x).unwrap().into_iter()
                .map(|l| json!({ "base": l.ticker.base_symbol, "quote_amount": l.quote.to_s_f() })).collect();
            let want: Vec<Value> = v2["orders"].as_array().unwrap().iter().map(|o| json!({ "base": o["base"], "quote_amount": o["quote_amount"] })).collect();
            assert_eq!(json!(legs), json!(want), "{name}: legs");
        }
        // The engine never ticks a refused bot (run.rs ticks check's eligible list); a waiting row would only be polled.
        let waiting: i64 = c.query_row("SELECT count(*) FROM transactions WHERE bot_id = ?1 AND status = 0 AND external_status IN (0, 1)", [b.id], |r| r.get(0)).unwrap();
        if refusal(name).is_some() && waiting > 0 {
            assert!(!eligibility::check_install(c).unwrap().eligible.contains(&b.id), "{name}");
            continue;
        }
        let before: i64 = c.query_row("SELECT coalesce(max(id), 0) FROM transactions", [], |r| r.get(0)).unwrap();
        let t = transport();
        let _ = tick::tick(c, &venue(&t), b.id, &FixedClock(at()), &mut tick::Attempts::default()).await.unwrap();
        let posted: Vec<Value> = t.posted_orders().iter().map(|p| json!({ "symbol": p["symbol"], "side": p["side"], "notional": p["notional"] })).collect();
        if refusal(name).is_some() {
            assert!(posted.is_empty(), "{name}: refused, yet posted {posted:?}");
            continue;
        }
        let wire: Vec<Value> = v2["orders"].as_array().unwrap().iter().map(|o| {
            let q = BigDec::parse(o["submitted_amount"].as_str().unwrap()).unwrap();
            // What is sent: floored to the pair's quote decimals (2), as amount::size sizes it.
            json!({ "symbol": o["base"], "side": o["side"], "notional": format!("{:.2}", q.floor(2).to_f()) })
        }).collect();
        assert_eq!(json!(posted), json!(wire), "{name}: wire");
        let skipped: i64 = c.query_row("SELECT count(*) FROM bot_activity_logs WHERE bot_id = ?1 AND event IN ('dca_skipped_rebalance_pending', 'dca_skipped_liquidation_pending', 'dca_skipped_redeploy_pending')", [b.id], |r| r.get(0)).unwrap();
        assert_eq!(skipped, i64::from(stood_down), "{name}: stand-down");
        let mut q = c.prepare("SELECT base, side, status, external_status, transaction_type, price, amount, quote_amount FROM transactions WHERE id > ?1 ORDER BY id").unwrap();
        let rows: Vec<Value> = q.query_map([before], |r| Ok(json!({
            "base": r.get::<_, String>(0)?, "side": if r.get::<_, i64>(1)? == 1 { "sell" } else { "buy" }, "status": (["submitted", "failed", "skipped"][r.get::<_, usize>(2)?]),
            "external_status": EXTERNAL[r.get::<_, usize>(3)?], "transaction_type": r.get::<_, String>(4)?,
            "price": d(from_sql(r.get_ref(5)?).unwrap()), "amount": d(from_sql(r.get_ref(6)?).unwrap()), "quote_amount": d(from_sql(r.get_ref(7)?).unwrap()),
        }))).unwrap().map(Result::unwrap).collect();
        let want: Vec<Value> = v2["rows"].as_array().unwrap().iter().map(|r| {
            let mut r = r.clone();
            for k in ["price", "amount", "quote_amount"] { r[k] = json!(BigDec::parse(r[k].as_str().unwrap()).unwrap().to_s_f()); }
            r
        }).collect();
        assert_eq!(json!(rows), json!(want), "{name}: rows");
    }
}

/// RULING-B2B-R1 item 2: a special row the venue rejected (status failed, nothing executed) is ignored exactly as 2.x's
/// `submitted` scope ignores it. One that reports an execution anyway is unknown, and refused.
#[test]
fn rejected_special_rows_are_ignored_unless_they_report_an_execution() {
    for name in ["liquidation_rejected", "redeploy_rejected", "rebalance_rejected"] {
        let b = build(scenario(name));
        assert!(eligibility::check_install(&b.o.primary).unwrap().problems.is_empty(), "{name}");
        b.o.primary.execute("UPDATE transactions SET amount_exec = 0.01 WHERE bot_id = ?1 AND status = 1", [b.id]).unwrap();
        let problems = eligibility::check_install(&b.o.primary).unwrap().problems;
        assert!(problems.iter().any(|p| p.contains("rejected LIQUIDATION/REDEPLOY/REBALANCE order(s) reporting an execution")), "{name}: {problems:?}");
    }
}

/// Each B2b refusal holds through a refused tick, the check, a guarded write (rolled back) and a second tick: the failure
/// bookkeeping of the first tick never clears a row-based refusal.
#[tokio::test(flavor = "current_thread")]
async fn each_new_refusal_survives_a_refused_tick_and_rolls_back_a_guarded_write() {
    let cases: [(&str, &str, &str); 4] = [
        ("rebalance_abandoned", "", "abandoned REBALANCE"),
        ("full_cycle", "UPDATE transactions SET transaction_type = 'SWAP' WHERE transaction_type = 'REDEPLOY'", "unsupported transaction type"),
        ("full_cycle", "UPDATE transactions SET side = 1 WHERE transaction_type = 'REDEPLOY'", "REDEPLOY sell"),
        ("full_cycle", "UPDATE transactions SET base_asset_id = NULL WHERE transaction_type = 'LIQUIDATION'", "without base_asset_id"),
    ];
    for (name, sql, reason) in cases {
        let b = build(scenario(name));
        let c = &b.o.primary;
        if !sql.is_empty() { c.execute_batch(sql).unwrap(); }
        for round in 0..2 {
            let t = transport();
            let _ = tick::tick(c, &venue(&t), b.id, &FixedClock(at()), &mut tick::Attempts::default()).await;
            assert!(t.posted_orders().is_empty(), "{reason}: tick {round} posted");
            let problems = eligibility::check_install(c).unwrap().problems;
            assert!(problems.iter().any(|p| p.contains(reason)), "{reason}: round {round}: {problems:?}");
            let tx = model::immediate(c).unwrap();
            tx.execute("UPDATE bots SET transient_data = json_set(transient_data, '$.probe', 'write') WHERE id = ?1", [b.id]).unwrap();
            let refused = eligibility::guard(&tx, cipher(), Some(b.id)).unwrap_err();
            assert!(refused.reason().contains(reason), "{reason}: {refused:?}");
            drop(tx);
            let probe: Option<String> = c.query_row("SELECT json_extract(transient_data, '$.probe') FROM bots WHERE id = ?1", [b.id], |r| r.get(0)).unwrap();
            assert_eq!(probe, None, "{reason}: the guarded write rolled back");
        }
    }
}

/// 6b T8, 6c-2, 6c-4: an Alpaca basket's settled REBALANCE, LIQUIDATION and REDEPLOY rows are read as an index bot's are.
#[test]
fn a_basket_reads_settled_composition_rows() {
    let basket = |name: &str| {
        let b = build(scenario(name));
        b.o.primary.execute("UPDATE bots SET type = 'Bots::DcaMultiAsset', settings = json_set(settings, '$.allocations', json(?1)) WHERE id = ?2",
                  params![json!({ b.assets["AAA"].to_string(): 0.5, b.assets["BBB"].to_string(): 0.3, b.assets["CCC"].to_string(): 0.2 }).to_string(), b.id]).unwrap();
        b
    };
    let b = basket("rebalance_completed");
    let problems = eligibility::check_install(&b.o.primary).unwrap().problems;
    assert!(!problems.iter().any(|p| p.contains("row(s) in its history")), "{problems:?}");
    let b = basket("full_cycle");
    let problems = eligibility::check_install(&b.o.primary).unwrap().problems;
    assert!(!problems.iter().any(|p| p.contains("row(s) in its history")), "{problems:?}");
}

/// RULING-B2B-1 MQ7 under B2-1, the one recorded divergence from the oracle's walk: a closed REDEPLOY buy that executed
/// 0.03 of the 0.06 it asked and reported no proceeds is read at what executed (0.03 × 400 = 12.0). 2.x's
/// confirmed_exec_amounts books it at price × REQUESTED: DDD invested 24.0, spent 24.0, realised_cash 2.4. The units are
/// the same either way, so the tick's split is unchanged; the figures page shows 12.0 more realised cash than 2.x, and
/// 2.x's offer would be 12.0 lower: the engine offers the cash the fills really left (the free-quote cap bounds it too).
#[test]
fn a_partly_executed_unpriced_redeploy_is_read_at_what_executed() {
    let b = build(scenario("redeploy_closed_unpriced"));
    let c = &b.o.primary;
    c.execute("UPDATE transactions SET amount = 0.06 WHERE bot_id = ?1 AND transaction_type = 'REDEPLOY'", [b.id]).unwrap();
    let bot = model::load_bot(c, b.id).unwrap();
    assert_eq!(d(basket::walk(c, &bot, at()).unwrap().amounts.get(&b.assets["DDD"]).cloned()), "0.03");
    let m = walk::metrics(c, &db::Subject::load(c, b.id).unwrap(), At::from_utc(at()).unwrap()).unwrap();
    let ddd = m.asset_breakdown.iter().find(|(_, h)| h.amount.to_d().unwrap().to_s_f() == "0.03").unwrap();
    assert_eq!(ddd.1.quote_invested.to_d().unwrap().to_s_f(), "12.0");
    assert_eq!(m.walked.unwrap().realised_cash.to_d().unwrap().to_s_f(), "14.4");
    let (banked, spent) = accounting::index_redeploy_totals(&db::orders(c, b.id).unwrap()).unwrap();
    assert_eq!((banked.to_s_f(), spent.to_s_f()), ("26.4".into(), "12.0".into()));
}

/// A status outside 2.x's enum (submitted, failed, skipped) proves nothing about the order: here a still-working $24 DDD
/// redeploy. It refuses the takeover whatever the bot's own status (a stopped, archived or deleted bot's order still sits at
/// the venue), and the tick's sweep refuses rather than skipping the row.
#[tokio::test(flavor = "current_thread")]
async fn a_status_v2_never_writes_refuses_the_install_and_the_sweep() {
    for status in ["NULL", "99"] {
        for bot_status in [2, 7, 3, 1] {
            let b = build(scenario("redeploy_waiting"));
            let c = &b.o.primary;
            c.execute_batch(&format!("UPDATE transactions SET status = {status} WHERE transaction_type = 'REDEPLOY'; UPDATE bots SET status = {bot_status}")).unwrap();
            let report = eligibility::check_install(c).unwrap();
            assert!(report.eligible.is_empty(), "status {status}, bot {bot_status}");
            assert!(report.problems.iter().any(|p| p.contains("row(s) with a status 2.x never writes")), "status {status}, bot {bot_status}: {:?}", report.problems);
            assert!(report.refusal().is_err());
            // Engine start follows up every outstanding order of any bot: the row is unresolved, never skipped.
            let row: i64 = c.query_row("SELECT id FROM transactions WHERE transaction_type = 'REDEPLOY'", [], |r| r.get(0)).unwrap();
            let t = transport();
            let followed = deltabadger::engine::polling::follow_up(c, &venue(&t), b.id, row, at()).await;
            assert!(format!("{followed:?}").contains("status 2.x never writes"), "status {status}, bot {bot_status}: {followed:?}");
            assert!(t.requests().is_empty(), "status {status}, bot {bot_status}");
            if bot_status == 1 {
                let t = transport();
                let _ = tick::tick(c, &venue(&t), b.id, &FixedClock(at()), &mut tick::Attempts::default()).await;
                let refused: i64 = c.query_row("SELECT count(*) FROM bot_activity_logs WHERE bot_id = ?1 AND event = 'execution_failed' \
                    AND (details LIKE '%unreadable transaction status%' OR details LIKE '%status 2.x never writes%')", [b.id], |r| r.get(0)).unwrap();
                assert_eq!(refused, 1, "status {status}: the tick refuses (at the shared row reader, or else at the sweep)");
                assert!(t.posted_orders().is_empty() && !t.requests().iter().any(|r| r.path.starts_with("/v2/orders/")), "status {status}");
            }
        }
    }
}

/// The figures read every row's status before filtering: a completed liquidation stored with an unreadable status makes
/// the figures unavailable, never a holding of 0.08 CCC at $24 with no proceeds.
#[test]
fn figures_refuse_a_history_with_an_unreadable_status() {
    for status in ["NULL", "99"] {
        let b = build(scenario("liquidated_proceeds_waiting"));
        let c = &b.o.primary;
        c.execute_batch(&format!("UPDATE transactions SET status = {status} WHERE transaction_type = 'LIQUIDATION'")).unwrap();
        let figures = db::Subject::load(c, b.id).and_then(|s| walk::metrics(c, &s, At::from_utc(at()).unwrap()));
        assert!(format!("{figures:?}").contains("unreadable transaction status"), "status {status}: {figures:?}");
        assert!(format!("{:?}", db::orders(c, b.id)).contains("unreadable transaction status"), "status {status}");
    }
}
