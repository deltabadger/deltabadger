#![cfg(unix)] // the interop test runs 2.70.21 in Docker
//! Row parity for the tracker's syncs: 2.x's real jobs (AccountTransaction::SyncJob, AccountBalance::SyncJob) and the
//! Rust syncs run on copies of one install over the same scripted Alpaca and market-data bodies; the changed rows of
//! account_transactions, account_balances, api_keys, bots and bot_activity_logs, the requests sent and the key 2.x
//! would read with must be identical, except in the listed divergences, where 2.x's result and Rust's are each asserted.
use std::path::{Path, PathBuf};
use serde_json::{json, Value};
use std::sync::Arc;

mod common;

/// The sync grid, as `v2(&["grid", into])` builds it: frozen (common::frozen), and copied into `into` for every
/// test that asks.
fn built_grid(into: &Path) {
    let template = common::frozen("sync-grid", common::has_subdirs);
    common::copy_tree(&template, into);
}

/// The recording harness's answer to `<args>` (the last arg is the directory it wrote to), frozen (common::freeze::step).
fn v2(args: &[&str]) { common::freeze::step(args) }

/// 2.70.21 (the published image, common::v2) runs fixtures/v2/sync.rb `record` (sync.rb at the oracle tag) over every
/// scenario under `root`: 2.x acts on what Rust wrote, so it is run live, never frozen.
fn live_record(root: &Path) {
    let boot = common::v2_install_unmigrated(); // the boot's own databases; each scenario connects to its own install
    std::fs::write(root.join("sync.rb"), include_str!("fixtures/v2/sync.rb")).unwrap();
    let out = common::v2::v2(boot.path(), root, "sync-parity", &["runner", "/x/sync.rb", "record", "/x"]);
    assert!(out.status.success(), "2.70.21's sync.rb record: {}", String::from_utf8_lossy(&out.stderr));
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for f in ["production.sqlite3", "production_queue.sqlite3", "scenario.json"] { std::fs::copy(from.join(f), to.join(f)).unwrap(); }
}

/// Exercise unreadable prices against the same 2.x-built install that already has a stale AAPL price.
fn add_unreadable_price_scenarios(root: &Path) {
    let source = root.join("balances-no_trade_keeps_last_price");
    for value in ["NaN", "Infinity", "-Infinity", "garbage"] {
        for fallback in ["market", "stale"] {
            let dir = root.join(format!("balances-unreadable_price_{value}_{fallback}"));
            copy_dir(&source, &dir);
            let path = dir.join("scenario.json");
            let mut scenario: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let step = &mut scenario["steps"][0];
            step["alpaca"]["GET /v2/positions"][0]["body"] = json!([
                { "symbol": "AAPL", "qty": "3", "qty_available": "3", "asset_class": "us_equity" },
                { "symbol": "KLAC", "qty": "2", "qty_available": "2", "asset_class": "us_equity" }
            ]);
            step["alpaca"]["GET /v2/stocks/snapshots"][0]["body"] = json!({
                "AAPL": { "latestTrade": { "p": value } }, "KLAC": { "latestTrade": { "p": 200 } }
            });
            step["market"]["GET /api/v1/prices"][0]["body"] = if fallback == "market" {
                json!({ "data": { "AAPL.US": { "usd": 221 } } })
            } else { json!({ "data": {} }) };
            std::fs::write(path, serde_json::to_string_pretty(&scenario).unwrap()).unwrap();
        }
    }
}

fn cipher() -> Arc<deltabadger::crypto::Cipher> {
    Arc::new(deltabadger::crypto::Cipher::new(&deltabadger::crypto::EncryptionKeys::resolve(&|_| None, "sync-parity").unwrap()))
}

/// Both halves are read without rounding an integer (`parity::exact`): raw_data must hold the number the venue sent.
fn read(path: &Path) -> Value { deltabadger::sync::parity::exact(&std::fs::read_to_string(path).unwrap()).unwrap() }
fn rows(out: &Value, table: &str) -> Vec<Value> { out["changes"][table].as_array().unwrap().clone() }
fn after_of(out: &Value, step: usize) -> Value { out["steps"][step]["requests"][0][1].as_array().unwrap().iter().find(|p| p[0] == "after").map(|p| p[1].clone()).unwrap_or(Value::Null) }
fn check(ok: bool, what: &str) -> Result<(), String> { if ok { Ok(()) } else { Err(what.to_string()) } }

// ---- a listed divergence: what may differ is named and asserted, and everything else must be identical ----

/// Takes the named columns out of the `after` of every changed row of `table`.
fn without_columns(out: &mut Value, table: &str, columns: &[&str]) {
    for row in out["changes"][table].as_array_mut().into_iter().flatten() {
        if let Some(after) = row["after"].as_object_mut() { for c in columns { after.shift_remove(*c); } }
    }
}
/// With the permitted differences taken out of both, 2.x's output and Rust's are the same: every other row, column,
/// request, raise and counter.
fn rest_is_identical(v2: &Value, rust: &Value, permitted: &dyn Fn(&mut Value)) -> Result<(), String> {
    let (mut a, mut b) = (v2.clone(), rust.clone());
    permitted(&mut a);
    permitted(&mut b);
    check(a == b, &format!("beyond the permitted differences the two outputs differ:\n  2.x: {a}\n  rust:  {b}"))
}
fn key_error(out: &Value) -> Value { rows(out, "api_keys").first().map(|r| r["after"]["last_sync_error"].clone()).unwrap_or(Value::Null) }
/// Both sides fail the sync and write nothing but the key's error, whose text is each side's own.
fn only_the_error_text_differs(v2: &Value, rust: &Value, v2_text: &str, rust_text: &str) -> Result<(), String> {
    check(key_error(v2) == v2_text, &format!("2.x's error is no longer {v2_text:?}: {}", key_error(v2)))?;
    check(key_error(rust) == rust_text, &format!("Rust's error is not {rust_text:?}: {}", key_error(rust)))?;
    rest_is_identical(v2, rust, &|out| without_columns(out, "api_keys", &["last_sync_error"]))
}

/// A stored number: an INTEGER as it is, a REAL from its bits.
fn num(v: &Value) -> Option<f64> { v.as_f64().or_else(|| v["f"].as_str().map(|hex| f64::from_bits(u64::from_str_radix(hex, 16).unwrap()))) }

/// The contract the plan gives Plan 2d (*Which rows carry a split*): whether a factor may be taken from the split rows
/// of one symbol and one date, by the stored columns alone. One verdict per symbol and date, in stored order.
fn split_verdicts(out: &Value) -> Vec<String> {
    let mut groups: Vec<(String, Vec<Value>)> = vec![];
    for row in rows(out, "account_transactions").into_iter().map(|r| r["after"].clone()).filter(|a| a["entry_type"] == 15 && a["raw_data"]["corporate_action"] == "split") {
        let key = format!("{} {}", row["base_currency"].as_str().unwrap_or_default(), row["transacted_at"].as_str().and_then(|t| t.get(..10)).unwrap_or_default());
        match groups.iter_mut().find(|g| g.0 == key) { Some(g) => g.1.push(row), None => groups.push((key, vec![row])) }
    }
    groups.iter().map(|(key, rows)| format!("{key}: {}", split_verdict(rows))).collect()
}

fn split_verdict(rows: &[Value]) -> &'static str {
    let expected = oracle_split_verdict(rows);
    let normalized: Vec<Value> = rows.iter().map(|row| { let mut row=row.clone(); row["base_amount"]=json!(num(&row["base_amount"]).map(|n| n.to_string())); row }).collect();
    assert_eq!(deltabadger::engine::splits::row_verdict(&normalized), expected);
    expected
}

fn oracle_split_verdict(rows: &[Value]) -> &'static str {
    let [row] = rows else { return "several rows" };
    let raw = &row["raw_data"];
    if raw["merged_activity_ids"].as_array().is_none_or(|ids| ids.len() < 2) { return "a lone leg"; }
    let terms: Vec<f64> = raw["split_ratio"].as_str().unwrap_or_default().split(':').map(|t| t.parse::<u64>().map_or(0.0, |t| t as f64)).collect();
    let &[new, old] = terms.as_slice() else { return "no ratio" };
    if new < 1.0 || old < 1.0 || new == old { return "no ratio"; }
    // The ratio must be the one the row's own two numbers give, with the first leg (raw_data.qty) the one leg on its
    // side: within one per-mille of their quotient, which is the window 2.x makes a ratio in.
    let first = raw["qty"].as_str().and_then(|q| q.parse::<f64>().ok()).or_else(|| raw["qty"].as_f64());
    let (Some(net), Some(first)) = (num(&row["base_amount"]), first) else { return "not one split" };
    let (before, after) = if first < 0.0 { (-first, net - first) } else { (first - net, first) };
    if before > 0.0 && after > 0.0 && (after / before - new / old).abs() <= 0.001 * (after / before) * (1.0 + 1e-9) { "trusted" } else { "not one split" }
}

/// Scenarios where Rust deliberately does not do what 2.x does, each asserted on its own terms: 2.x's result (so
/// the divergence is dropped the day 2.x is fixed) beside Rust's, and then everything the ruling does not name.
fn listed(name: &str, v2: &Value, rust: &Value) -> Option<Result<(), String>> {
    let tx = |out: &Value| rows(out, "account_transactions");
    Some(match name {
        // D-BYBIT-STUCK: the third scripted answer terminates 2.x's otherwise repeating cursor walk.
        "bybit-ledger-stuck" => (|| {
            let rr = v2["steps"][0]["requests"].as_array().ok_or("2.x requests absent")?;
            let ur = rust["steps"][0]["requests"].as_array().ok_or("Rust requests absent")?;
            check(rr.len() == 3 && ur.len() == 2 && rr[1] == rr[2] && rr[..2] == ur[..], "2.x must follow the repeated cursor; Rust must refuse before the third read")?;
            check(key_error(v2) == "Bybit ledger read failed: 10016 Server error." && key_error(rust) == "Bybit fills paging stuck at cursor same", "both sides must record their exact refusal")?;
            let key = rows(rust, "api_keys")[0].clone();
            check(tx(rust).is_empty() && key["after"]["last_synced_at"] == key["before"]["last_synced_at"], "a repeated cursor must store nothing and leave the watermark")?;
            rest_is_identical(v2, rust, &|out| {
                without_columns(out, "api_keys", &["last_sync_error"]);
                out["steps"][0]["requests"] = Value::Null;
            })
        })(),
        // R2: these three credential-bearing diagnostics replace the entire text.
        "balances-snapshots_network" => only_the_error_text_differs(v2, rust, "Client::TransientNetworkError: Faraday::ConnectionFailed: Connection refused - connect(2) for \"[redacted]-api.alpaca.markets\" port 443", deltabadger::crypto::VENUE_TEXT_REDACTED),
        "ledger-long_error" => only_the_error_text_differs(v2, rust, "forbidden for [redacted] at https://[redacted]-api.alpaca.markets/v2/account/activities?[redacted] eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee token [redacted] account [reda", deltabadger::crypto::VENUE_TEXT_REDACTED),
        "ledger-network_pre_send" => only_the_error_text_differs(v2, rust, "Client::TransientNetworkError: Faraday::ConnectionFailed: Connection refused - connect(2) for \"[redacted]-api.alpaca.markets\" port 443", deltabadger::crypto::VENUE_TEXT_REDACTED),
        // A page token that did not move: both fail the sync, store nothing, leave the watermark and record the same
        // reason. 2.x returns the failure (its job records it and goes on to the transfer matcher); Rust raises.
        "ledger-pages_stalled" => (|| {
            check(v2["steps"][0]["raised"] == false, "2.x now raises on repeated page tokens: drop the listed divergence")?;
            let key = rows(rust, "api_keys")[0].clone();
            check(tx(rust).is_empty() && rust["steps"][0]["raised"] == true && key["after"]["last_sync_error"] == "the ledger's page tokens repeat: nothing was read"
                  && key["after"]["last_synced_at"] == key["before"]["last_synced_at"], &format!("Rust: nothing stored, the watermark unmoved, the reason on the key: {key}"))?;
            rest_is_identical(v2, rust, &|out| { out["steps"][0]["raised"] = Value::Null; })
        })(),
        // A split quantity no ratio can be made of: both fail the sync and store nothing.
        "ledger-split_hostile_quantity" => only_the_error_text_differs(v2, rust, "FloatDomainError: NaN", "unreadable qty: beyond 10^±40")
            .and_then(|()| check(tx(rust).is_empty() && rust["steps"][0]["raised"] == true, "nothing of the read is stored, and the job raised")),
        _ => return listed_balances(name, v2, rust).or_else(|| listed_binance(name, v2, rust)),
    })
}

/// The Binance balance sync's listed divergences (D2b ruling Q10, and the cash rule of AccountBalance::Sync).
fn listed_binance(name: &str, v2: &Value, rust: &Value) -> Option<Result<(), String>> {
    let balances = |out: &Value| rows(out, "account_balances");
    Some(match name {
        // A quantity that is no number (garbage, blank or whitespace): 2.x reads it as 0 and deletes the stored BTC
        // balance (and writes ETH); Rust fails the sync, writes no balance and records why.
        "binance-balances-garbage_free" | "binance-balances-blank_free" | "binance-balances-whitespace_free" => (|| {
            check(balances(v2).iter().any(|r| r["after"].is_null() && r["before"]["asset_id"] == 5), "2.x no longer deletes the BTC balance on a garbage quantity: drop the listed divergence")?;
            check(balances(rust).is_empty(), &format!("Rust wrote balances: {:?}", balances(rust)))?;
            check(key_error(rust) == "unreadable free: not a plain decimal number", &format!("Rust's error: {}", key_error(rust)))?;
            Ok(())
        })(),
        // A data-API number sent as a string that is no plain decimal: 2.x's String#to_f guesses a number and 2.x writes
        // the balances at it; Rust fails the sync, writes no balance and records which number it refused.
        "binance-balances-rate_spelling" | "binance-balances-rate_zero_padded" | "binance-balances-price_underscore_exponent" => (|| {
            let refused = if name.ends_with("price_underscore_exponent") { "unreadable price for bitcoin: not a plain decimal number" } else { "unreadable exchange rate for eur: not a plain decimal number" };
            check(balances(v2).iter().any(|r| !r["after"].is_null()), "2.x no longer writes balances at a guessed number: drop the listed divergence")?;
            check(balances(rust).is_empty(), &format!("Rust wrote balances: {:?}", balances(rust)))?;
            check(key_error(rust) == refused, &format!("Rust's error: {}", key_error(rust)))?;
            Ok(())
        })(),
        // No exchange rate for EUR: 2.x asks the coin market for "eur" and stores its answer as the price of cash;
        // Rust asks for no cash at the coin market and leaves the EUR row unpriced. Everything else is the same.
        "binance-balances-no_rate" => (|| {
            let eur = |out: &Value| balances(out).into_iter().find(|r| r["after"]["asset_id"] == 8).map(|r| r["after"].clone()).unwrap_or(Value::Null);
            check(num(&eur(v2)["usd_price"]) == Some(0.0004), "2.x no longer prices cash at the coin market: drop the listed divergence")?;
            check(eur(rust)["usd_price"].is_null() && eur(rust)["usd_value"].is_null() && num(&eur(rust)["free"]) == Some(50.0), &format!("Rust's EUR row: {}", eur(rust)))?;
            let asked = |out: &Value| out["steps"][0]["requests"].as_array().unwrap().iter().filter(|r| r[0] == "GET /api/v1/prices").map(|r| r[1].clone()).collect::<Vec<_>>();
            check(asked(rust) == vec![json!([["coin_ids", "bitcoin"], ["vs_currencies", "usd"]])], &format!("Rust asked the market {:?}", asked(rust)))?;
            rest_is_identical(v2, rust, &|out| {
                for row in out["changes"]["account_balances"].as_array_mut().into_iter().flatten().filter(|r| r["after"]["asset_id"] == 8) {
                    if let Some(after) = row["after"].as_object_mut() { for c in ["usd_price", "usd_value", "priced_at"] { after.shift_remove(c); } }
                }
                only_requests(out, usize::MAX, "GET /api/v1/prices");
            })
        })(),
        _ => return None,
    })
}

/// PLAN-A17 A17-3: the cash rule of `binance-balances-no_rate` on CoinGecko-priced balances. With no exchange rate for EUR
/// (data-api's rates failed, CoinGecko's answered 429, or no provider to ask), 2.x asks the coin market for "eur" as a
/// coin (on CoinGecko a real coin id); Rust never prices cash at the coin market. The answers here hold no "eur", so the
/// rows are the same: only the ids asked differ.
const CG_CASH_AT_COIN_MARKET: [&str; 3] = ["cg-balances-rate_limited", "cg-fallback-no_fx_fallback", "cg-none-direct"];
fn cg_cash_at_coin_market(name: &str, v2: &Value, rust: &Value) -> Option<Result<(), String>> {
    if !CG_CASH_AT_COIN_MARKET.contains(&name) { return None; }
    Some((|| {
        let mut expected = v2.clone();
        let mut stripped = 0;
        for step in expected["steps"].as_array_mut().into_iter().flatten() {
            for request in step["requests"].as_array_mut().into_iter().flatten() {
                if !matches!(request[0].as_str(), Some("GET /api/v1/prices" | "GET /api/v3/simple/price")) { continue; }
                for pair in request[1].as_array_mut().into_iter().flatten() {
                    if !matches!(pair[0].as_str(), Some("ids" | "coin_ids")) { continue; }
                    let ids = pair[1].as_str().unwrap_or_default();
                    if let Some(coins) = ids.strip_suffix(",eur") { pair[1] = json!(coins); stripped += 1; }
                }
            }
        }
        check(stripped == 1, "2.x no longer asks the coin market for the cash: drop the listed divergence")?;
        check(expected == *rust, "a field besides the ids asked differs")
    })())
}

/// Keeps the first `keep` requests of the first step, and of those only the ones not sent to `but`.
fn only_requests(out: &mut Value, keep: usize, but: &str) {
    if let Some(requests) = out["steps"][0]["requests"].as_array_mut() { requests.truncate(keep); requests.retain(|r| r[0] != but); }
}
/// The balance sync's listed divergences (Task 5).
fn listed_balances(name: &str, v2: &Value, rust: &Value) -> Option<Result<(), String>> {
    // R3: a stock snapshot with no latest trade. 2.x: price 0, value 0, freshly priced.
    let stock = if name.ends_with("unpriced") { 3 } else { 2 };
    let balance = |out: &Value| rows(out, "account_balances").into_iter().find(|r| r["after"]["asset_id"] == stock).map(|r| r["after"].clone()).unwrap_or(Value::Null);
    let figures = |r: &Value| (num(&r["usd_price"]), num(&r["usd_value"]), r["priced_at"].as_str().map(str::to_string));
    let fresh = Some("2026-09-20 02:30:00.750000".to_string());
    let (v2_row, rust_row) = (balance(v2), balance(rust));
    let prices_asked = |out: &Value| out["steps"][0]["requests"].as_array().unwrap().iter().filter(|r| r[0] == "GET /api/v1/prices").count();
    // Permitted: that stock's price, value and pricing time, and the question Rust puts to the market source for it.
    let no_trade = |rust_figures: (Option<f64>, Option<f64>, Option<String>), asked: (usize, usize)| -> Result<(), String> {
        check(figures(&v2_row) == (Some(0.0), Some(0.0), fresh.clone()), "2.x no longer values a stock with no latest trade at 0: drop the listed divergence")?;
        check(figures(&rust_row) == rust_figures, &format!("Rust's row: {rust_row}"))?;
        check((prices_asked(v2), prices_asked(rust)) == asked, &format!("the market source is asked {} and {} times", prices_asked(v2), prices_asked(rust)))?;
        rest_is_identical(v2, rust, &|out| {
            for row in out["changes"]["account_balances"].as_array_mut().into_iter().flatten().filter(|r| r["after"]["asset_id"] == stock) {
                if let Some(after) = row["after"].as_object_mut() { for c in ["usd_price", "usd_value", "priced_at"] { after.shift_remove(c); } }
            }
            only_requests(out, usize::MAX, "GET /api/v1/prices");
        })
    };
    Some(match name {
        "balances-no_trade_market_price" => no_trade((Some(226.4), Some(2377.2), fresh.clone()), (0, 1)),
        "balances-no_trade_keeps_last_price" => no_trade((None, None, None), (0, 1)),
        "balances-no_trade_unpriced" => no_trade((None, None, None), (0, 1)),
        "balances-account_null" => only_the_error_text_differs(v2, rust, "NoMethodError: undefined method '[]' for nil", "unreadable account"),
        "balances-positions_not_array" => only_the_error_text_differs(v2, rust, "TypeError: no implicit conversion of String into Integer", "unreadable positions"),
        _ => return None,
    })
}

// ---- the Binance ledger (D2b-2 slice 1): both sides read one fake account; their requests differ by design ----

/// D-BINANCE-LEDGER-IDENTITY-A12 through the production sync entry point.
/// Recorded 2.x survivors are inserted verbatim; all of their columns must remain unchanged.
#[tokio::test(flavor="current_thread")]
async fn binance_a12_live_sync_divergence_against_recorded_v2_cells() {
    use deltabadger::{sync::{self, activities::{Entry,Raw}, binance_identity::{Context,Event,Source}, binance_writer as writer}, v2::BigDec};
    let fixture:Value=serde_json::from_str(include_str!("fixtures/binance_identity.json")).unwrap();
    let mut cases=0;
    for case in fixture["collisions"].as_array().unwrap() {
        let name=case["name"].as_str().unwrap();
        if name=="negative_controls" || name.contains("margin") || name=="liquidations" || name.contains("futures") {continue}
        cases+=1;
        if name=="flexible_missing_type" {assert_eq!(case["entries"],json!([]));assert_eq!(case["stored"],json!([]));continue}
        let (dir,o,s)=common::install();let c=&o.primary;let cipher=common::seed::cipher();let now="2026-08-18T00:00:00Z".parse().unwrap();
        c.execute("UPDATE exchanges SET type='Exchanges::Binance' WHERE id=?1",[s.exchange_id]).unwrap();
        let key=sync::load_key_of(c,s.api_key_id,&["Exchanges::Binance"]).unwrap();
        let lock=deltabadger::lease::lock(&deltabadger::store::Paths::from_env(&|_|None,dir.path()),now).unwrap();
        deltabadger::lease::claim(&lock,c,&cipher,"test",now).unwrap();
        let kind=|v:&Value|deltabadger::tracker::import::entry_type(v.as_str().unwrap()).unwrap();
        for old in case["stored"].as_array().unwrap() {
            let mut row=old.clone();row["user_id"]=json!(key.user_id);row["exchange_id"]=json!(key.exchange_id);row["api_key_id"]=json!(key.id);row["entry_type"]=json!(kind(&old["entry_type"]));
            row["created_at"]=json!(sync::sql_time(now));row["updated_at"]=json!(sync::sql_time(now));
            let row=row.as_object().unwrap();let columns=row.keys().cloned().collect::<Vec<_>>();
            let values:Vec<rusqlite::types::Value>=row.values().map(|v|match v {Value::Null=>rusqlite::types::Value::Null,Value::Bool(b)=>(*b as i64).into(),Value::Number(n)=>n.as_i64().unwrap().into(),Value::String(s)=>s.clone().into(),_=>v.to_string().into()}).collect();
            c.execute(&format!("INSERT INTO account_transactions ({}) VALUES ({})",columns.join(","),vec!["?";columns.len()].join(",")),rusqlite::params_from_iter(values)).unwrap();
        }
        let before=sync::parity::snapshot(c).unwrap();
        let inputs:Vec<_>=case["entries"].as_array().unwrap().iter().map(|r| {
            let id=r["tx_id"].as_str().unwrap();let source=if id.starts_with("dust-") {if kind(&r["entry_type"])==2 {Source::DustIn}else{Source::DustOut}}
                else if id.starts_with("flex-reward-"){Source::FlexibleReward}else if id.starts_with("lock-reward-"){Source::LockedReward}
                else if id.starts_with("flex-sub-"){Source::FlexibleSubscription}else if id.starts_with("flex-redeem-"){Source::FlexibleRedemption}
                else if id.starts_with("lock-sub-"){Source::LockedSubscription}else if id.starts_with("lock-redeem-"){Source::LockedRedemption}
                else if kind(&r["entry_type"])==4 {Source::Deposit}else{Source::Withdrawal};
            let parent=case["answers"]["dust_log"]["userAssetDribblets"].as_array().and_then(|ps|ps.iter().find(|p|p["userAssetDribbletDetails"].as_array().unwrap().contains(&r["raw_data"]))).and_then(|p|p["transId"].as_str());
            let at:chrono::DateTime<chrono::Utc>=r["transacted_at"].as_str().unwrap().parse().unwrap();let text=|k:&str|r[k].as_str().map(str::to_string);let dec=|k:&str|r[k].as_str().map(|s|BigDec::parse(s).unwrap());
            writer::Input{event:Event::read(source,&r["raw_data"],Context{parent,requested_type:r["raw_data"]["type"].as_str(),occurred_ms:Some(at.timestamp_millis())}).unwrap(),entry:Entry {
                entry_type:kind(&r["entry_type"]),base_currency:text("base_currency").map(Into::into),base_amount:dec("base_amount").unwrap(),quote_currency:text("quote_currency").map(Into::into),quote_amount:dec("quote_amount"),
                fee_currency:text("fee_currency").map(Into::into),fee_amount:dec("fee_amount"),tx_id:text("tx_id"),group_id:text("group_id").map(Into::into),description:text("description"),transacted_at:Some(at),raw:Raw::from_value(r["raw_data"].clone())}}
        }).collect();
        let mut state=json!({"earn":{}});
        for (endpoint,answer) in case["answers"].as_object().unwrap() {
            match endpoint.as_str() {
                "deposit_history"=>state["deposits"]=answer.clone(),"withdraw_history"=>state["withdrawals"]=answer.clone(),
                "dust_log"=>state["dust"]=answer["userAssetDribblets"].clone(),
                e if e.starts_with("simple_earn_")=> {let k=e.trim_start_matches("simple_earn_").replace("_rewards","_rewardsRecord").replace("_subscriptions","_subscriptionRecord").replace("_redemptions","_redemptionRecord");state["earn"][k]=answer["rows"].clone();},_=>{}
            }
        }
        c.execute("UPDATE api_keys SET last_synced_at='2026-08-16 00:00:00' WHERE id=?1",[key.id]).unwrap();
        let scenario=json!({"parity_scratch":true,"api_key_id":key.id,"credentials":{"key":"test-key","secret":"dGVzdC1zZWNyZXQ="},"steps":[{"kind":"ledger","at":"2026-08-18T00:00:00Z","binance_state":state}]});
        std::fs::write(dir.path().join("scenario.json"),scenario.to_string()).unwrap();drop(lock);
        let result=sync::parity::run(dir.path(),std::sync::Arc::new(cipher.clone())).await.unwrap();
        if name.ends_with("fallback") {assert_eq!(result["steps"][0]["raised"],true,"{name}");assert_eq!(sync::parity::snapshot(c).unwrap()["account_transactions"],before["account_transactions"]);assert!(!writer::written(c).unwrap());continue}
        assert_eq!(result["steps"][0]["raised"],false,"{name}: {result}");
        let after=sync::parity::snapshot(c).unwrap();
        for (id,row) in before["account_transactions"].as_object().unwrap(){assert_eq!(&after["account_transactions"][id],row,"all original columns: {name}");}
        assert_eq!(after["account_transactions"].as_object().unwrap().len(),inputs.len(),"{name}");
        for table in ["account_balances","bots","bot_activity_logs"] {assert_eq!(before[table],after[table],"{name}: {table}");}
        let mut stmt=c.prepare("SELECT key,value,created_at,updated_at FROM app_configs WHERE key LIKE 'rust_binance_a12_v1:%' ORDER BY key").unwrap();
        let configs=||stmt.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?))).unwrap().collect::<Result<Vec<_>,_>>().unwrap();
        let mut configs=configs;let metadata=configs();assert_eq!(metadata.iter().filter(|(k,_,_,_)|k==writer::MARKER).cloned().collect::<Vec<_>>(),vec![(writer::MARKER.into(),"1".into(),sync::sql_time(now),sync::sql_time(now))]);
        let mut represented=0;
        for (config_name,text,created,updated) in metadata.iter().filter(|(k,_,_,_)|k!=writer::MARKER) {let bucket:Value=serde_json::from_str(text).unwrap();assert_eq!(bucket["version"],1);
            use sha2::Digest;assert_eq!(config_name,&format!("rust_binance_a12_v1:bucket:{}:{}:{}",key.user_id,key.exchange_id,hex::encode(sha2::Sha256::digest(bucket["legacy"].as_str().unwrap().as_bytes()))));
            assert_eq!((created,updated),(&sync::sql_time(now),&sync::sql_time(now)));
            for binding in bucket["bindings"].as_array().unwrap() {represented+=1;assert_eq!(binding["suppressed"],false);
                let input=inputs.iter().find(|i|i.event.key().unwrap().tuple()==binding["event"]["key"].as_str().unwrap()).unwrap();
                assert_eq!(binding["raw"],input.entry.raw.value);assert_eq!(binding["amount"],input.entry.base_amount.to_s_f());
                if binding["inserted"]==true {assert_eq!(binding["tx_id"],input.event.sibling_id().unwrap());assert_eq!(binding["group"],json!(input.event.group_id().or(input.entry.group_id.as_deref().map(str::to_string))));}
                let id=binding["row_id"].as_i64().unwrap();let mut stmt=c.prepare("SELECT * FROM account_transactions WHERE id=?1").unwrap();
                let columns=stmt.column_names().iter().map(|s|s.to_string()).collect::<Vec<_>>();
                let mut image=stmt.query_row([id],|r|{let mut row=serde_json::Map::new();for (n,column) in columns.iter().enumerate(){
                    let value=match r.get_ref(n)? {rusqlite::types::ValueRef::Null=>Value::Null,rusqlite::types::ValueRef::Integer(n)=>json!(n),rusqlite::types::ValueRef::Real(n)=>json!(n),rusqlite::types::ValueRef::Text(t)=>json!(String::from_utf8_lossy(t)),rusqlite::types::ValueRef::Blob(b)=>json!(hex::encode(b))};row.insert(column.clone(),value);
                }Ok(Value::Object(row))}).unwrap();
                let inserted=before["account_transactions"].get(id.to_string()).is_none();
                if inserted {let e=&input.entry;
                    assert_eq!(json!([image["entry_type"],image["base_currency"],image["base_amount"].as_f64(),image["raw_data"],image["transacted_at"],image["api_key_id"]]),
                        json!([e.entry_type,e.base_currency,e.base_amount.to_f(),e.raw.text(),sync::sql_time(e.transacted_at.unwrap()),key.id]));
                    assert_eq!(image["fee_amount"].as_f64(),e.fee_amount.as_ref().filter(|d|!d.is_zero()).map(BigDec::to_f));
                }
                // The journal captures insertion, before normal sync's transfer linker.
                if inserted && !image["linked_transaction_id"].is_null() {assert_eq!(input.entry.entry_type,5);assert_eq!(name,"deposit_withdrawal");assert_eq!(image["linked_transaction_id"],1);image["linked_transaction_id"]=Value::Null;}
                assert_eq!(*binding,json!({"event":input.event,"row_id":id,"raw":input.entry.raw.value,"at":input.entry.transacted_at.unwrap().timestamp_millis(),
                    "kind":input.entry.entry_type,"coin":input.entry.base_currency,"amount":input.entry.base_amount.to_s_f(),
                    "net":(&input.entry.base_amount-&input.entry.fee_amount.clone().unwrap_or_else(BigDec::zero)).to_s_f(),
                    "tx_id":if inserted {input.event.sibling_id()}else{input.entry.tx_id.clone()},"group":image["group_id"],"inserted":inserted,
                    "suppressed":false,"suppression_reason":null,"after":image}),"exact identity binding and journal: {name}");
            }
        }assert_eq!(represented,inputs.len());
        sync::parity::run(dir.path(),std::sync::Arc::new(cipher)).await.unwrap();
        assert_eq!(sync::parity::snapshot(c).unwrap(),after);assert_eq!(configs(),metadata,"zero metadata writes on repeat");
    }
    assert_eq!(cases,8+8+1+2,"8 capital/reward/dust + 8 Earn + flexible mapper + 2 US transfers");
}

fn tx_ids(out: &Value) -> Vec<String> { rows(out, "account_transactions").iter().filter_map(|r| r["after"]["tx_id"].as_str().map(str::to_string)).collect() }
/// The key's watermark after the run, or None when the run left it as it was.
fn moved_watermark(out: &Value) -> Option<Value> {
    rows(out, "api_keys").first().map(|r| r["after"]["last_synced_at"].clone()).filter(|w| rows(out, "api_keys")[0]["before"]["last_synced_at"] != *w)
}
/// The two outputs without their requests and the key's row (compared on their own terms by the callers).
fn without_requests_and_key(out: &Value) -> Value {
    let mut out = out.clone();
    for step in out["steps"].as_array_mut().into_iter().flatten() { step["requests"] = Value::Null; }
    out["changes"]["api_keys"] = json!([]);
    out
}
/// A completed Rust run: the same rows and watermark as 2.x, and no error left on the key (it is the tracker's
/// "Sync failed" banner; the sources Rust leaves out, margin and futures, are not noted there).
fn same_rows_and_watermark(v2: &Value, rust: &Value) -> Result<(), String> {
    check(key_error(rust).is_null(), &format!("Rust's completed run left an error on the key: {}", key_error(rust)))?;
    check(key_error(v2).is_null(), &format!("2.x's key: {}", key_error(v2)))?;
    check(moved_watermark(v2) == moved_watermark(rust), &format!("watermarks: 2.x {:?}, rust {:?}", moved_watermark(v2), moved_watermark(rust)))?;
    check(without_requests_and_key(v2) == without_requests_and_key(rust), &format!("beyond requests and the key the outputs differ:\n  2.x: {}\n  rust:  {}", without_requests_and_key(v2), without_requests_and_key(rust)))
}

fn a12_groups(out:&mut Value,scenario:&Value) {
    // D-BINANCE-LEDGER-IDENTITY-A12: newly inserted dust pairs use the complete
    // parent/detail/asset tuple. Every other column remains the recorded 2.x value.
    for change in out["changes"]["account_transactions"].as_array_mut().unwrap() {
        if !change["before"].is_null() {continue;}
        let row=&mut change["after"];
        if !row["group_id"].as_str().is_some_and(|g|g.starts_with("dust_")) {continue;}
        let raw=&row["raw_data"];
        let parent=scenario["steps"].as_array().unwrap().iter().flat_map(|s|s["binance_state"]["dust"].as_array().into_iter().flatten())
            .find(|p|p["userAssetDribbletDetails"].as_array().is_some_and(|ds|ds.contains(raw)));
        if let Some(parent)=parent {
            let parent_id=parent["transId"].as_str().map(str::to_string).or_else(||parent["transId"].as_i64().map(|n|n.to_string()));
            let source=if row["entry_type"]==2 {deltabadger::sync::binance_identity::Source::DustIn}else{deltabadger::sync::binance_identity::Source::DustOut};
            let event=deltabadger::sync::binance_identity::Event::read(source,raw,deltabadger::sync::binance_identity::Context{parent:parent_id.as_deref(),occurred_ms:parent["operateTime"].as_i64(),requested_type:None}).unwrap();
            row["group_id"]=json!(event.group_id());
        }
    }
    let changes=rows(out,"account_transactions");
    for change in &changes {let row=&change["after"];let Some(group)=row["group_id"].as_str().filter(|g|g.starts_with("dustcsv_") && !g.starts_with("dustcsv_a12"))else{continue};
        if row["entry_type"]!=3 {continue;}
        let inn=changes.iter().find(|r|r["after"]["group_id"]==group && r["after"]["entry_type"]==2).unwrap();
        let amount=|r:&Value|deltabadger::v2::BigDec::from_f64(num(&r["base_amount"]).unwrap()).unwrap().to_s_f();
        let at=deltabadger::codec::parse_time(row["transacted_at"].as_str().unwrap()).unwrap().timestamp_micros();
        let tuple=json!([row["user_id"],row["exchange_id"],group,row["base_currency"],amount(row),amount(&inn["after"]),at]).to_string();
        use sha2::Digest;let canonical=format!("dustcsv_a12_v1_{}",hex::encode(sha2::Sha256::digest(tuple.as_bytes())));
        for r in out["changes"]["account_transactions"].as_array_mut().unwrap().iter_mut().filter(|r|r["after"]["group_id"]==group) {r["after"]["group_id"]=json!(canonical);}
    }
}

/// The A12 refusal leaves the unresolved transaction untouched, including speculative
/// CSV stamps. Compare the complete remaining effect to the oracle's intermediate state.
fn binance_a12_refusal(name:&str,dir:&Path,first:&Path,v2:&Value,rust:&Value)->Option<Result<(),String>> {
    let reason=match name {
        "binance-ledger-file_second_after"|"binance-ledger-idless_repeats"|"binance-ledger-preexisting_repeats"|"binance-ledger-known_id_repeat"=>"missing identity evidence: deposit txId",
        "binance-ledger-file_transfers"|"binance-ledger-file_transfer_claimed_once"|"binance-ledger-deposit_600"|"binance-ledger-twin_repeats"|
        // D-BINANCE-DUST-WARNS: the file's lone dust leg is warned about, not refused; the runner's "import anyway" writes it
        // as 2.x does, so api_then_file compares as 2.x wrote it, and file_then_api's sync meets the file's pairs as the other
        // file-first dust does.
        "binance-ledger-file_dust"|"binance-ledger-file_dust_rounding"|"import-file_then_api_transfers"|"import-file_then_api_dust_rounding"|"import-file_then_api_dust"=>"possible nil-ID/CSV twin",
        // #1110: api_then_file_rounding's pair differs from the stored pair: warned, and written on the answer (accepted).
        "import-api_then_file_transfers"|"import-api_then_file_dust"|"import-api_then_file_dust_rounding"=>"",
        _=>return None,
    };
    Some((|| {
        check(key_error(v2).is_null(),"2.x must still accept the ambiguous history")?;
        let scenario=read(&dir.join("scenario.json"));let mut expected=v2.clone();
        let import=name.starts_with("import-");let file_first=name.starts_with("import-file_then_api");
        if import {
            expected["changes"]=read(&first.join(name).join("expected.json"))["changes"].clone();
            // D-BINANCE-DUST-WARNS: api_then_file's lone dust credit (a day after the API's conversion: its own event) is
            // written on the answer, as 2.x inserted it (the matched pairs stay unstamped, as every A12 file twin does).
            if name=="import-api_then_file_dust" {
                let known:Vec<Value>=rows(&expected,"account_transactions").iter().map(|r|r["after"]["id"].clone()).collect();
                let mut added:Vec<Value>=rows(v2,"account_transactions").into_iter().filter(|r|r["before"].is_null() && !known.contains(&r["after"]["id"])).collect();
                assert_eq!(added.len(),1,"the file row 2.x added");
                // #1110: an accepted unit is one `dustacc_a12_v1_` group (its digest is the writer's), its ids stripped.
                for row in added.iter_mut() {
                    let ours=rows(rust,"account_transactions").into_iter().find(|r|r["after"]["id"]==row["after"]["id"]).expect("Rust wrote the accepted row");
                    assert!(ours["after"]["group_id"].as_str().is_some_and(|g|g.starts_with("dustacc_a12_v1_")),"{ours}");
                    row["after"]["group_id"]=ours["after"]["group_id"].clone();row["after"]["tx_id"]=Value::Null;
                }
                expected["changes"]["account_transactions"].as_array_mut().unwrap().extend(added);
            }
            // #1110 API seniority (owner, 2026-12-06; 2.x wrote them): the rounding file's pairs are the API's conversion
            // of those coins at that time as the file states it: skipped, nothing written.
            if name=="import-api_then_file_dust_rounding" {
                let known:Vec<Value>=rows(&expected,"account_transactions").iter().map(|r|r["after"]["id"].clone()).collect();
                let added:Vec<Value>=rows(v2,"account_transactions").into_iter().filter(|r|r["before"].is_null() && !known.contains(&r["after"]["id"])).collect();
                assert_eq!(added.len(),2,"the file rows 2.x added");
                assert!(!rows(rust,"account_transactions").iter().any(|r|r["before"].is_null() && !known.contains(&r["after"]["id"])),"Rust wrote no file dust");
                let n=expected["steps"].as_array().unwrap().iter().position(|s|s.get("import").is_some()).expect("the import step");
                (expected["steps"][n]["import"]["imported"],expected["steps"][n]["import"]["skipped"])=(json!(0),json!(2));
            }
            a12_groups(&mut expected,&scenario);
            // #1110: every accepted unit is one `dustacc_a12_v1_` group, a lone leg too (2.x left it groupless).
            let ours=rows(rust,"account_transactions");
            for row in expected["changes"]["account_transactions"].as_array_mut().unwrap() {
                let Some(group)=ours.iter().find(|r|r["after"]["id"]==row["after"]["id"]).and_then(|r|r["after"]["group_id"].as_str().filter(|g|g.starts_with("dustacc_a12_v1_"))) else {continue};
                row["after"]["group_id"]=json!(group);
            }
        }else{
            let keep_trades=matches!(name,"binance-ledger-file_dust"|"binance-ledger-file_dust_rounding");
            expected["changes"]["account_transactions"].as_array_mut().unwrap().retain(|r|keep_trades && r["before"].is_null() && !r["after"]["tx_id"].as_str().unwrap_or_default().starts_with("dust-"));
        }
        let sync_refused=!import || file_first;
        if sync_refused {
            let mut key=rows(v2,"api_keys")[0].clone();key["after"]=key["before"].clone();
            key["after"]["last_sync_error"]=json!(format!("Binance A12 unresolved: {reason}"));
            expected["changes"]["api_keys"]=json!([key]);
            for step in expected["steps"].as_array_mut().unwrap().iter_mut().filter(|s|s.get("import").is_none()) {step["raised"]=json!(true);}
        }else if import && !reason.is_empty() {
            let n=usize::from(!file_first);expected["steps"][n]["import"]=json!({"imported":0,"duplicates":0,"skipped":0,"unrecognised":[],"unrouted":[],"error":format!("Binance A12 unresolved: {reason}"),"ambiguous":null});
        }
        // Requests still follow the separately tested Rust endpoint/window policy.
        for step in expected["steps"].as_array_mut().unwrap(){step["requests"]=Value::Null;}
        let mut actual=rust.clone();for step in actual["steps"].as_array_mut().unwrap(){step["requests"]=Value::Null;}
        check(expected==actual,&format!("A12 exact effects differ:\n  expected: {expected}\n  actual: {actual}"))
    })())
}

fn binance_ledger(name: &str, dir: &Path, first: &Path, v2: &Value, rust: &Value) -> Option<Result<(), String>> {
    const BESIDE_SYNC: [&str; 6] = ["import-file_then_api_transfers", "import-api_then_file_transfers", "import-file_then_api_dust", "import-api_then_file_dust",
                                    "import-file_then_api_dust_rounding", "import-api_then_file_dust_rounding"];
    if !name.starts_with("binance-ledger-") && !BESIDE_SYNC.contains(&name) { return None; }
    if let Some(verdict)=binance_a12_refusal(name,dir,first,v2,rust) {return Some(verdict);}
    let scenario=read(&dir.join("scenario.json"));let mut expected=v2.clone();a12_groups(&mut expected,&scenario);
    let v2=&expected;
    let refused = |text: &str| -> Result<(), String> {
        check(tx_ids(rust).is_empty() && moved_watermark(rust).is_none(), &format!("Rust stored {:?}", tx_ids(rust)))?;
        check(key_error(rust) == text, &format!("Rust's error: {}", key_error(rust)))
    };
    let v2_has = |ids: &[&str]| check(tx_ids(v2) == ids, &format!("2.x now stores {:?}: drop the listed divergence", tx_ids(v2)));
    let rust_has = |ids: &[&str]| check(tx_ids(rust) == ids, &format!("Rust stores {:?}", tx_ids(rust)));
    const BASIC: [&str; 8] = ["0xd1", "0xd2", "0xw1", "0xw3", "BTCUSDT-10-100", "BTCUSDT-11-101", "ETHBTC-3-7-in", "ETHBTC-3-7-out"];
    Some(match name {
        "binance-ledger-full" | "binance-ledger-idle" | "binance-ledger-other_sources" | "binance-ledger-two_nights" | "binance-ledger-file_transfers"
        | "binance-ledger-file_transfer_claimed_once" | "binance-ledger-file_second_after" | "binance-ledger-deposit_600" | "binance-ledger-idless_repeats"
        | "binance-ledger-preexisting_repeats" | "binance-ledger-known_id_repeat" | "binance-ledger-file_dust" | "binance-ledger-file_dust_rounding"
        | "binance-ledger-twin_repeats" | "binance-ledger-stored_trade_newer" | "binance-ledger-stored_trades_over_500" | "binance-ledger-stored_trade_before_floor" => same_rows_and_watermark(v2, rust),
        // An import beside the sync over the same history, in either order: the sync's requests are its own (above).
        "import-file_then_api_transfers" | "import-api_then_file_transfers" | "import-file_then_api_dust" | "import-api_then_file_dust"
        | "import-file_then_api_dust_rounding" | "import-api_then_file_dust_rounding" => same_rows_and_watermark(v2, rust),
        // Listed divergence: 2.x reads `purchaseAmount`/`rewards` where Binance writes `amount`, and stores 0.
        "binance-ledger-earn_documented_amounts" => (|| {
            // The venue's quantities as the fixture states them (Rust reads `amount`).
            let misread = [("lock-reward-1787184000000-BNB", 0.00120069), ("flex-sub-26055", 100.0), ("lock-sub-26056", 0.5)];
            let mut patched = v2.clone();
            for change in patched["changes"]["account_transactions"].as_array_mut().into_iter().flatten() {
                let tx_id = change["after"]["tx_id"].as_str().unwrap_or_default().to_string();
                let Some(&(_, quantity)) = misread.iter().find(|(id, _)| *id == tx_id) else { continue };
                check(num(&change["after"]["base_amount"]) == Some(0.0), &format!("2.x now reads {tx_id}'s amount: drop the listed divergence"))?;
                let ours = rows(rust, "account_transactions").into_iter().find(|r| r["after"]["tx_id"] == tx_id.as_str()).ok_or(format!("Rust has no {tx_id}"))?;
                check(num(&ours["after"]["base_amount"]) == Some(quantity), &format!("Rust stored {tx_id} as {}, not {quantity}", ours["after"]["base_amount"]))?;
                change["after"]["base_amount"] = ours["after"]["base_amount"].clone();
            }
            same_rows_and_watermark(&patched, rust)
        })(),
        // Listed divergence: Binance refuses flexible rewards without a `type`, which 2.x never sends; 2.x skips the
        // source in silence. Rust asks once per type. Everything else is the same.
        "binance-ledger-flexible_rewards_type" => (|| {
            let flexible = ["flex-reward-1787097600000-USDT", "flex-reward-1787101200000-USDT", "flex-reward-1788393600000-BNB"];
            check(!tx_ids(v2).iter().any(|t| t.starts_with("flex-reward-")), "2.x now reads flexible rewards: drop the listed divergence")?;
            let mut ours: Vec<String> = tx_ids(rust).into_iter().filter(|t| t.starts_with("flex-reward-")).collect();
            ours.sort();
            check(ours == flexible, &format!("Rust's flexible rewards: {ours:?}"))?;
            let mut rest = without_requests_and_key(rust);
            if let Some(changes) = rest["changes"]["account_transactions"].as_array_mut() { changes.retain(|r| !r["after"]["tx_id"].as_str().is_some_and(|t| t.starts_with("flex-reward-"))); }
            check(key_error(rust).is_null(), "Rust's completed run left an error on the key")?;
            check(rest == without_requests_and_key(v2), &format!("beyond the flexible rewards the rows differ:\n  2.x: {}\n  rust:  {rest}", without_requests_and_key(v2)))
        })(),
        "binance-ledger-earn_fails" => (|| {
            check(!tx_ids(v2).is_empty() && !tx_ids(v2).iter().any(|t| t.starts_with("lock-reward-")), "2.x no longer skips a failed earn read: drop the listed divergence")?;
            refused(r#"{"code":-1003,"msg":"Too many requests."}"#)
        })(),
        // Both fail at the deposits with the venue's body, store nothing, and go on to the transfer matcher.
        "binance-ledger-deposit_fails" => check(without_requests_and_key(v2) == without_requests_and_key(rust) && rows(v2, "api_keys") == rows(rust, "api_keys"), "both fail alike"),
        // Listed divergences: Rust reads what 2.x misses.
        "binance-ledger-crypto_pair_later" => v2_has(&["BTCUSDT-12-102"]).and_then(|()| rust_has(&["BTCUSDT-12-102", "ETHBTC-4-8-in", "ETHBTC-4-8-out"])),
        "binance-ledger-over_500_trades" => (|| {
            check(tx_ids(v2).len() == 504 && !tx_ids(v2).contains(&"BTCUSDT-1-1".to_string()), "2.x now reads more than the 500 most recent trades: drop the listed divergence")?;
            check(tx_ids(rust).len() == 505 && tx_ids(rust).contains(&"BTCUSDT-1-1".to_string()), &format!("Rust stored {} rows", tx_ids(rust).len()))
        })(),
        "binance-ledger-deposit_credited" => (|| {
            check(!tx_ids(v2).contains(&"0xd9".to_string()), "2.x now stores a credited deposit: drop the listed divergence")?;
            check(tx_ids(rust).first().map(String::as_str) == Some("0xd9"), &format!("Rust stores {:?}", tx_ids(rust)))
        })(),
        "binance-ledger-pending_withdrawal" => (|| {
            v2_has(&["0xd4"])?;
            rust_has(&["0xd4", "0xw5"])?;
            check(rows(rust, "api_keys")[0]["after"]["last_synced_at"] == "2026-09-18 00:00:00", "after the withdrawal settles the watermark moves on")
        })(),
        "binance-ledger-symbol_fails" => v2_has(&BASIC[..6]).and_then(|()| refused(r#"{"code":-1003,"msg":"Too many requests."}"#)),
        "binance-ledger-away_100_days" => v2_has(&[]).and_then(|()| rust_has(&["0xd6"])),
        "binance-ledger-garbage_amount" => (|| {
            check(rows(v2, "account_transactions").iter().any(|r| r["after"]["tx_id"] == "0xd7" && num(&r["after"]["base_amount"]) == Some(0.0)), "2.x no longer stores a garbage amount as 0: drop the listed divergence")?;
            refused("deposit: unreadable amount: not a plain decimal number")
        })(),
        // Binance.US: Binance's walk with its own source list. Neither side asks a source Exchanges::BinanceUs makes a no-op,
        // and the rows (dividends included, converts, fiat, dust and earn not) are 2.x's.
        "binance-ledger-us_every_source" | "binance-ledger-us_two_nights" => (|| {
            const NOT_ON_US: [&str; 6] = ["/sapi/v1/convert/", "/sapi/v1/fiat/", "/sapi/v1/asset/dribblet", "/sapi/v1/simple-earn/", "/sapi/v1/margin/", "/api/v1/income"];
            for (side, out) in [("2.x", v2), ("Rust", rust)] {
                for request in out["steps"].as_array().into_iter().flatten().flat_map(|s| s["requests"].as_array().cloned().unwrap_or_default()) {
                    let path = request[0].as_str().unwrap_or_default();
                    check(!NOT_ON_US.iter().any(|p| path.contains(p)), &format!("{side} asked Binance.US {path}"))?;
                }
            }
            check(tx_ids(rust).iter().any(|t| t.starts_with("dividend-")), "no dividend read")?;
            same_rows_and_watermark(v2, rust)
        })(),
        _ => Err(format!("{name} is not compared")),
    })
}

/// D-KUCOIN-TRANSFER-PIN: Rust bounds every deposits or withdrawals page after the first with `endAt` = the first page's
/// newest `createdAt` + 1 ms (a transfer arriving mid-walk shifts no page); 2.x sends none. Everything else, the
/// stored rows included, is 2.x's. Each such `endAt` is checked against the first page's answer in the scenario's
/// script, then removed; None when Rust sent no pinned page (the scenario is compared whole).
fn kucoin_transfer_pin(name: &str, dir: &std::path::Path, v2: &Value, rust: &Value) -> Option<Result<(), String>> {
    const TRANSFERS: [&str; 2] = ["GET /api/v1/deposits", "GET /api/v1/withdrawals"];
    if !name.starts_with("kucoin-ledger-") { return None; }
    let scenario = read(&dir.join("scenario.json"));
    let mut stripped = rust.clone();
    let mut pinned = 0;
    for (i, step) in stripped["steps"].as_array_mut().into_iter().flatten().enumerate() {
        let mut first_page_answer: std::collections::HashMap<&str, usize> = Default::default();
        let mut served: std::collections::HashMap<String, usize> = Default::default();
        for request in step["requests"].as_array_mut().into_iter().flatten() {
            let path = request[0].as_str().unwrap_or_default().to_string();
            let Some(&transfer) = TRANSFERS.iter().find(|t| **t == path) else { continue };
            let n = served.entry(path.clone()).or_default();
            let query = request[1].as_array_mut().unwrap();
            let param = |k: &str, q: &Vec<Value>| q.iter().find(|p| p[0] == k).map(|p| p[1].as_str().unwrap_or_default().to_string());
            if param("currentPage", query).as_deref() == Some("1") { first_page_answer.insert(transfer, *n); }
            else if let Some(end_at) = param("endAt", query) {
                let Some(&answer) = first_page_answer.get(transfer) else { return Some(Err(format!("{path}: a pinned page before the first"))) };
                let items = &scenario["steps"][i]["kucoin"][transfer][answer]["body"]["data"]["items"];
                let newest = items.as_array().into_iter().flatten().filter_map(|t| t["createdAt"].as_i64()).max();
                if newest.map(|n| (n + 1).to_string()) != Some(end_at.clone()) { return Some(Err(format!("{path}: endAt {end_at}, the first page's newest is {newest:?}"))); }
                query.retain(|p| p[0] != "endAt");
                pinned += 1;
            }
            *n += 1;
        }
    }
    if pinned == 0 { return None; }
    Some(check(stripped == *v2, &format!("beyond the transfer pin the outputs differ:\n  2.x: {v2}\n  rust:  {stripped}")))
}

/// D-PENDING-TRANSFERS / D-MEXC-HISTORY-GAP. These recorded replies contain pending states that
/// 2.x drops. Validate the exact held watermark and resulting request bounds; all other output stays equal.
fn transfer_watermarks(name: &str, dir: &Path, v2: &Value, rust: &Value) -> Option<Result<(), String>> {
    let pending = match name {
        "mexc-ledger-week" | "mexc-ledger-two_nights" | "bitvavo-ledger-week" | "bitvavo-ledger-two_nights" => Some("2026-09-16 00:00:00"),
        "mexc-ledger-no_permission_mid" => Some("2026-09-18 00:00:00"),
        "bitget-ledger-week" | "bitget-ledger-full" | "bitget-ledger-two_nights" | "bitget-ledger-transfer_pages" => Some("2026-09-17 00:00:00"),
        "bingx-ledger-pending" => Some("2026-09-18 00:00:00"),
        "mexc-ledger-full" | "mexc-ledger-away_100_days" => None,
        _ => return None,
    };
    Some((|| {
        let mut expected = v2.clone();
        if let Some(pending) = pending {
            check(key_error(v2).is_null(), "2.x fixture no longer succeeds")?;
            let changes = &mut expected["changes"]["api_keys"];
            if changes.as_array().is_some_and(Vec::is_empty) {
                // The pending-only fixture leaves 2.x's key unchanged. Assert every changed column in Rust.
                let ours = rows(rust,"api_keys");
                check(ours.len()==1 && ours[0]["before"]["last_synced_at"]=="2026-09-15 00:00:00", "pending-only fixture's prior watermark changed")?;
                let mut change=ours[0].clone();
                change["after"]=change["before"].clone();
                change["after"]["updated_at"]=json!("2026-09-20 02:00:00.250000");
                *changes=json!([change]);
            }
            for change in changes.as_array_mut().unwrap() { change["after"]["last_synced_at"]=json!(pending); }
            let start = deltabadger::codec::parse_time(pending).unwrap().timestamp_millis() - 25*3_600_000;
            for step in expected["steps"].as_array_mut().unwrap().iter_mut().skip(1) {
                for request in step["requests"].as_array_mut().unwrap() {
                    for p in request[1].as_array_mut().unwrap() { if p[0]=="startTime" || p[0]=="start" { p[1]=json!(start.to_string()); } }
                }
            }
        }
        if matches!(name,"mexc-ledger-full" | "mexc-ledger-away_100_days") {
            let end = 1_789_869_600_249_i64; // 2.x Float milliseconds at the fixture clock
            let start = end - 90*86_400_000;
            let requests=expected["steps"][0]["requests"].as_array_mut().unwrap();
            let mut rebuilt=vec![];
            let mut seen=std::collections::HashSet::new();
            for request in requests.iter() {
                let path=request[0].as_str().unwrap_or_default();
                if !matches!(path,"GET /api/v3/capital/deposit/hisrec" | "GET /api/v3/capital/withdraw/history") { rebuilt.push(request.clone()); continue; }
                if !seen.insert(path.to_string()) { continue; }
                let mut from=start;
                while from<end {
                    let to=(from+7*86_400_000).min(end);
                    let mut request=request.clone();
                    for p in request[1].as_array_mut().unwrap() { if p[0]=="startTime" { p[1]=json!(from.to_string()); } else if p[0]=="endTime" { p[1]=json!(to.to_string()); } }
                    rebuilt.push(request); from=to+1;
                }
            }
            *requests=rebuilt;
            if name=="mexc-ledger-away_100_days" {
                for change in expected["changes"]["api_keys"].as_array_mut().unwrap() {
                    change["after"]["last_sync_error"]=json!("Transfer history gap: the venue can no longer serve 2026-06-10 23:00:00 to 2026-06-22 02:00:00.250000. Import an account statement for this interval.");
                }
            }
        }
        if name.starts_with("mexc-") {
            let scenario=read(&dir.join("scenario.json"));
            for step in expected["steps"].as_array_mut().unwrap() {
                for request in step["requests"].as_array_mut().unwrap() { resign_transfer_request(request, scenario["credentials"]["secret"].as_str().unwrap()); }
            }
        }
        check(expected==*rust,&format!("{name}: differs beyond the named pending/history correction\nexpected: {expected}\nrust: {rust}"))
    })())
}

// These transfer queries contain ASCII currency codes and integers. Their signature must cover the changed bounds/status.
fn resign_transfer_request(request: &mut Value, secret: &str) {
    let q=request[1].as_array_mut().unwrap();
    if !q.iter().any(|p| p[0]=="signature") { return; }
    let query=q.iter().filter(|p| p[0]!="signature").map(|p| format!("{}={}",p[0].as_str().unwrap(),p[1].as_str().unwrap())).collect::<Vec<_>>().join("&");
    let signature=deltabadger::venue::binance::sign(secret,&query);
    for p in q { if p[0]=="signature" { p[1]=json!(signature); } }
}

/// D-PENDING-TRANSFERS: success-only requests cannot reveal transfers whose settlement is delayed.
/// KuCoin removes that filter; Bitrue's API defaults to status 0, so every status is explicitly paged.
/// Existing successful requests and every database effect must still match the oracle here.
fn transfer_status_reads(name: &str, dir: &Path, v2: &Value, rust: &Value) -> Option<Result<(), String>> {
    if v2 == rust { return None; }
    if name.starts_with("kucoin-ledger-") {
        let mut expected = v2.clone();
        for step in expected["steps"].as_array_mut().into_iter().flatten() {
            for request in step["requests"].as_array_mut().into_iter().flatten() {
                if matches!(request[0].as_str(), Some("GET /api/v1/deposits" | "GET /api/v1/withdrawals")) {
                    request[1].as_array_mut().unwrap().retain(|p| p[0] != "status");
                }
            }
        }
        return Some(kucoin_transfer_pin(name, dir, &expected, rust).unwrap_or_else(|| check(expected == *rust, "D-PENDING-TRANSFERS: KuCoin differs beyond the success filter")));
    }
    if !name.starts_with("bitrue-ledger-") || name == "bitrue-ledger-repeated_page" { return None; }
    Some((|| {
        let mut stripped = rust.clone();
        let mut additional = 0;
        for (i, step) in stripped["steps"].as_array_mut().into_iter().flatten().enumerate() {
            let requests = step["requests"].as_array_mut().unwrap();
            let mut kept = vec![];
            for request in requests.iter() {
                let path = request[0].as_str().unwrap_or_default();
                let deposit = path == "GET /api/v1/deposit/history";
                if !deposit && path != "GET /api/v1/withdraw/history" { kept.push(request.clone()); continue; }
                let q = request[1].as_array().unwrap();
                let status = q.iter().find(|p| p[0] == "status").and_then(|p| p[1].as_str()).unwrap_or_default();
                if status == if deposit { "1" } else { "5" } { kept.push(request.clone()); continue; }
                check(if deposit { status == "0" } else { ["0","1","2","3","4","6"].contains(&status) }, "unexpected Bitrue transfer status read")?;
                let mut success = request.clone();
                for p in success[1].as_array_mut().unwrap() { if p[0] == "status" { p[1] = json!(if deposit { "1" } else { "5" }); } }
                let scenario=read(&dir.join("scenario.json"));
                let secret=scenario["credentials"]["secret"].as_str().unwrap();
                let mut signed=request.clone(); resign_transfer_request(&mut signed,secret);
                check(signed==*request,"Bitrue status request has an incorrect signature")?;
                resign_transfer_request(&mut success,secret);
                check(v2["steps"][i]["requests"].as_array().unwrap().contains(&success), "Bitrue added a request outside the original paged history")?;
                additional += 1;
            }
            *requests = kept;
        }
        check(additional > 0, "no additional Bitrue status was read")?;
        check(stripped == *v2, "D-PENDING-TRANSFERS: Bitrue differs beyond additional status requests")
    })())
}

/// R: a seeded legacy price has no producer digest and cannot be reused by a fresh sync.
const UNKNOWN_PRICE_ORIGIN:&[&str]=&["binance-balances-stale_and_gone", "kucoin-balances-stale_and_gone", "gemini-balances-stale_and_gone", "bitget-balances-stale_and_gone", "hyperliquid-balances-stale_and_gone", "balances-market_fails", "balances-market_partial", "balances-snapshots_fail", "balances-unreadable_price_-Infinity_stale", "balances-unreadable_price_Infinity_stale", "balances-unreadable_price_NaN_stale", "balances-unreadable_price_garbage_stale"];
fn unknown_price_origin(name:&str,v2:&Value,rust:&Value)->Option<Result<(),String>> {
    if !UNKNOWN_PRICE_ORIGIN.contains(&name){return None;}
    Some((|| {
        let mut expected=v2.clone();
        let rows=expected["changes"]["account_balances"].as_array_mut().ok_or("missing balance changes")?;
        let actual=rust["changes"]["account_balances"].as_array().ok_or("missing Rust balance changes")?;
        let mut reviewed=0;
        for row in rows {
            let Some(ours)=actual.iter().find(|other|other["id"]==row["id"]) else {return Err("missing balance id".into());};
            if row["after"].is_null() || row["after"]["usd_price"]==ours["after"]["usd_price"]{continue;}
            if row["before"]["usd_price"].is_null() || row["after"]["usd_price"]!=row["before"]["usd_price"] || row["after"]["priced_at"]!=row["before"]["priced_at"] || row["after"]["usd_value"].is_null(){return Err("2.x no longer reuses exactly the legacy price".into());}
            for column in ["usd_price","usd_value","priced_at"] {
                if !ours["after"][column].is_null(){return Err(format!("Rust reused an unknown-origin {column}"));}
                row["after"][column]=Value::Null;
            }
            reviewed+=1;
        }
        if reviewed!=1{return Err(format!("expected exactly one reviewed price, found {reviewed}"));}
        if expected==*rust{Ok(())}else{Err("a field besides the reviewed unavailable price differs".into())}
    })())
}

#[tokio::test(flavor = "current_thread")]
async fn v2_and_rust_write_identical_rows_across_the_sync_grid() -> Result<(), Box<dyn std::error::Error>> {
    let v2_root = tempfile::tempdir().unwrap();
    let rust_root = tempfile::tempdir().unwrap();
    built_grid(v2_root.path());
    add_unreadable_price_scenarios(v2_root.path());
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(v2_root.path()).unwrap().map(|e| e.unwrap().path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    let named = |prefix: &str| dirs.iter().filter(|d| d.file_name().unwrap().to_string_lossy().starts_with(prefix)).count();
    assert_eq!([named("ledger-"), named("balances-"), named("binance-balances-"), named("binance-ledger-"), named("import-"), named("kucoin-ledger-"), named("kucoin-balances-"),
                named("bitvavo-ledger-"), named("bitvavo-balances-"), named("gemini-ledger-"), named("gemini-balances-"), named("bitget-ledger-"), named("bitget-balances-"),
                named("mexc-ledger-"), named("mexc-balances-"), named("hyperliquid-ledger-"), named("hyperliquid-balances-"), named("bybit-ledger-"), named("bybit-balances-"), named("bitrue-ledger-"), named("bitrue-balances-"), named("coinbase-ledger-"), named("coinbase-balances-"), named("bingx-ledger-"), named("bingx-balances-"), named("kraken-balances-"), named("kraken-ledger-"), named("cg-"), dirs.len()],
               [58, 44, 21, 30, 21, 12, 16, 11, 10, 11, 11, 13, 12, 14, 12, 11, 10, 12, 8, 18 + 3 + 10, 5, 12, 4, 18 + 2 + 26, 5, 11, 19, 9, 270 + 26 + 21 + 20 + 18 + 3 + 10 + 5 + 12 + 4 + 18 + 2 + 26 + 5 + 11 + 19 + 9], "the sync grid: 270 existing + 26 MEXC + 21 Hyperliquid + 20 Bybit + 36 Bitrue scenarios (including ten listing shapes) + 12 Coinbase ledger + 4 Coinbase balances + 51 BingX scenarios (including 26 account and listing shapes) + 11 Kraken balances + 19 Kraken ledger + 9 CoinGecko-priced balances (PLAN-A17 A17-3)");
    for d in &dirs { copy_dir(d, &rust_root.path().join(d.file_name().unwrap())); } // before 2.x writes to its copies
    // Rust's side starts as `serve` does: with this build's Rust migrations applied. parity::snapshot compares 2.x's
    // tables only (parity::TABLES), so Rust's own tables stay out of the comparison.
    for d in &dirs {
        let c = rusqlite::Connection::open(rust_root.path().join(d.file_name().unwrap()).join("production.sqlite3")).unwrap();
        deltabadger::store::test_support::migrate(&c).expect("this build's Rust migrations apply");
    }
    // Record the exact intermediate state before the A12 refusal. These are disposable
    // oracle copies of six existing cases; no fixture or 2.x source is changed.
    let a12_first=tempfile::tempdir()?;
    for d in dirs.iter().filter(|d|d.file_name().unwrap().to_string_lossy().starts_with("import-api_then_file") || d.file_name().unwrap().to_string_lossy().starts_with("import-file_then_api")) {
        let into=a12_first.path().join(d.file_name().unwrap());copy_dir(d,&into);
        let mut scenario=read(&into.join("scenario.json"));scenario["steps"].as_array_mut().unwrap().truncate(1);
        std::fs::write(into.join("scenario.json"),scenario.to_string())?;
    }
    assert_eq!(std::fs::read_dir(a12_first.path())?.count(),2*3,"two import/API orders for transfers, dust and rounded dust");
    v2(&["record",a12_first.path().to_str().unwrap()]);
    v2(&["record", v2_root.path().to_str().unwrap()]);

    let cipher = cipher();
    let ported = ["ledger-", "balances-", "binance-balances-", "binance-ledger-", "import-", "kucoin-ledger-", "kucoin-balances-", "bitvavo-ledger-", "bitvavo-balances-",
                  "gemini-ledger-", "gemini-balances-", "bitget-ledger-", "bitget-balances-", "mexc-ledger-", "mexc-balances-", "hyperliquid-ledger-", "hyperliquid-balances-", "bybit-ledger-", "bybit-balances-", "bitrue-ledger-", "bitrue-balances-", "coinbase-ledger-", "coinbase-balances-", "bingx-ledger-", "bingx-balances-", "kraken-balances-", "kraken-ledger-", "cg-"];
    let mut outputs: Vec<(String, Value, Value)> = vec![];
    for d in &dirs {
        let name = d.file_name().unwrap().to_string_lossy().to_string();
        if !ported.iter().any(|p| name.starts_with(p)) { continue; }
        let rust_out = deltabadger::sync::parity::run(&rust_root.path().join(&name), cipher.clone()).await.unwrap_or_else(|e| panic!("{name}: {e:?}"));
        outputs.push((name, read(&d.join("expected.json")), rust_out));
    }
    let (mut failures, mut divergences) = (vec![], vec![]);
    for (name, v2_out, rust_out) in &outputs {
        match alpaca_split_grouping(name, v2_out, rust_out).or_else(|| ibkr_removed(name, v2_out, rust_out)).or_else(|| transfer_watermarks(name, &rust_root.path().join(name), v2_out, rust_out).or_else(|| transfer_status_reads(name, &rust_root.path().join(name), v2_out, rust_out)).or_else(|| listed_kraken(name, &v2_root.path().join(name), &rust_root.path().join(name), v2_out, rust_out)).or_else(|| bingx_page(name, v2_out, rust_out)).or_else(|| bitrue_page(name, v2_out, rust_out)).or_else(|| coinbase_size(name,v2_out,rust_out)).or_else(|| kucoin_transfer_pin(name, &rust_root.path().join(name), v2_out, rust_out)).or_else(|| unknown_price_origin(name,v2_out,rust_out)).or_else(|| cg_cash_at_coin_market(name,v2_out,rust_out)).or_else(||binance_ledger(name, &rust_root.path().join(name), a12_first.path(), v2_out, rust_out)).or_else(||listed(name, v2_out, rust_out))) {
            Some(Err(e)) => failures.push(format!("{name} (listed divergence): {e}\n  2.x: {v2_out}\n  rust:  {rust_out}")),
            Some(Ok(())) => { divergences.push(name.as_str()); assert_ne!(v2_out, rust_out, "{name}: a listed divergence that no longer differs"); }
            None if v2_out != rust_out => failures.push(format!("{name}\n  2.x: {v2_out}\n  rust:  {rust_out}")),
            None => {}
        }
    }
    assert!(failures.is_empty(), "{} of {} scenarios differ:\n{}", failures.len(), outputs.len(), failures.join("\n"));
    let mut expected=["import-ibkr_luna", "import-ibkr_luna_no_terra", "binance-ledger-flexible_rewards_type", "binance-ledger-other_sources", "binance-ledger-two_nights", "binance-ledger-earn_documented_amounts", "binance-ledger-earn_fails", "binance-ledger-crypto_pair_later", "binance-ledger-over_500_trades", "binance-ledger-deposit_credited", "binance-ledger-pending_withdrawal",
                      "binance-ledger-symbol_fails", "binance-ledger-away_100_days", "binance-ledger-garbage_amount", "binance-ledger-us_every_source", "binance-ledger-us_two_nights",
                      "binance-ledger-full", "binance-ledger-idle", "binance-ledger-deposit_fails", "binance-ledger-file_transfers", "binance-ledger-file_transfer_claimed_once", "binance-ledger-file_second_after", "binance-ledger-deposit_600", "binance-ledger-idless_repeats", "binance-ledger-preexisting_repeats", "binance-ledger-known_id_repeat", "binance-ledger-file_dust", "binance-ledger-file_dust_rounding", "binance-ledger-twin_repeats", "binance-ledger-stored_trade_newer", "binance-ledger-stored_trades_over_500", "binance-ledger-stored_trade_before_floor", "import-file_then_api_transfers", "import-api_then_file_transfers", "import-file_then_api_dust", "import-api_then_file_dust", "import-file_then_api_dust_rounding", "import-api_then_file_dust_rounding", "binance-balances-blank_free", "binance-balances-garbage_free", "binance-balances-whitespace_free", "binance-balances-rate_spelling", "binance-balances-rate_zero_padded", "binance-balances-price_underscore_exponent", "binance-balances-no_rate", "balances-account_null", "balances-no_trade_keeps_last_price", "balances-no_trade_market_price", "balances-no_trade_unpriced", "balances-positions_not_array", "ledger-pages_stalled", "ledger-split_hostile_quantity", "kucoin-ledger-pages"].to_vec();
    expected.extend_from_slice(&["ledger-asset_ids", "ledger-split_forward", "ledger-split_reverse", "ledger-split_three_legs", "ledger-split_third_leg_later", "ledger-split_fractional", "ledger-split_unmerged", "ledger-split_legs_apart", "ledger-split_overlap_new_leg_first", "ledger-split_two_on_one_date", "ledger-split_two_near_one_on_one_date", "ledger-split_two_alike_on_one_date", "ledger-split_leg_changed", "ledger-split_overlap_new_leg_last", "ledger-split_across_pages", "ledger-split_add_then_pair", "ledger-split_remove_then_pair", "ledger-split_pair_then_leg", "ledger-split_future", "ledger-split_untraded_symbol", "ledger-split_old", "ledger-split_holders", "ledger-split_nested_duplicate_keys"]);
    expected.push("bybit-ledger-stuck");
    expected.extend_from_slice(&["coinbase-ledger-size_in_quote","coinbase-ledger-quote_swap"]);
    expected.extend_from_slice(UNKNOWN_PRICE_ORIGIN);
    expected.extend_from_slice(&CG_CASH_AT_COIN_MARKET);
    expected.push("bitrue-ledger-repeated_page");
    expected.push("bingx-ledger-repeated_page");
    expected.push("kraken-balances-full");
    // Every Kraken ledger scenario: Rust's cursor walks (D-KR-W) never send 2.x's requests.
    expected.extend(dirs.iter().map(|d| d.file_name().unwrap().to_string_lossy().to_string()).filter(|n| n.starts_with("kraken-ledger-")).map(|n| &*Box::leak(n.into_boxed_str())));
    expected.extend_from_slice(&["balances-snapshots_network", "ledger-long_error", "ledger-network_pre_send"]);
    expected.extend_from_slice(&[
        "bingx-ledger-pending", "bitvavo-ledger-week", "bitvavo-ledger-two_nights",
        "bitget-ledger-week", "bitget-ledger-full", "bitget-ledger-two_nights", "bitget-ledger-transfer_pages",
        "mexc-ledger-week", "mexc-ledger-two_nights", "mexc-ledger-no_permission_mid", "mexc-ledger-full", "mexc-ledger-away_100_days",
        "kucoin-ledger-week", "kucoin-ledger-full", "kucoin-ledger-two_nights", "kucoin-ledger-cap_split", "kucoin-ledger-throttled",
        "kucoin-ledger-error_envelope", "kucoin-ledger-network", "kucoin-ledger-nothing",
        "bitrue-ledger-bot_order_pair", "bitrue-ledger-full", "bitrue-ledger-halving", "bitrue-ledger-listing_empty_object_symbols",
        "bitrue-ledger-listing_empty_symbols", "bitrue-ledger-listing_missing_symbols", "bitrue-ledger-listing_null_symbols",
        "bitrue-ledger-listing_string_symbols", "bitrue-ledger-no_permission", "bitrue-ledger-nothing", "bitrue-ledger-offset",
        "bitrue-ledger-sold_out", "bitrue-ledger-symbol_gone", "bitrue-ledger-symbol_gone_200", "bitrue-ledger-two_nights", "bitrue-ledger-two_years", "bitrue-ledger-week",
    ]);
    expected.sort();
    assert_eq!(divergences,expected,"the remaining divergences and all reviewed R legacy prices");

    // What the grid must have exercised, read from 2.x's own output: a scenario that silently stopped doing its thing
    // (a renamed column, a changed default) would otherwise still pass by agreeing on nothing.
    let v2_of = |name: &str| read(&v2_root.path().join(name).join("expected.json"));
    // PLAN-A17 A17-3: each CoinGecko-priced balance case asked CoinGecko as it says, read from 2.x's own requests.
    let cg_asked = |name: &str, step: usize| v2_of(name)["steps"][step]["requests"].as_array().unwrap().iter()
        .filter_map(|r| r[0].as_str().filter(|p| matches!(*p, "GET /api/v3/simple/price" | "GET /api/v3/exchange_rates")).map(str::to_string)).collect::<Vec<_>>();
    assert_eq!(cg_asked("cg-balances-partial", 1), ["GET /api/v3/exchange_rates", "GET /api/v3/simple/price"], "one batched price request, the rates for the cash");
    assert!(cg_asked("cg-balances-blank_key", 0).is_empty(), "a blank key asks nothing");
    for name in ["cg-fallback-failure", "cg-fallback-env_key", "cg-none-direct"] { assert_eq!(cg_asked(name, 0), ["GET /api/v3/simple/price"], "{name}"); }
    for name in ["cg-fallback-transient", "cg-fallback-partial", "cg-fallback-no_fx_fallback"] { assert!(cg_asked(name, 0).is_empty(), "{name}: no fallback"); }
    let first_night = rows(&v2_of("cg-balances-partial"), "account_balances").iter().filter(|r| r["after"]["priced_at"].as_str().is_some_and(|t| t.starts_with("2026-09-20"))).count();
    assert_eq!(first_night, 1, "the coin CoinGecko left out keeps the first night's price");
    for shape in ["null", "array", "object_symbols", "number_symbols", "false_symbols"] {
        let out = v2_of(&format!("bitrue-ledger-listing_{shape}"));
        assert_eq!(out["steps"][0]["raised"], true, "{shape}: 2.x raises on the listing");
        assert!(rows(&out, "account_transactions").is_empty(), "{shape}: no history is stored");
        assert_eq!(out["steps"][0]["requests"].as_array().unwrap().len(), 2, "{shape}: only account and listing are read");
        for key in rows(&out, "api_keys") {
            assert_eq!(key["before"]["last_synced_at"], key["after"]["last_synced_at"], "{shape}: the watermark stays put");
        }
    }
    for shape in ["missing_symbols", "null_symbols", "empty_symbols", "empty_object_symbols", "string_symbols"] {
        let out = v2_of(&format!("bitrue-ledger-listing_{shape}"));
        assert_eq!(out["steps"][0]["raised"], false, "{shape}: 2.x accepts empty discovery");
        assert_eq!(rows(&out, "account_transactions").len(), 1, "{shape}: the deposit is still imported");
        assert!(!out["steps"][0]["requests"].as_array().unwrap().iter().any(|r| r[0] == "GET /api/v2/myTrades"), "{shape}: no trades are requested");
    }
    // BingX: the account and listing shapes 2.x raises on leave no history and keep the watermark; the empty ones still import.
    for (source, shapes) in [("account", &["null", "array", "data_array", "data_string", "object_rows", "number_rows", "false_rows"][..]),
                             ("info", &["null", "array", "data_array", "data_string", "object_rows", "number_rows", "false_rows", "string_rows", "empty_row"][..])] {
        for shape in shapes {
            let out = v2_of(&format!("bingx-ledger-{source}_{shape}"));
            assert_eq!(out["steps"][0]["raised"], true, "{source} {shape}: 2.x raises");
            assert!(rows(&out, "account_transactions").is_empty(), "{source} {shape}: no history is stored");
            assert!(!out["steps"][0]["requests"].as_array().unwrap().iter().any(|r| r[0] == "GET /openApi/spot/v1/trade/myTrades"), "{source} {shape}: no trades are requested");
            for key in rows(&out, "api_keys") { assert_eq!(key["before"]["last_synced_at"], key["after"]["last_synced_at"], "{source} {shape}: the watermark stays put"); }
        }
    }
    for shape in ["account_missing_data", "account_null_rows", "account_empty_rows", "account_string_rows", "account_empty_row", "info_missing_data", "info_null_rows", "info_empty_rows"] {
        let out = v2_of(&format!("bingx-ledger-{shape}"));
        assert_eq!(out["steps"][0]["raised"], false, "{shape}: 2.x accepts empty discovery");
        assert_eq!(rows(&out, "account_transactions").len(), 1, "{shape}: the deposit is still imported");
    }
    // A file transfer an API row pairs with takes its id in place; one with two candidates, or out of reach, does not.
    let claimed = |name: &str| -> (Vec<String>, Vec<String>) {
        let ids = |before_null: bool| rows(&v2_of(name), "account_transactions").iter()
            .filter(|r| if before_null { r["before"].is_null() } else { !r["before"].is_null() && r["before"]["tx_id"].is_null() })
            .filter_map(|r| r["after"]["tx_id"].as_str().map(str::to_string)).collect::<Vec<_>>();
        let mut both = (ids(false), ids(true));
        both.0.sort();
        both
    };
    // Bitvavo (plan VB slice A3): the boundary row read twice is stored once and the equal pair twice; a full page with
    // nothing new fails; the markets come from the transfers, the balance (in order too) and the stored sales.
    let bitvavo = |name: &str| rows(&v2_of(name), "account_transactions").iter().filter(|r| r["before"].is_null()).map(|r| r["after"].clone()).collect::<Vec<_>>();
    let boundary = bitvavo("bitvavo-ledger-boundary");
    assert_eq!((boundary.len(), boundary.iter().filter(|r| num(&r["base_amount"]) == Some(5.0)).count()), (1001, 2), "998 + the pair + the older BTC");
    assert!(key_error(&v2_of("bitvavo-ledger-nothing_new")).as_str().is_some_and(|e| e.contains("returned a full page with nothing new")));
    let asked = |name: &str| v2_of(name)["steps"][0]["requests"].as_array().unwrap().iter().filter(|r| r[0] == "GET /v2/trades")
        .map(|r| r[1].as_array().unwrap().iter().find(|p| p[0] == "market").unwrap()[1].clone()).collect::<Vec<_>>();
    assert_eq!(asked("bitvavo-ledger-discovery"), [json!("ETH-BTC"), json!("ADA-EUR")]);
    assert_eq!(asked("bitvavo-ledger-week"), [json!("BTC-EUR")], "a pending deposit names no market");
    assert_eq!(bitvavo("bitvavo-ledger-trade_pages").len(), 1002, "a full page, then the next before its oldest id");
    let week: Vec<i64> = bitvavo("bitvavo-ledger-week").iter().map(|r| r["entry_type"].as_i64().unwrap()).collect();
    assert_eq!(week, [4, 4, 4, 5, 1, 0], "kept transfers, then the window's trades");
    // Bitget (plan VB slice A4): fills, then deposits, then withdrawals, a record at status `success` only; a window edge read
    // twice and two equal id-less fills are one row each; a full page goes on by idLessThan; a refused wallet scope is empty.
    let bitget = |name: &str| rows(&v2_of(name), "account_transactions").iter().filter(|r| r["before"].is_null()).map(|r| r["after"].clone()).collect::<Vec<_>>();
    let week: Vec<(i64, String)> = bitget("bitget-ledger-week").iter().map(|r| (r["entry_type"].as_i64().unwrap(), r["tx_id"].as_str().unwrap_or_default().to_string())).collect();
    assert_eq!(week, [(1, "9003".into()), (0, "9002".into()), (0, "9001".into()), (4, "deposit-d3".into()), (4, "deposit-d1".into()), (5, "withdrawal-w2".into())]);
    assert_eq!(bitget("bitget-ledger-week").iter().find(|r| r["entry_type"] == 5).map(|r| num(&r["fee_amount"])), Some(Some(1.0)), "fee.abs (G7)");
    assert_eq!((bitget("bitget-ledger-window_edge").len(), bitget("bitget-ledger-bare_fills").len()), (1, 2));
    assert_eq!((bitget("bitget-ledger-fill_pages").len(), bitget("bitget-ledger-transfer_pages").len(), bitget("bitget-ledger-no_wallet_scope").len()), (103, 102, 3));
    let paged = |name: &str, path: &str| v2_of(name)["steps"][0]["requests"].as_array().unwrap().iter().filter(|r| r[0] == path)
        .map(|r| r[1].as_array().unwrap().iter().find(|p| p[0] == "idLessThan").map(|p| p[1].clone()).unwrap_or(Value::Null)).collect::<Vec<_>>();
    assert_eq!(paged("bitget-ledger-fill_pages", "GET /api/v2/spot/trade/fills"), [Value::Null, json!("4901")]);
    assert_eq!(paged("bitget-ledger-transfer_pages", "GET /api/v2/spot/wallet/deposit-records"), [Value::Null, json!("p401")]);
    assert!(paged("bitget-ledger-full", "GET /api/v2/spot/wallet/deposit-records").len() > 30, "window by window from 2018-04-01");
    assert!(key_error(&v2_of("bitget-ledger-fills_refused")).as_str().is_some_and(|e| e.contains("Incorrect permissions")));
    assert_eq!(key_error(&v2_of("bitget-ledger-envelope_error")), json!("Bitget ledger read failed: 40015 System is abnormal"));
    // MEXC (plan VB slice A5): a full page is read again in halves and only the halves' rows are kept; 700007 in a half drops
    // that range and ends the history; a gone pair is skipped and a sold-out pair the stored rows name is read; the start
    // is floored to 80 days.
    let mexc = |name: &str| rows(&v2_of(name), "account_transactions").iter().filter(|r| r["before"].is_null()).map(|r| r["after"].clone()).collect::<Vec<_>>();
    let mexc_asked = |name: &str, path: &str| v2_of(name)["steps"][0]["requests"].as_array().unwrap().iter().filter(|r| r[0] == path).count();
    assert_eq!(mexc("mexc-ledger-halving").len(), 5, "3 + 2 from the halves, none of the full page's");
    assert_eq!(mexc_asked("mexc-ledger-halving", "GET /api/v3/capital/deposit/hisrec"), 3);
    assert_eq!(mexc("mexc-ledger-no_permission_mid").iter().map(|r| r["entry_type"].as_i64().unwrap()).collect::<Vec<_>>(), [5], "the withdrawal only");
    assert_eq!(mexc("mexc-ledger-symbol_gone").iter().map(|r| r["tx_id"].clone()).collect::<Vec<_>>(), [json!("ETHUSDT-C02__7-7")]);
    assert_eq!(mexc_asked("mexc-ledger-full", "GET /api/v3/capital/deposit/hisrec"), 13, "89 days in 7-day ranges");
    assert_eq!(mexc_asked("mexc-ledger-away_100_days", "GET /api/v3/capital/deposit/hisrec"), 12, "80 days in 7-day ranges");
    let week: Vec<i64> = mexc("mexc-ledger-week").iter().map(|r| r["entry_type"].as_i64().unwrap()).collect();
    assert_eq!(week, [4, 4, 5, 1, 0, 0], "credited deposits, the completed withdrawal, then the pairs' trades (a repeated id once)");
    assert!(key_error(&v2_of("mexc-ledger-not_a_list")).as_str().is_some_and(|e| e.starts_with("MEXC ledger read failed: {")));
    // Hyperliquid (plan VB slice B1): spot fills (never a perp one), then spot transfers by type; a full page goes on from its
    // newest millisecond, the rows of which come back; two equal zero-hash staking rows are kept twice, and not a third time when
    // a page boundary serves them again; a full page with nothing new fails.
    let hyperliquid = |name: &str| rows(&v2_of(name), "account_transactions").iter().filter(|r| r["before"].is_null()).map(|r| r["after"].clone()).collect::<Vec<_>>();
    let week: Vec<(i64, String)> = hyperliquid("hyperliquid-ledger-week").iter().map(|r| (r["entry_type"].as_i64().unwrap(), r["tx_id"].as_str().unwrap_or_default().to_string())).collect();
    assert_eq!(week, [(0, "9001".into()), (1, "9002".into()), (0, "9003".into()), (0, "9004".into()), (1, "9005".into()),
                      (5, "0xa1".into()), (4, "0xa2".into()), (5, "0xa3".into()), (4, "0xa4".into()), (4, "0xa6".into()), (5, "0xa7".into()),
                      (5, String::new()), (5, String::new()), (4, "0xa8".into()), (8, "0xa9".into())]);
    let pages = hyperliquid("hyperliquid-ledger-pages");
    assert_eq!((pages.len(), pages.iter().filter(|r| r["tx_id"].is_null()).count()), (2002 + 501, 2), "every fill once, the staking pair twice");
    let started = |name: &str, kind: &str| v2_of(name)["steps"][0]["requests"].as_array().unwrap().iter()
        .filter(|r| r[1].as_array().unwrap().iter().any(|p| p[0] == "type" && p[1] == kind))
        .map(|r| r[1].as_array().unwrap().iter().find(|p| p[0] == "startTime").unwrap()[1].clone()).collect::<Vec<_>>();
    assert_eq!(started("hyperliquid-ledger-pages", "userFillsByTime").len(), 2);
    assert_eq!(started("hyperliquid-ledger-full", "userFillsByTime"), [json!("0")], "a first sync reads from 0");
    assert!(key_error(&v2_of("hyperliquid-ledger-stuck")).as_str().is_some_and(|e| e.contains("user_fills_by_time returned a full page with nothing new")));
    let bybit = |name: &str| rows(&v2_of(name), "account_transactions").iter().filter(|r| r["before"].is_null()).map(|r| r["after"].clone()).collect::<Vec<_>>();
    assert_eq!(bybit("bybit-ledger-week").len(), 5, "spot fill, two successful deposits, internal deposit, successful withdrawal");
    assert_eq!(bybit("bybit-ledger-transfer_cursor").len(), 6, "every transfer source follows its cursor");
    assert_eq!(bybit("bybit-ledger-bare").len(), 1, "equal id-less fills are one row");
    assert!(bybit("bybit-ledger-failed_page").is_empty(), "a failed page cannot commit a partial fetch");
    let full = v2_of("bybit-ledger-full");
    assert_eq!(full["steps"][0]["requests"].as_array().unwrap().len(), 105 + 3 * 26, "729 days of seven-day trades and 29-day transfers");
    assert_eq!(key_error(&v2_of("bybit-ledger-trades_refused")), json!("Bybit ledger read failed: 10005 Permission denied"));
    assert_eq!(rows(&v2_of("bybit-balances-wallet"), "account_balances").len(), 1, "wallet balances must actually be read");
    let (taken, stored) = claimed("binance-ledger-file_transfers");
    assert_eq!(taken, ["0xd1", "0xw1", "0xw3"]);
    assert!(stored.contains(&"0xd2".to_string()) && stored.contains(&"0xd8".to_string()) && !stored.contains(&"0xd1".to_string()), "{stored:?}");
    let (taken, stored) = claimed("binance-ledger-file_transfer_claimed_once");
    assert_eq!(taken, ["0xd200", "0xd202"]);
    assert!(["0xd198", "0xd201", "0xd203"].iter().all(|id| stored.contains(&id.to_string())), "{stored:?}");
    // The duplicate rules across sources and within one run: what each scenario added, by currency and id.
    let added = |name: &str, currency: &str| rows(&v2_of(name), "account_transactions").iter()
        .filter(|r| r["before"].is_null() && r["after"]["base_currency"] == currency).map(|r| r["after"]["tx_id"].clone()).collect::<Vec<_>>();
    assert_eq!(added("binance-ledger-file_second_after", "BTC").iter().filter(|id| *id == "sec1-in").count(), 0, "the file's Convert, a second on");
    assert_eq!(added("binance-ledger-file_second_after", "XRP"), [Value::Null], "two id-less rows a second apart are two");
    assert_eq!(claimed("binance-ledger-deposit_600").0, ["0xd8"]);
    // The watermark counts the stored trades 2.x's trade page re-reads: 500 from the floored start.
    let watermark = |name: &str| moved_watermark(&v2_of(name));
    assert_eq!(watermark("binance-ledger-stored_trade_newer"), Some(json!("2026-09-15 00:00:00")));
    assert_eq!(watermark("binance-ledger-stored_trades_over_500"), Some(json!("2026-09-15 08:20:00")));
    assert_eq!(watermark("binance-ledger-stored_trade_before_floor"), None);
    assert_eq!(added("binance-ledger-idless_repeats", "XRP"), [Value::Null, Value::Null]);
    assert_eq!(added("binance-ledger-preexisting_repeats", "XRP"), [Value::Null]);
    assert_eq!(added("binance-ledger-preexisting_repeats", "BNB").len(), 1);
    assert!(added("binance-ledger-known_id_repeat", "XRP").is_empty(), "the id-less twin is already stored");
    let twins = |currency: &str, prefix: &str| added("binance-ledger-twin_repeats", currency).into_iter().filter(|id| id.as_str().is_some_and(|id| id.starts_with(prefix))).collect::<Vec<_>>();
    assert_eq!(twins("USDT", "dust-"), ["dust-4359331-out"], "one stored row, one conversion");
    assert_eq!(twins("XRP", "0xd"), ["0xd21"], "one stored row, one deposit");
    // A dust conversion's export group takes both of its ids, an amount the column rounds too; a group holding one
    // leg takes none.
    let (taken, stored) = claimed("binance-ledger-file_dust");
    assert_eq!(taken, ["dust-4359321-in", "dust-4359321-out", "dust-4359323-in", "dust-4359323-out"]);
    assert!(["dust-4359322-in", "dust-4359322-out"].iter().all(|id| stored.contains(&id.to_string())), "{stored:?}");
    // The export's BNB one unit of the 8th decimal off either way still pairs; two units off pairs with nothing.
    let (taken, stored) = claimed("binance-ledger-file_dust_rounding");
    assert_eq!(taken, ["dust-4359340-in", "dust-4359340-out", "dust-4359341-in", "dust-4359341-out", "dust-4359342-in", "dust-4359342-out"]);
    assert!(["dust-4359343-in", "dust-4359343-out"].iter().all(|id| stored.contains(&id.to_string())), "{stored:?}");
    // The import's file side (2.x's output; Rust's was found identical above): an API row a later file pairs with is
    // stamped with the file row's date, raw only; a file row an API row arrives for takes its id; a dust credit with no
    // spend is income (#593).
    let stamps = |name: &str| rows(&v2_of(name), "account_transactions").iter()
        .filter_map(|r| Some((r["after"]["tx_id"].as_str()?.to_string(), r["after"]["raw_data"]["file_twin_at"].as_str()?.to_string()))).collect::<Vec<_>>();
    assert_eq!(stamps("import-api_then_file_transfers").iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["0xd1", "0xd2", "0xw1"]);
    assert_eq!(stamps("import-api_then_file_dust").iter().map(|(id, at)| format!("{id} {at}")).collect::<Vec<_>>(),
               ["dust-4359321-out", "dust-4359321-in", "dust-4359322-out", "dust-4359322-in"].map(|id| format!("{id} 2026-08-17T10:00:01.000000Z")));
    assert_eq!(v2_of("import-api_then_file_transfers")["steps"][1]["import"]["duplicates"], 3);
    assert_eq!(tx_ids(&v2_of("import-file_then_api_dust"))[..4], ["dust-4359321-out", "dust-4359321-in", "dust-4359322-out", "dust-4359322-in"], "the file's legs take the API's ids");
    let income = |name: &str| rows(&v2_of(name), "account_transactions").iter().filter(|r| r["after"]["entry_type"] == 11).count();
    assert_eq!((income("import-file_then_api_dust"), income("import-api_then_file_dust")), (1, 1));
    let import_of = |name: &str, step: usize| v2_of(name)["steps"][step]["import"].clone();
    assert_eq!((import_of("import-same_file_twice", 1)["imported"].clone(), import_of("import-repeated_rows", 0)["imported"].clone(), import_of("import-repeated_rows", 1)["duplicates"].clone()), (json!(0), json!(3), json!(3)));
    assert_eq!((import_of("import-legacy_purchase_then_convert", 0)["imported"].clone(), import_of("import-legacy_token_swap", 0)["imported"].clone()), (json!(2), json!(1)), "the replaced pairs and the old token swap are skipped");
    assert_eq!(rows(&v2_of("import-bot_order_by_tx_id"), "account_transactions")[0]["after"]["transaction_id"], 2, "the bot order on Binance, not Alpaca's");
    assert_eq!(import_of("import-deltabadger_three_venues", 0)["unrouted"], json!(["kraken"]));
    assert_eq!((import_of("import-binance_us_ambiguous", 0)["ambiguous"].clone(), import_of("import-binance_us_ambiguous", 1)["ambiguous"].clone(), import_of("import-binance_us_ambiguous", 2)["imported"].clone()),
               (json!([2, 3]), json!([2, 3]), json!(3)), "asked, asked again for another venue's key, answered");
    let assets = |name: &str| rows(&v2_of(name), "account_transactions").iter().map(|r| r["after"]["base_asset_id"].clone()).collect::<Vec<_>>();
    assert_eq!(assets("import-luna_alias"), [json!(10), json!(9)], "2021's LUNA is Terra's old coin; 2023's the listing");
    // The export's rounded BNB, in either order: one unit off pairs (ADA up, USDT down), two units off (XRP) does not.
    let rounded = ["4359340", "4359341"].iter().flat_map(|n| [format!("dust-{n}-out"), format!("dust-{n}-in")]).collect::<Vec<_>>();
    assert_eq!(stamps("import-api_then_file_dust_rounding").into_iter().map(|(id, _)| id).collect::<Vec<_>>(), rounded);
    let mut taken = tx_ids(&v2_of("import-file_then_api_dust_rounding")).into_iter().filter(|id| id.starts_with("dust-")).take(4).collect::<Vec<_>>();
    taken.sort();
    let mut expected_taken = rounded.clone();
    expected_taken.sort();
    assert_eq!(taken, expected_taken, "the file's legs take the API's ids, XRP's excepted");
    assert_eq!((import_of("import-api_then_file_dust_rounding", 1)["imported"].clone(), import_of("import-api_then_file_dust_rounding", 1)["duplicates"].clone()), (json!(2), json!(4)));
    assert_eq!((assets("import-ibkr_luna"), assets("import-ibkr_luna_no_terra")), (vec![json!(7)], vec![json!(7)]), "IBKR's LUNA is its listed security");
    for value in ["NaN", "Infinity", "-Infinity", "garbage"] {
        for fallback in ["market", "stale"] {
            let out = v2_of(&format!("balances-unreadable_price_{value}_{fallback}"));
            let balances = rows(&out, "account_balances");
            let row = |id| balances.iter().find(|r| r["after"]["asset_id"] == id).unwrap()["after"].clone();
            assert_eq!((num(&row(1)["usd_value"]), num(&row(3)["usd_value"])), (Some(100.0), Some(400.0)), "cash and the healthy stock are freshly valued");
            let aapl = row(2);
            assert_eq!(num(&aapl["free"]), Some(3.0), "the unreadable price does not prevent a holding update");
            let (price, at) = if fallback == "market" { (221.0, "2026-09-20 02:30:00.750000") } else { (220.5, "2026-09-10 02:30:00") };
            assert_eq!((num(&aapl["usd_price"]), num(&aapl["usd_value"]), aapl["priced_at"].as_str()), (Some(price), Some(3.0 * price), Some(at)));
            assert_eq!(out["steps"][0]["raised"], false);
            assert!(key_error(&out).is_null());
        }
    }
    assert_eq!(rows(&v2_of("ledger-fills"), "account_transactions").len(), 9);
    assert_eq!(rows(&v2_of("ledger-pages_three"), "account_transactions").len(), 205);
    assert_eq!(v2_of("ledger-pages_three")["steps"][0]["requests"].as_array().unwrap().len(), 3);
    assert!(rows(&v2_of("ledger-page_two_fails"), "account_transactions").is_empty(), "a failed page stores nothing");
    assert!(rows(&v2_of("ledger-idle"), "api_keys").is_empty(), "an idle sync writes nothing to the key");
    assert_eq!(after_of(&v2_of("ledger-rerun"), 1), "2026-09-10T23:00:00Z", "the watermark less 25 h");
    assert_eq!(rows(&v2_of("ledger-skipped_rows_hold_watermark"), "api_keys")[0]["after"]["last_synced_at"], "2026-05-16 00:00:00");
    assert_eq!(v2_of("ledger-network_pre_send")["steps"][0]["raised"], true);
    let split = rows(&v2_of("ledger-split_forward"), "account_transactions");
    assert_eq!((split.len(), &split[0]["after"]["raw_data"]["split_ratio"]), (1, &json!("10:1")));
    assert_eq!(rows(&v2_of("ledger-split_reverse"), "account_transactions")[0]["after"]["raw_data"]["split_ratio"], "1:3");
    assert_eq!(rows(&v2_of("ledger-split_three_legs"), "account_transactions")[0]["after"]["raw_data"]["merged_activity_ids"].as_array().unwrap().len(), 3);
    // The counter moves only for bots that traded the split symbol on the venue: one of two here, none of one there.
    assert_eq!(rows(&v2_of("ledger-split_forward"), "bots").iter().map(|b| b["id"].clone()).collect::<Vec<_>>(), [json!(1)]);
    assert_eq!(v2_of("ledger-split_forward")["steps"][0]["generations"], json!([[1, 1], [2, 0]]), "legs that arrive together move the counter once");
    let untraded = v2_of("ledger-split_untraded_symbol");
    assert_eq!((rows(&untraded, "account_transactions").len(), rows(&untraded, "bots").len(), rows(&untraded, "bot_activity_logs").len()), (1, 0, 0));
    // 2.x defect pins: alpaca_split_grouping above asserts the exact corrected Rust rows. What 2.x does
    // with legs that do not arrive as one consecutive group, pinned here because the plan lists each with its amounts:
    // [tx_id, base_amount, ratio] of every split row, and the bot's counter after each sync.
    let splits = |name: &str| {
        let out = v2_of(name);
        let stored: Vec<Value> = rows(&out, "account_transactions").iter().filter(|r| r["after"]["entry_type"] == 15)
            .map(|r| json!([r["after"]["tx_id"], r["after"]["base_amount"], r["after"]["raw_data"]["split_ratio"]])).collect();
        let counters: Vec<Value> = out["steps"].as_array().unwrap().iter().map(|s| s["generations"][0][1].clone()).collect();
        (json!(stored), json!(counters))
    };
    assert_eq!(splits("ledger-split_remove_then_pair"), (json!([["klac-remove", -10, null]]), json!([1, 1])), "the removal first: the pair is skipped, the row stays one-legged");
    assert_eq!(splits("ledger-split_add_then_pair"), (json!([["klac-add", 100, null], ["klac-remove", 90, "10:1"]]), json!([1, 2])), "the addition first: the pair beside it, +190 where +90 is true");
    assert_eq!(splits("ledger-split_third_leg_later"), (json!([["ssp-remove", 5, "3:2"]]), json!([1, 1])), "a third leg later: skipped, +5 and 3:2 where +20 and 3:1 are true");
    assert_eq!(splits("ledger-split_overlap_new_leg_first"), (json!([["ssp-remove", 5, "3:2"], ["ssp-add-2", 30, null]]), json!([1, 2])), "a shared leg, the new one first: counted twice");
    assert_eq!(splits("ledger-split_overlap_new_leg_last"), (json!([["ssp-remove", 5, "3:2"]]), json!([1, 1])), "a shared leg, the new one last: the new leg lost");
    assert_eq!(splits("ledger-split_legs_apart"), (json!([["x-remove", -2, null], ["y-remove", -100, null], ["x-add", 4, null]]), json!([2])), "legs with activities between them: two rows, no ratio");
    assert_eq!(splits("ledger-split_two_on_one_date"), (json!([["one-remove", 50, "8:3"]]), json!([1])), "two splits on one date: one row, 8:3 where 2:1 and then 3:1 are true");
    assert_eq!(splits("ledger-split_leg_changed"), (json!([["klac-remove", 90, "10:1"]]), json!([1, 1])), "a corrected leg under the same id: skipped");
    assert_eq!(splits("ledger-split_two_near_one_on_one_date"), (json!([["one-remove", 5, "287:286"]]), json!([1])), "1000 to 1002 to 1005: one row, 287:286 where the position went 1.005");
    assert_eq!(splits("ledger-split_two_alike_on_one_date"), (json!([["one-remove", 5, "182:181"]]), json!([1])), "1000 to 100 to 1005: one row that reads as one split of 182:181");
    // The legacy-row contract, applied to what 2.x stored: which groups of one symbol and
    // date a factor may be taken from, and which stored shapes say the split cannot be trusted.
    let verdicts = |name: &str| split_verdicts(&v2_of(name));
    for whole in ["forward", "reverse", "three_legs", "across_pages", "pair_then_leg", "future", "untraded_symbol", "old", "holders", "nested_duplicate_keys"] {
        assert_eq!(verdicts(&format!("ledger-split_{whole}")).iter().map(|v| v.rsplit(": ").next().unwrap_or_default()).collect::<Vec<_>>(), ["trusted"], "{whole}");
    }
    assert_eq!(verdicts("ledger-split_fractional"), ["QQQM 2026-09-15: trusted", "AAPL 2026-09-16: no ratio", "KLAC 2026-09-17: no ratio"]);
    assert_eq!(verdicts("ledger-split_unmerged"), ["KLAC 2026-09-10: a lone leg", "AAPL 2026-09-12: a lone leg", "AAPL 2026-09-13: a lone leg"]);
    assert_eq!(verdicts("ledger-split_remove_then_pair"), ["KLAC 2026-09-15: a lone leg"]);
    assert_eq!(verdicts("ledger-split_add_then_pair"), ["KLAC 2026-09-15: several rows"]);
    assert_eq!(verdicts("ledger-split_overlap_new_leg_first"), ["KLAC 2026-09-15: several rows"]);
    assert_eq!(verdicts("ledger-split_legs_apart"), ["QQQM 2026-09-14: several rows", "KLAC 2026-09-14: a lone leg"]);
    assert_eq!(verdicts("ledger-split_two_on_one_date"), ["KLAC 2026-09-15: not one split"]);
    assert_eq!(verdicts("ledger-split_two_near_one_on_one_date"), ["KLAC 2026-09-15: not one split"], "1.005 against 287:286 is a per-mille and a half apart");
    // Wrong, and nothing in the row says so: these four need the 2.x fix, or the reader's check against the position
    // the venue reports. The last is two splits on one date whose merged ratio looks like one split's.
    for wrong in ["third_leg_later", "overlap_new_leg_last", "leg_changed", "two_alike_on_one_date"] {
        assert_eq!(verdicts(&format!("ledger-split_{wrong}")), ["KLAC 2026-09-15: trusted"], "{wrong}");
        use deltabadger::{engine::splits::position_agrees, v2::BigDec};
        let out = v2_of(&format!("ledger-split_{wrong}"));
        let stored=rows(&out,"account_transactions")[0]["after"]["raw_data"]["split_ratio"].as_str().ok_or("missing stored ratio")?.to_string();
        let (new,old)=stored.split_once(':').ok_or("invalid stored ratio")?;
        let before=if wrong=="two_alike_on_one_date" {1000} else {10};
        let venue=match wrong { "leg_changed"=>200, "two_alike_on_one_date"=>1005, _=>30 };
        let expected=&BigDec::from_i64(before)*&BigDec::parse(new).map_err(|e| format!("{e:?}"))?.div(&BigDec::parse(old).map_err(|e| format!("{e:?}"))?).ok_or("invalid ratio division")?;
        assert!(!position_agrees(&expected,&BigDec::from_i64(venue)), "{wrong}: {stored} must stand down against {venue} shares");
    }
    // A key the venue sent twice is stored once, with its last value in its first place, at every level; and 2.x
    // reads the row as a split (the comparison above found Rust's row identical).
    let twice = v2_of("ledger-split_nested_duplicate_keys");
    let stored = rows(&twice, "account_transactions")[0]["after"]["raw_data"].clone();
    assert_eq!((&stored["note"], &stored["extra"], twice["splits_read"].clone()), (&json!("last"), &json!({ "x": 3, "y": [{ "k": 2 }] }), json!(1)));
    assert_eq!(rows(&twice, "account_transactions").len(), 1, "the leg that comes again is a duplicate: its id is read out of merged_activity_ids");
    assert!(rows(&v2_of("ledger-nesting_over_limit"), "account_transactions").is_empty(), "a page nested past 2.x's limit is not read");
    // raw_data is compared as the text in the column, byte for byte (`raw_data_text`), in every scenario above. What
    // 2.x writes there is its JSON encoder's rendering of what its parser read, not the venue's bytes:
    let floats = rows(&v2_of("ledger-raw_floats"), "account_transactions");
    let stored = floats[0]["after"]["raw_data_text"].as_str().unwrap();
    assert!(stored.contains(r#""a":0.3,"b":1.234567890123457,"c":1.0,"d":100.0,"e":0.0,"f":1e-07,"g":1e+20,"h":1000000000000000.0,"i":123456789012345680.0,"j":4.940656458412465e-324,"#), "{stored}");
    assert!(stored.contains(r#""l":1984.0207455399993,"m":0,"n":1.5,"o":[0.1,2.5e-05,{"p":1234567890123457}],"s":"a\u003cb\u003e\u0026c "#) && stored.contains(r#""t\u003c":null"#), "{stored}");
    assert!(floats[1]["after"]["raw_data_text"].as_str().unwrap().contains(r#""price":170.1,"qty":0.3,"#), "a fill's JSON numbers: {}", floats[1]["after"]["raw_data_text"]);
    assert!(rows(&v2_of("ledger-unsupported_and_canceled"), "account_transactions").iter().any(|r| r["after"]["raw_data_text"].as_str().is_some_and(|t| t.contains(r#""net_amount":1e-05,"#))));
    let refused = v2_of("ledger-malformed_overwritten");
    assert!(rows(&refused, "account_transactions").is_empty() && key_error(&refused).as_str().is_some_and(|e| e.starts_with(r#"[{"id":"m-1""#)), "a body the parser refuses fails the fetch with the body as its text");
    // An integer no double holds is in raw_data as the venue sent it, on both sides (the comparison above was exact).
    let big = rows(&v2_of("ledger-raw_large_integer"), "account_transactions")[0]["after"]["raw_data"].clone();
    assert_eq!((&big["reference"], &big["nested"]["ids"]), (&json!("<integer 18446744073709551617>"), &json!(["<integer -9223372036854775809>", "<integer 123456789012345678901234567890>"])));
    assert_eq!(rows(&v2_of("ledger-split_holders"), "bots").len(), 8);
    assert_eq!(rows(&v2_of("balances-first"), "account_balances").len(), 6);
    // Binance: four balances (BTC with its locked part, ETH, USDT, EUR at the exchange rate); LDBTC and BNB have no ticker.
    let first = rows(&v2_of("binance-balances-first"), "account_balances");
    assert_eq!(first.iter().map(|r| r["after"]["asset_id"].clone()).collect::<Vec<_>>(), [json!(5), json!(6), json!(7), json!(8)]);
    assert_eq!((num(&first[0]["after"]["free"]), num(&first[0]["after"]["locked"]), num(&first[0]["after"]["usd_value"])), (Some(0.5), Some(0.1), Some(36000.3)));
    assert_eq!(num(&first[3]["after"]["usd_price"]), Some(1.09091322), "EUR at 60000.5 / 55000.25");
    let eur_price = |name: &str| rows(&v2_of(name), "account_balances").iter().find(|r| r["after"]["asset_id"] == 8).and_then(|r| num(&r["after"]["usd_price"]));
    assert_eq!(eur_price("binance-balances-rate_spelling"), Some(1.1), "String#to_f reads \"1_000\" as 1000");
    assert_eq!(eur_price("binance-balances-rate_zero_padded"), Some(1.1), "String#to_f reads 256 zeros then 1 as 1");
    assert_eq!(eur_price("binance-balances-rate_plain_string"), Some(1.1));
    let btc_price = rows(&v2_of("binance-balances-price_underscore_exponent"), "account_balances").iter().find(|r| r["after"]["asset_id"] == 5).and_then(|r| num(&r["after"]["usd_price"]));
    assert_eq!(btc_price, Some(1.0), "String#to_f reads \"1_e2\" as 1");
    let asked_rates = |step: usize| v2_of("binance-balances-rate_cached")["steps"][step]["requests"].as_array().unwrap().iter().any(|r| r[0] == "GET /api/v1/exchange_rates");
    assert_eq!((asked_rates(0), asked_rates(1), asked_rates(2)), (true, false, true), "a fiat rate is held 12 hours");
    assert_eq!(eur_price("binance-balances-rate_cached"), Some(1.3), "the rate asked for after 12 hours");
    assert_eq!(v2_of("binance-balances-us")["steps"][0]["requests"][0][0], "GET /api/v3/account");
    assert_eq!(rows(&v2_of("binance-balances-invalid_key"), "api_keys")[0]["after"]["status"], 2, "Binance's invalid-key words condemn the key");
    for kept in ["recv_window", "throttled", "bad_gateway", "network"] {
        assert_eq!(rows(&v2_of(&format!("binance-balances-{kept}")), "api_keys")[0]["after"]["status"], 1, "{kept} does not condemn the key");
    }
    assert_eq!(rows(&v2_of("balances-account_unauthorized"), "api_keys")[0]["after"]["status"], 2);
    let kraken_status = |name: &str| rows(&v2_of(name), "api_keys").first().map(|r| r["after"]["status"].clone());
    assert_eq!(kraken_status("kraken-balances-other_then_invalid_key"), Some(json!(2)), "an invalid-key word anywhere in Kraken's errors condemns the key");
    assert_eq!(kraken_status("kraken-balances-permission_then_invalid_key"), Some(json!(1)), "a permission error beside it wins: the key is not condemned");
    assert!(rows(&v2_of("balances-empty_account"), "account_balances").iter().all(|r| r["after"].is_null()), "gone positions are removed");

    Ok(())
}

/// PLAN-B11 r2.2: the sync grid's Rust→2.x half, apart from the frozen comparisons above. 2.x runs a second night on
/// installs Rust synced (and Rust on one 2.x synced): an interop check, so 2.70.21 is run live in the published image
/// (common::v2), never frozen.
#[tokio::test(flavor = "current_thread")]
async fn v2_and_rust_write_identical_rows_across_the_sync_grid_interop() -> Result<(), Box<dyn std::error::Error>> {
    if !common::v2::enabled() { return Ok(()); }
    let v2_root = tempfile::tempdir().unwrap();
    let handback = tempfile::tempdir().unwrap();
    built_grid(v2_root.path());
    add_unreadable_price_scenarios(v2_root.path());
    for scenario in ["ledger-split_future", "ledger-split_nested_duplicate_keys", "binance-ledger-two_nights"] { copy_dir(&v2_root.path().join(scenario), &handback.path().join(scenario)); }
    v2(&["record", v2_root.path().to_str().unwrap()]); // the grid's own answers, as the frozen test records them
    let cipher = cipher();
    let v2_of = |name: &str| read(&v2_root.path().join(name).join("expected.json"));
    // Handbacks: Rust runs a scenario's first night, 2.x runs its second on Rust's copy.
    let hand_back = |scenario: &str| {
        let dir = handback.path().join(scenario);
        let whole = read(&dir.join("scenario.json"));
        let only = move |dir: &Path, step: usize| { let mut s = whole.clone(); s["steps"] = json!([whole["steps"][step]]); std::fs::write(dir.join("scenario.json"), s.to_string()).unwrap(); };
        (dir, only)
    };
    // Inside the window of a split dated ahead: 2.x reads from Rust's capped watermark, so it asks from the first
    // sync's start less 25 h and stores what happened in between; its own watermark then stops at the second night's start.
    let (dir, only) = hand_back("ledger-split_future");
    only(&dir, 0);
    let rust_night = deltabadger::sync::parity::run(&dir, cipher.clone()).await.unwrap();
    assert_eq!(rows(&rust_night, "api_keys")[0]["after"]["last_synced_at"], "2026-09-20 02:00:00.250000", "Rust's watermark is the sync's start, not the split's date");
    only(&dir, 1);
    // A split Rust stored from legs with keys sent twice and nesting at 2.x's limit: 2.x reads the row as it reads
    // its own (a split row, with its merged legs), so the leg that comes again is a duplicate and nothing moves.
    let (dup_dir, only) = hand_back("ledger-split_nested_duplicate_keys");
    only(&dup_dir, 0);
    let rust_night = deltabadger::sync::parity::run(&dup_dir, cipher.clone()).await.unwrap();
    assert_eq!((rows(&rust_night, "account_transactions").len(), rust_night["splits_read"].clone()), (1, json!(1)));
    only(&dup_dir, 1);

    // The other way round, as on an install that switched engines: 2.x imports the first night, Rust's first run
    // (no watermark of its own, so the whole history) reads everything again over 2.x's rows.
    let (over_dir, only) = hand_back("binance-ledger-two_nights");
    only(&over_dir, 0);
    live_record(handback.path()); // 2.x acts on what Rust wrote: live, never frozen
    only(&over_dir, 1);
    let rust_over = deltabadger::sync::parity::run(&over_dir, cipher.clone()).await.unwrap();
    let inserted = rows(&rust_over, "account_transactions");
    assert!(inserted.iter().all(|r| r["before"].is_null()), "Rust rewrote a row 2.x imported: {inserted:?}");
    let mut new_ids = tx_ids(&rust_over);
    new_ids.sort();
    assert_eq!(new_ids, ["BTCUSDT-12-102", "a1b2c3-in", "a1b2c3-out", "dividend-1637366105"], "only the second night's rows are new: no duplicate of 2.x's rows");
    let v2_own = v2_of("binance-ledger-two_nights");
    for row in &inserted {
        let theirs = rows(&v2_own, "account_transactions").into_iter().find(|r| r["after"]["tx_id"] == row["after"]["tx_id"]).unwrap();
        assert_eq!(row["after"], theirs["after"], "Rust's row over 2.x's history is the row 2.x writes on its own second night");
    }
    assert_eq!(rows(&rust_over, "api_keys")[0]["after"]["last_synced_at"], rows(&v2_own, "api_keys")[0]["after"]["last_synced_at"]);
    assert!(key_error(&rust_over).is_null(), "a completed run leaves no error on the key");

    let v2_night = read(&dir.join("expected.json"));
    assert_eq!(after_of(&v2_night, 0), "2026-09-19T01:00:00Z");
    assert_eq!(rows(&v2_night, "account_transactions").iter().map(|r| r["after"]["tx_id"].clone()).collect::<Vec<_>>(), [json!("f-between"), json!("int-between")],
               "2.x stores the fill and the interest, and reads the split it finds stored as a duplicate");
    assert_eq!(rows(&v2_night, "api_keys")[0]["after"]["last_synced_at"], "2026-09-21 02:00:07.500000");
    let v2_night = read(&dup_dir.join("expected.json"));
    let own = v2_of("ledger-split_nested_duplicate_keys");
    assert_eq!((rows(&v2_night, "account_transactions").len(), v2_night["splits_read"].clone(), v2_night["steps"][0]["generations"].clone()),
               (0, json!(1), own["steps"][1]["generations"].clone()), "2.x on Rust's row: the same as 2.x on its own");
    assert!(rows(&v2_night, "bots").is_empty() && rows(&v2_night, "bot_activity_logs").is_empty());
    Ok(())
}

/// The fake Binance refuses what Binance refuses, so the grid catches a request Binance would not answer: a missing
/// mandatory parameter (`type` on flexible rewards broke the first live sync) and a window longer than the endpoint's.
#[test]
fn the_fake_binance_refuses_what_binance_refuses() {
    use deltabadger::sync::parity::binance_refusal;
    let q = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>();
    let day = 86_400_000_i64;
    let flexible = "/sapi/v1/simple-earn/flexible/history/rewardsRecord";
    assert_eq!(binance_refusal(flexible, &q(&[("timestamp", "1"), ("startTime", "0"), ("endTime", "1")])).as_deref(),
               Some(r#"{"code":-1102,"msg":"Mandatory parameter 'type' was not sent, was empty/null, or malformed."}"#));
    assert!(binance_refusal(flexible, &q(&[("timestamp", "1"), ("type", "BONUS")])).is_none());
    assert!(binance_refusal("/sapi/v1/simple-earn/locked/history/rewardsRecord", &q(&[("timestamp", "1"), ("startTime", "0"), ("endTime", &(31 * day).to_string())])).is_some(), "Simple Earn takes 30 days");
    assert!(binance_refusal("/sapi/v1/convert/tradeFlow", &q(&[("timestamp", "1"), ("startTime", "0")])).is_some(), "convert needs both ends");
    assert!(binance_refusal("/sapi/v1/fiat/payments", &q(&[("timestamp", "1")])).is_some(), "fiat needs its transaction type");
    assert!(binance_refusal("/api/v3/myTrades", &q(&[("timestamp", "1"), ("fromId", "0")])).is_some(), "trades need a symbol");
    assert!(binance_refusal("/sapi/v1/capital/deposit/hisrec", &q(&[("startTime", "0")])).is_some(), "a signed call needs its timestamp");
    assert!(binance_refusal("/api/v3/exchangeInfo", &q(&[])).is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn the_rust_half_refuses_anything_but_a_marked_scratch_copy() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("scenario.json"), r#"{"api_key_id": 1, "steps": []}"#).unwrap();
    let err = deltabadger::sync::parity::run(dir.path(), cipher()).await.unwrap_err();
    assert!(err.0.contains("parity_scratch"), "{err:?}");
}

/// A copy of one scenario of the grid, with its scenario.json, for a test of its own.
fn grid_copy(name: &str) -> (tempfile::TempDir, PathBuf, Value) {
    let grid = tempfile::tempdir().unwrap();
    built_grid(grid.path());
    let dir = grid.path().join(name);
    let scenario = read(&dir.join("scenario.json"));
    (grid, dir, scenario)
}

fn file_of(scenario: &Value) -> (i64, String) { (scenario["user_id"].as_i64().unwrap(), scenario["steps"][0]["text"].as_str().unwrap().to_string()) }
fn count(c: &rusqlite::Connection) -> i64 { c.query_row("SELECT count(*) FROM account_transactions", [], |r| r.get(0)).unwrap() }

/// One transaction for the whole file (the I3 ruling): a crash before the commit writes nothing, and the retry imports
/// every row once.
#[test]
fn an_import_that_fails_part_way_writes_nothing_and_its_retry_imports_once() {
    use deltabadger::tracker::import::run::{import, Answer};
    let (_grid, dir, scenario) = grid_copy("import-file_then_api_transfers");
    let (user, text) = file_of(&scenario);
    let c = rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
    let now = "2026-09-19T12:00:00Z".parse().unwrap();
    let lock=deltabadger::lease::lock(&deltabadger::store::Paths::from_env(&|_|None,&dir),now).unwrap();
    deltabadger::lease::claim(&lock,&c,&cipher(),"test",now).unwrap();
    let before = count(&c);
    // The third row of the file fails as it is written.
    c.execute_batch("CREATE TEMP TRIGGER crash BEFORE INSERT ON account_transactions WHEN NEW.entry_type = 5 BEGIN SELECT RAISE(ABORT, 'crash'); END;").unwrap();
    assert!(import(&c, &cipher(), user, "binance", text.as_bytes(), Some("+00:00"), None, now).is_err());
    assert_eq!(count(&c), before, "nothing of the file is written");
    c.execute_batch("DROP TRIGGER crash").unwrap();
    let written = |answer| match answer { Answer::Written { imported, .. } => imported, other => panic!("{other:?}") };
    assert_eq!(written(import(&c, &cipher(), user, "binance", text.as_bytes(), Some("+00:00"), None, now).unwrap()), 3);
    assert_eq!(written(import(&c, &cipher(), user, "binance", text.as_bytes(), Some("+00:00"), None, now).unwrap()), 0, "the retry's retry adds nothing");
    assert_eq!(count(&c), before + 3);
}

/// An API sync of the same venue that starts while an import is writing waits for its commit: the sync's write unit
/// (`sync::write`, BEGIN IMMEDIATE) takes the lock the import holds, so it runs once the whole file is stored and reads
/// all of it. A12 then reports the nil-ID twins unresolved without changing or duplicating them.
#[tokio::test(flavor = "current_thread")]
async fn an_api_sync_during_an_import_waits_then_reports_the_unresolved_file_twins() {
    use std::sync::{atomic::{AtomicBool, Ordering}, mpsc};
    let (_grid, dir, mut scenario) = grid_copy("import-file_then_api_transfers");
    let (user, text) = file_of(&scenario);
    scenario["steps"] = json!([scenario["steps"][1].clone()]);
    std::fs::write(dir.join("scenario.json"), scenario.to_string()).unwrap();
    let db = dir.join("production.sqlite3");
    let c=rusqlite::Connection::open(&db).unwrap();let now="2026-09-19T12:00:00Z".parse().unwrap();
    let lock=deltabadger::lease::lock(&deltabadger::store::Paths::from_env(&|_|None,&dir),now).unwrap();
    deltabadger::lease::claim(&lock,&c,&cipher(),"test",now).unwrap();
    let before = count(&c);drop(c);
    let (inside, inside_rx) = mpsc::channel::<()>();
    let (go, go_rx) = mpsc::channel::<()>();
    let path = db.clone();
    let importer = std::thread::spawn(move || {
        let c = rusqlite::Connection::open(path).unwrap();
        let paused = AtomicBool::new(false);
        let (inside, go_rx) = (std::sync::Mutex::new(inside), std::sync::Mutex::new(go_rx));
        c.create_scalar_function("import_pause", 0, rusqlite::functions::FunctionFlags::SQLITE_UTF8, move |_| {
            if !paused.swap(true, Ordering::SeqCst) { inside.lock().unwrap().send(()).unwrap(); go_rx.lock().unwrap().recv().unwrap(); }
            Ok(0)
        }).unwrap();
        c.execute_batch("CREATE TEMP TRIGGER pause AFTER INSERT ON account_transactions BEGIN SELECT import_pause(); END;").unwrap();
        deltabadger::tracker::import::run::import(&c, &cipher(), user, "binance", text.as_bytes(), Some("+00:00"), None, "2026-09-19T12:00:00Z".parse().unwrap()).unwrap()
    });
    inside_rx.recv().unwrap(); // the import holds the write lock, one row written
    let (path, keys) = (db.clone(), cipher());
    let (ready, ready_rx) = mpsc::channel::<()>();
    let unit = std::thread::spawn(move || {
        let c = rusqlite::Connection::open(path).unwrap();
        deltabadger::store::configure(&c).unwrap();
        ready.send(()).unwrap(); // SQLite is open; the write unit begins next
        deltabadger::sync::write(&c, &keys, |c| Ok((count(c), false))).unwrap()
    });
    ready_rx.recv().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    go.send(()).unwrap();
    assert!(matches!(importer.join().unwrap(), deltabadger::tracker::import::run::Answer::Written { imported: 3, .. }));
    // Ordering, not timing: begun while the import held the lock, the unit could only have counted the file's rows
    // (uncommitted ones are invisible to it) once the import had committed.
    assert_eq!(unit.join().unwrap(), before + 3, "the sync's unit ran after the import's commit and read the whole file");
    drop(lock);
    let out = deltabadger::sync::parity::run(&dir, cipher()).await.unwrap();
    assert_eq!(out["steps"][0]["raised"],true);
    assert_eq!(key_error(&out),"Binance A12 unresolved: possible nil-ID/CSV twin");
    assert!(rows(&out,"account_transactions").is_empty(),"unresolved file twins retain all columns and never receive speculative API identities");
}

/// The columns a Kraken ledger row's divergences touch (plan Kraken sync §2.3, §2.4, D-KR-4), rendered as
/// `tx_id|entry_type|base_currency|base_amount|fee_currency|fee_amount|base_asset_id|description|linked tx_id` (an empty field is
/// null). Every other column of a row both sides stored must be identical.
const KR_COLUMNS: [&str; 9] = ["tx_id", "entry_type", "base_currency", "base_amount", "fee_currency", "fee_amount", "base_asset_id", "description", "linked_transaction_id"];
fn kr_rows(out: &Value) -> std::collections::BTreeMap<String, (String, Value)> {
    let after: Vec<Value> = rows(out, "account_transactions").into_iter().map(|r| r["after"].clone()).filter(|a| !a.is_null()).collect();
    let tx_of: std::collections::HashMap<i64, String> = after.iter().map(|a| (a["id"].as_i64().unwrap(), a["tx_id"].as_str().unwrap_or_default().to_string())).collect();
    let cell = |v: &Value| match v { Value::Null => String::new(), Value::String(s) => s.clone(), other => num(other).map_or_else(|| other.to_string(), |f| f.to_string()) };
    after.into_iter().map(|a| {
        let mut fields: Vec<String> = KR_COLUMNS[..8].iter().map(|c| cell(&a[*c])).collect();
        fields.push(a["linked_transaction_id"].as_i64().map(|id| tx_of.get(&id).cloned().unwrap_or_else(|| format!("#{id}"))).unwrap_or_default());
        (fields[0].clone(), (fields.join("|"), a))
    }).collect()
}
/// A Kraken ledger scenario's pinned results: each side's rows (`kr_rows`), Rust's Ledgers requests per step (the form,
/// sorted), each side's key after it (`last_synced_at|last_sync_error`) and each step's raise.
struct KrakenLedger { v2: &'static [&'static str], rust: &'static [&'static str], requests: &'static [&'static [&'static str]], keys: [&'static str; 2], raised: [&'static [bool]; 2] }
fn kraken_ledger(name: &str, v2: &Value, rust: &Value) -> Result<(), String> {
    let e = kraken_ledger_expected(name).ok_or_else(|| format!("{name}: no pinned results"))?;
    let (r, u) = (kr_rows(v2), kr_rows(rust));
    let rendered = |m: &std::collections::BTreeMap<String, (String, Value)>| m.values().map(|(t, _)| t.clone()).collect::<Vec<_>>();
    check(rendered(&r) == e.v2, &format!("2.x's rows changed, drop or restate the divergence: {:#?}", rendered(&r)))?;
    check(rendered(&u) == e.rust, &format!("Rust's rows: {:#?}", rendered(&u)))?;
    for (tx, (_, a)) in &r {
        // A row only one side stores is pinned by the tables above.
        let Some((_, b)) = u.get(tx) else { continue };
        let rest = |row: &Value| { let mut row = row.clone(); for c in KR_COLUMNS.iter().chain(&["id"]) { row.as_object_mut().unwrap().shift_remove(*c); } row };
        check(rest(a) == rest(b), &format!("{tx}: beyond the Kraken columns the rows differ:\n  2.x: {}\n  rust:  {}", rest(a), rest(b)))?;
    }
    let ledgers = |out: &Value| -> Vec<Vec<String>> {
        out["steps"].as_array().unwrap().iter().map(|s| s["requests"].as_array().unwrap().iter().filter(|q| q[0] == "POST /0/private/Ledgers")
            .map(|q| q[1].as_array().unwrap().iter().map(|p| format!("{}={}", p[0].as_str().unwrap(), p[1].as_str().unwrap())).collect::<Vec<_>>().join("&")).collect()).collect()
    };
    check(ledgers(rust) == e.requests, &format!("D-KR-W: Rust's Ledgers requests: {:?}", ledgers(rust)))?;
    let key = |out: &Value| rows(out, "api_keys").first().map(|k| format!("{}|{}", k["after"]["last_synced_at"].as_str().unwrap_or_default(), k["after"]["last_sync_error"].as_str().unwrap_or_default()));
    check(key(v2).as_deref().unwrap_or("") == e.keys[0] && key(rust).as_deref().unwrap_or("") == e.keys[1], &format!("the keys: 2.x {:?}, rust {:?}", key(v2), key(rust)))?;
    let raised = |out: &Value| out["steps"].as_array().unwrap().iter().map(|s| s["raised"] == true).collect::<Vec<_>>();
    check(raised(v2) == e.raised[0] && raised(rust) == e.raised[1], &format!("raised: 2.x {:?}, rust {:?}", raised(v2), raised(rust)))?;
    rest_is_identical(v2, rust, &|out| {
        out["changes"]["account_transactions"] = Value::Null;
        out["changes"]["api_keys"] = Value::Null;
        for step in out["steps"].as_array_mut().unwrap() {
            step["raised"] = Value::Null;
            if let Some(q) = step["requests"].as_array_mut() { q.retain(|q| q[0] != "POST /0/private/Ledgers"); }
        }
    })
}

/// D-BITRUE-PAGE: 2.x raises on its undefined `path`; Rust names the stalled endpoint and keeps its committed page.
/// The Kraken balance sync's listed divergences (plan Kraken sync §2.5, slice K1), each asserted on its own asset's row:
/// D-KR-1 (every code of an asset summed, `free = balance − hold_trade`; 2.x keeps the last code), D-KR-2 (legacy X-codes
/// mapped), D-KR-3 (the exact code first; `.T` reads tokenized only), D-KR-6 (every listing, the unavailable included; the
/// positive codes nothing names kept in `rust_sync.kraken_unresolved:<key_id>`, which 2.x never has).
fn listed_kraken(name: &str, v2_dir: &Path, rust_dir: &Path, v2: &Value, rust: &Value) -> Option<Result<(), String>> {
    if name.starts_with("kraken-ledger-") { return Some(kraken_ledger(name, v2, rust)); }
    if name != "kraken-balances-full" { return None; }
    // Assets by id as the install builds them.
    const ETH: i64 = 6; const DOT: i64 = 7; const LTC: i64 = 9; const SOL: i64 = 10; const ADA: i64 = 11; const NVDAX: i64 = 12; const BRK: i64 = 13;
    let held = |out: &Value| -> std::collections::BTreeMap<i64, Value> {
        rows(out, "account_balances").into_iter().filter(|r| !r["after"].is_null()).map(|r| (r["after"]["asset_id"].as_i64().unwrap(), r["after"].clone())).collect()
    };
    let qty = |row: Option<&Value>| row.map(|r| (num(&r["free"]), num(&r["locked"])));
    let unresolved = |dir: &Path| -> Option<Value> {
        let c = rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
        let text: Option<String> = c.query_row("SELECT value FROM app_configs WHERE key LIKE 'rust_sync.kraken_unresolved:%'", [], |r| r.get(0)).ok();
        text.map(|t| serde_json::from_str::<Value>(&t).unwrap()["codes"].clone())
    };
    Some((|| {
        let (r, u) = (held(v2), held(rust));
        let both = |id: i64, v2_q: Option<(f64, f64)>, rust_q: Option<(f64, f64)>, what: &str| -> Result<(), String> {
            let some = |q: Option<(f64, f64)>| q.map(|(f, l)| (Some(f), Some(l)));
            check(qty(r.get(&id)) == some(v2_q), &format!("{what}: 2.x's row changed, drop or restate the divergence: {:?}", r.get(&id)))?;
            check(qty(u.get(&id)) == some(rust_q), &format!("{what}: Rust's row: {:?}", u.get(&id)))
        };
        // D-KR-1: XETH + ETH.F (hold_trade on the .F code), DOT + DOT.S, NVDAx + NVDASPV.
        both(ETH, Some((1.5, 0.5)), Some((2.5, 0.5)), "D-KR-1 ETH")?;
        both(DOT, Some((5.0, 0.0)), Some((15.0, 0.0)), "D-KR-1 DOT")?;
        both(NVDAX, Some((2.0, 0.0)), Some((3.0, 0.0)), "D-KR-1 NVDAx")?;
        // D-KR-2: XLTC.
        both(LTC, None, Some((1.5, 0.5)), "D-KR-2 LTC")?;
        // D-KR-3: BRK.Bx by its exact code; SOL.T never read as the coin SOL.
        both(BRK, None, Some((4.0, 0.0)), "D-KR-3 BRK.Bx")?;
        both(SOL, Some((3.0, 0.0)), None, "D-KR-3 SOL.T")?;
        // D-KR-6: ADA, whose only ticker is unavailable; the positive codes nothing names.
        both(ADA, None, Some((7.0, 0.0)), "D-KR-6 ADA")?;
        check(unresolved(v2_dir).is_none(), "2.x has a Kraken unresolved record")?;
        check(unresolved(rust_dir) == Some(json!(["SOL.T", "ZZZ"])), &format!("Rust's unresolved record: {:?}", unresolved(rust_dir)))?;
        // Everything else: the other assets' rows (row ids follow the written set), the divergent rows but for their
        // quantities and value, the key, and the requests but for the coins the market source is asked for.
        let asked = |out: &Value| -> std::collections::BTreeSet<String> {
            out["steps"][0]["requests"].as_array().unwrap().iter().filter(|q| q[0] == "GET /api/v1/prices")
                .flat_map(|q| q[1][0][1].as_str().unwrap().split(',').map(str::to_string).collect::<Vec<_>>()).collect()
        };
        let mut expected = asked(v2);
        expected.remove("solana");
        expected.extend(["litecoin", "cardano", "berkshire-hathaway-xstock"].map(String::from));
        check(asked(rust) == expected, &format!("Rust asks the market source for {:?}", asked(rust)))?;
        let comparable = |m: &std::collections::BTreeMap<i64, Value>| -> Vec<Value> {
            m.iter().filter(|(id, _)| ![LTC, SOL, ADA, BRK].contains(id)).map(|(id, row)| {
                let mut row = row.clone();
                let o = row.as_object_mut().unwrap();
                o.shift_remove("id");
                if [ETH, DOT, NVDAX].contains(id) { for c in ["free", "locked", "usd_value"] { o.shift_remove(c); } }
                row
            }).collect()
        };
        check(comparable(&r) == comparable(&u), &format!("the other balances differ:\n  2.x: {:?}\n  rust:  {:?}", comparable(&r), comparable(&u)))?;
        rest_is_identical(v2, rust, &|out| {
            out["changes"]["account_balances"] = Value::Null;
            only_requests(out, usize::MAX, "GET /api/v1/prices");
        })
    })())
}

fn bitrue_page(name: &str, v2: &Value, rust: &Value) -> Option<Result<(), String>> {
    if name != "bitrue-ledger-repeated_page" { return None; }
    Some((|| {
        check(key_error(v2).as_str().is_some_and(|s| s.contains("path") && s.contains("NameError")), "2.x no longer raises on undefined path")?;
        check(key_error(rust) == "Bitrue ledger read failed: a full page of /api/v1/deposit/history brought nothing new", "Rust must name the stalled endpoint")?;
        check(rows(v2, "account_transactions").is_empty(), "2.x must store none on a failed fetch")?;
        check(rows(rust, "account_transactions").is_empty(), "a fresh failed import stores no partial page")?;
        check(v2["steps"][0]["raised"] == true && rust["steps"][0]["raised"] == false, "a controlled sync failure replaces the exception")?;
        rest_is_identical(v2, rust, &|out| {
            without_columns(out, "api_keys", &["last_sync_error"]);
            out["steps"][0]["raised"] = json!(false);
        })
    })())
}

// D-BINGX-PAGE: a repeated full page is a controlled failure.
fn bingx_page(name: &str, v2: &Value, rust: &Value) -> Option<Result<(), String>> {
    if name != "bingx-ledger-repeated_page" { return None; }
    Some((|| {
        check(key_error(v2).as_str().is_some_and(|s| s.contains("path") && s.contains("NameError")), "2.x no longer raises on undefined path")?;
        check(key_error(rust) == "BingX ledger read failed: a full page of /openApi/api/v3/capital/deposit/hisrec brought nothing new", "Rust must name the stalled endpoint")?;
        check(rows(v2, "account_transactions").is_empty(), "2.x must store none on a failed fetch")?;
        check(rows(rust, "account_transactions").is_empty(), "a fresh failed import stores no partial page")?;
        check(v2["steps"][0]["raised"] == true && rust["steps"][0]["raised"] == false, "a controlled sync failure replaces the exception")?;
        rest_is_identical(v2, rust, &|out| {
            without_columns(out, "api_keys", &["last_sync_error"]);
            out["steps"][0]["raised"] = json!(false);
        })
    })())
}

/// D-CB-SIZE-IN-QUOTE: validate the oracle's wrong amounts and the corrected amounts, compare every other field whole.
fn coinbase_size(name:&str,v2:&Value,rust:&Value)->Option<Result<(),String>>{
    if !["coinbase-ledger-size_in_quote","coinbase-ledger-quote_swap"].contains(&name){return None;}
    Some((||{
        let mut expected=v2.clone();let mut corrected=0;
        for row in expected["changes"]["account_transactions"].as_array_mut().ok_or("no rows")?{
            let raw=&row["after"]["raw_data"];
            if raw["size_in_quote"]!=true{continue;}
            let size=deltabadger::v2::BigDec::parse(raw["size"].as_str().ok_or("no size")?).map_err(|e|format!("{e:?}"))?;
            let price=deltabadger::v2::BigDec::parse(raw["price"].as_str().ok_or("no price")?).map_err(|e|format!("{e:?}"))?;
            let base_leg=raw["product_id"].as_str().unwrap().split('-').next()==row["after"]["base_currency"].as_str();
            let number=|f:f64|if f.fract()==0.0{json!(f as i64)}else{json!({"f":format!("{:016x}",f.to_bits())})};
            let old=if base_leg{size.clone()}else{&size*&price};
            if row["after"]["base_amount"]!=number(old.to_f()){return Err("2.x no longer books size as base".into());}
            row["after"]["base_amount"]=number(if base_leg{size.div(&price).ok_or("zero price")?.to_f()}else{size.to_f()});
            if !row["after"]["quote_currency"].is_null(){
                if row["after"]["quote_amount"]!=number((&size*&price).to_f()){return Err("2.x no longer multiplies quote size by price".into());}
                row["after"]["quote_amount"]=number(size.to_f());
            }
            corrected+=1;
        }
        if corrected!=2{return Err(format!("expected two corrected rows, got {corrected}"));}
        if expected!=*rust{return Err(format!("difference outside corrected Coinbase amounts: {expected}"));}Ok(())
    })())
}

/// Each Kraken ledger scenario's pinned results (`kraken_ledger`).
fn kraken_ledger_expected(name: &str) -> Option<KrakenLedger> {
    Some(match name {
        // D-KR-2/D-KR-3: legacy and suffixed codes by their asset's symbol and id, `.T` never the coin, the tokenized walk's codes.
        "kraken-ledger-dotted_symbols" => KrakenLedger {
            v2: &["LZ1|6|DOT.S|0.25|||||", "LZ2|4|XDG|100|||8||", "LZ3|4|XLTC|2|||||", "LZ4|6|XBT.M|0.0001|||||", "LZ5|4|SOL.T|3|||||", "LZ6|4|ZZZ|9|||||"],
            rust: &["LZ1|6|DOT|0.25|||7|Kraken staking|", "LZ2|4|DOGE|100|||8|Kraken deposit|", "LZ3|4|LTC|2|||9|Kraken deposit|", "LZ4|6|BTC|0.0001|||5|Kraken reward|", "LZ5|4|SOL.T|3||||Kraken deposit|", "LZ6|4|ZZZ|9||||Kraken deposit|", "LZ7|4|BRK.Bx|4|||13|Kraken deposit|", "LZ8|4|NVDAx|2|||12|Kraken deposit|"],
            requests: &[&["start=1789340400&with_cursor=true", "aclass=tokenized_asset&start=1789340400&with_cursor=true"]],
            keys: ["2026-09-16 11:00:00|", "2026-09-16 13:00:00|"],
            raised: [&[false], &[false]] },
        // D-KR-W: the two walks' requests only.
        "kraken-ledger-empty" => KrakenLedger {
            v2: &[],
            rust: &[],
            requests: &[&["start=1789340400&with_cursor=true", "aclass=tokenized_asset&start=1789340400&with_cursor=true"]],
            keys: ["", ""],
            raised: [&[false], &[false]] },
        // D-KR-4/D-KR-F: an internal pair 2.x skips, linked by refid, the deposit leg's fee folded (walks to −0.01).
        "kraken-ledger-fee_on_deposit_leg" => KrakenLedger {
            v2: &[],
            rust: &["LP1|5|ETH|1|||6|Kraken transfer/spottostaking|LP2", "LP2|4|ETH|0.99|||6|Kraken transfer/stakingfromspot|"],
            requests: &[&["start=1789340400&with_cursor=true", "aclass=tokenized_asset&start=1789340400&with_cursor=true"]],
            keys: ["", "2026-09-16 05:00:00|"],
            raised: [&[false], &[false]] },
        // D-KR-4/D-KR-F: the withdrawal leg's fee folded.
        "kraken-ledger-fee_on_withdrawal_leg" => KrakenLedger {
            v2: &[],
            rust: &["LP1|5|ETH|1.01|||6|Kraken transfer/spottostaking|LP2", "LP2|4|ETH|1|||6|Kraken transfer/stakingfromspot|"],
            requests: &[&["start=1789340400&with_cursor=true", "aclass=tokenized_asset&start=1789340400&with_cursor=true"]],
            keys: ["", "2026-09-16 05:00:00|"],
            raised: [&[false], &[false]] },
        // Float times as 2.x stores them; D-KR-3 BTC named; a non-trade row's description.
        "kraken-ledger-fractional_times" => KrakenLedger {
            v2: &["LF1|0|BTC|0.01|||||", "LF2|1|USD|600|||1||", "LF3|4|ETH|1|||6||"],
            rust: &["LF1|0|BTC|0.01|||5||", "LF2|1|USD|600|||1||", "LF3|4|ETH|1|||6|Kraken deposit|"],
            requests: &[&["start=1789340400&with_cursor=true", "aclass=tokenized_asset&start=1789340400&with_cursor=true"]],
            keys: ["2026-09-17 14:00:00.000099|", "2026-09-17 14:00:00.000099|"],
            raised: [&[false], &[false]] },
        // D-KR-W: three cursor pages, then the tokenized walk 2.x never reads (its rows and the later watermark); D-KR-3, D-KR-F labels.
        "kraken-ledger-full" => KrakenLedger {
            v2: &["LD1|4|USD|1000|||1||", "LS1|6|ETH|0.05|||6||", "LT1|1|USD|600|USD|1.2|1||", "LT2|0|BTC|0.01|||||", "LT3|1|USD|270|||1||", "LW1|5|BTC|0.002|||||"],
            rust: &["LD1|4|USD|1000|||1|Kraken deposit|", "LS1|6|ETH|0.05|||6|Kraken staking|", "LT1|1|USD|600|USD|1.2|1||", "LT2|0|BTC|0.01|||5||", "LT3|1|USD|270|||1||", "LW1|5|BTC|0.002|||5|Kraken withdrawal|", "LX1|0|NVDAx|1.5|||12||", "LX2|1|NVDAx|0.5|NVDAx|0.001|12||", "LX3|0|USD|90|||1||"],
            requests: &[&["with_cursor=true", "cursor=c1&with_cursor=true", "cursor=c2&with_cursor=true", "aclass=tokenized_asset&with_cursor=true", "aclass=tokenized_asset&cursor=t1&with_cursor=true"]],
            keys: ["2026-09-18 12:00:00|", "2026-09-19 12:00:00|"],
            raised: [&[false], &[false]] },
        // D-KR-4: the pair's legs on two pages, linked.
        "kraken-ledger-group_across_pages" => KrakenLedger {
            v2: &[],
            rust: &["LP1|5|ETH|1|||6|Kraken transfer/spottostaking|LP2", "LP2|4|ETH|1|||6|Kraken transfer/stakingfromspot|"],
            requests: &[&["start=1789340400&with_cursor=true", "cursor=c1&start=1789340400&with_cursor=true", "aclass=tokenized_asset&start=1789340400&with_cursor=true"]],
            keys: ["", "2026-09-16 05:00:00|"],
            raised: [&[false], &[false]] },
        // D-KR-4: the second leg in the next sync (from Rust's own watermark), linked then.
        "kraken-ledger-group_across_runs" => KrakenLedger {
            v2: &[],
            rust: &["LP1|5|ETH|1|||6|Kraken transfer/spottostaking|LP2", "LP2|4|ETH|1|||6|Kraken transfer/stakingfromspot|"],
            requests: &[&["start=1789340400&with_cursor=true", "aclass=tokenized_asset&start=1789340400&with_cursor=true"], &["start=1789444800&with_cursor=true", "aclass=tokenized_asset&start=1789444800&with_cursor=true"]],
            keys: ["", "2026-09-16 05:00:00|"],
            raised: [&[false, false], &[false, false]] },
        // D-KR-W requests; D-KR-3 BTC named.
        "kraken-ledger-incremental" => KrakenLedger {
            v2: &["LT1|1|USD|600|USD|1.2|1||", "LT2|0|BTC|0.01|||||", "LT3|1|USD|270|||1||"],
            rust: &["LT1|1|USD|600|USD|1.2|1||", "LT2|0|BTC|0.01|||5||", "LT3|1|USD|270|||1||"],
            requests: &[&["start=1789340400&with_cursor=true", "aclass=tokenized_asset&start=1789340400&with_cursor=true"]],
            keys: ["2026-09-18 12:00:00|", "2026-09-18 12:00:00|"],
            raised: [&[false], &[false]] },
        // Same failure; D-KR-W request only.
        "kraken-ledger-invalid_key" => KrakenLedger {
            v2: &[],
            rust: &[],
            requests: &[&["start=1789340400&with_cursor=true"]],
            keys: ["2026-09-15 00:00:00|EAPI:Invalid key", "2026-09-15 00:00:00|EAPI:Invalid key"],
            raised: [&[false], &[false]] },
        // Same failure; D-KR-W request only.
        "kraken-ledger-not_json" => KrakenLedger {
            v2: &[],
            rust: &[],
            requests: &[&["start=1789340400&with_cursor=true"]],
            keys: ["2026-09-15 00:00:00|maintenance", "2026-09-15 00:00:00|maintenance"],
            raised: [&[false], &[false]] },
        // Same failure; D-KR-W request only.
        "kraken-ledger-permission_denied" => KrakenLedger {
            v2: &[],
            rust: &[],
            requests: &[&["start=1789340400&with_cursor=true"]],
            keys: ["2026-09-15 00:00:00|EGeneral:Permission denied", "2026-09-15 00:00:00|EGeneral:Permission denied"],
            raised: [&[false], &[false]] },
        // Same failure; D-KR-W request only.
        "kraken-ledger-pre_send" => KrakenLedger {
            v2: &[],
            rust: &[],
            requests: &[&["start=1789340400&with_cursor=true"]],
            keys: ["2026-09-15 00:00:00|Connection refused - connect(2) for \"api.kraken.com\" port 443", "2026-09-15 00:00:00|Connection refused - connect(2) for \"api.kraken.com\" port 443"],
            raised: [&[false], &[false]] },
        // Same failure after the same seven reads, on the cursor walk.
        "kraken-ledger-throttled_gives_up" => KrakenLedger {
            v2: &[],
            rust: &[],
            requests: &[&["start=1789340400&with_cursor=true", "start=1789340400&with_cursor=true", "start=1789340400&with_cursor=true", "start=1789340400&with_cursor=true", "start=1789340400&with_cursor=true", "start=1789340400&with_cursor=true", "start=1789340400&with_cursor=true"]],
            keys: ["2026-09-15 00:00:00|EAPI:Rate limit exceeded", "2026-09-15 00:00:00|EAPI:Rate limit exceeded"],
            raised: [&[false], &[false]] },
        // Same rows after two throttled reads of the same page.
        "kraken-ledger-throttled_recovers" => KrakenLedger {
            v2: &["LT1|1|USD|600|USD|1.2|1||", "LT2|0|BTC|0.01|||||", "LT3|1|USD|270|||1||"],
            rust: &["LT1|1|USD|600|USD|1.2|1||", "LT2|0|BTC|0.01|||5||", "LT3|1|USD|270|||1||"],
            requests: &[&["start=1789340400&with_cursor=true", "start=1789340400&with_cursor=true", "start=1789340400&with_cursor=true", "aclass=tokenized_asset&start=1789340400&with_cursor=true"]],
            keys: ["2026-09-18 12:00:00|", "2026-09-18 12:00:00|"],
            raised: [&[false], &[false]] },
        // Same failure; D-KR-W request only.
        "kraken-ledger-transient" => KrakenLedger {
            v2: &[],
            rust: &[],
            requests: &[&["start=1789340400&with_cursor=true"]],
            keys: ["2026-09-15 00:00:00|EGeneral:Internal error", "2026-09-15 00:00:00|EGeneral:Internal error"],
            raised: [&[false], &[false]] },
        // Plan §2.3 with r3 row 1, every row: types 2.x skips stored (D-KR-4), fees folded, negative fees folded, zero is unsupported_activity.
        "kraken-ledger-types" => KrakenLedger {
            v2: &["LY1|0|ETH|1|ETH|0.01|6||", "LY10|4|ETH|2|ETH|0.5|6||", "LY11|4|ETH|0.5|ETH|0.5|6||", "LY12|5|ETH|2|ETH|0.5|6||", "LY13|5|ETH|2|ETH|0.5|6||", "LY14|5|ETH|0.5|ETH|0.5|6||", "LY15|6|ETH|2|ETH|0.5|6||", "LY16|6|ETH|2|ETH|0.5|6||", "LY17|6|ETH|0.5|ETH|0.5|6||", "LY18|6|ETH|2|ETH|0.5|6||", "LY19|6|ETH|2|ETH|0.5|6||", "LY20|6|ETH|0.5|ETH|0.5|6||", "LY24|11|ETH|2|ETH|0.5|6||", "LY25|11|ETH|2|ETH|0.5|6||", "LY26|11|ETH|0.5|ETH|0.5|6||", "LY30|10|ETH|2|ETH|0.5|6||", "LY31|10|ETH|2|ETH|0.5|6||", "LY32|10|ETH|0.5|ETH|0.5|6||", "LY6|0|ETH|1|||6||", "LY7|1|ETH|1|||6||", "LY8|1|ETH|0|||6||", "LY9|4|ETH|2|ETH|0.5|6||"],
            rust: &["LY1|0|ETH|1|ETH|0.01|6||", "LY10|5|ETH|2.5|||6|Kraken deposit|", "LY11|16|ETH|0|||6|Kraken deposit|", "LY12|4|ETH|1.5|||6|Kraken withdrawal|", "LY13|5|ETH|2.5|||6|Kraken withdrawal|", "LY14|16|ETH|0|||6|Kraken withdrawal|", "LY15|6|ETH|1.5|||6|Kraken staking|", "LY16|5|ETH|2.5|||6|Kraken staking|", "LY17|16|ETH|0|||6|Kraken staking|", "LY18|6|ETH|1.5|||6|Kraken reward|", "LY19|5|ETH|2.5|||6|Kraken reward|", "LY2|1|ETH|1|ETH|0.01|6||", "LY20|16|ETH|0|||6|Kraken reward|", "LY21|6|ETH|1.5|||6|Kraken earn/reward|", "LY22|5|ETH|2.5|||6|Kraken earn/reward|", "LY23|16|ETH|0|||6|Kraken earn/reward|", "LY24|11|ETH|1.5|||6|Kraken dividend|", "LY25|5|ETH|2.5|||6|Kraken dividend|", "LY26|16|ETH|0|||6|Kraken dividend|", "LY27|4|ETH|1.5|||6|Kraken rollover|", "LY28|10|ETH|2.5|||6|Kraken rollover|", "LY29|16|ETH|0|||6|Kraken rollover|", "LY3|1|ETH|0.01|||6||", "LY30|4|ETH|1.5|||6|Kraken creator_fee|", "LY31|10|ETH|2.5|||6|Kraken creator_fee|", "LY32|16|ETH|0|||6|Kraken creator_fee|", "LY33|4|ETH|1.5|||6|Kraken nftcreatorfee|", "LY34|10|ETH|2.5|||6|Kraken nftcreatorfee|", "LY35|16|ETH|0|||6|Kraken nftcreatorfee|", "LY36|4|ETH|1.5|||6|Kraken earn/allocation|", "LY37|5|ETH|2.5|||6|Kraken earn/allocation|", "LY38|16|ETH|0|||6|Kraken earn/allocation|", "LY39|4|ETH|1.5|||6|Kraken transfer/spottostaking|", "LY4|1|ETH|0.02|||6||", "LY40|5|ETH|2.5|||6|Kraken transfer/spottostaking|", "LY41|16|ETH|0|||6|Kraken transfer/spottostaking|", "LY42|4|ETH|1.5|||6|Kraken transfer/spottofutures|", "LY43|5|ETH|2.5|||6|Kraken transfer/spottofutures|", "LY44|16|ETH|0|||6|Kraken transfer/spottofutures|", "LY45|8|ETH|1.5|||6|Kraken transfer/airdrop|", "LY46|5|ETH|2.5|||6|Kraken transfer/airdrop|", "LY47|16|ETH|0|||6|Kraken transfer/airdrop|", "LY48|4|ETH|1.5|||6|Kraken margin|", "LY49|5|ETH|2.5|||6|Kraken margin|", "LY5|16|ETH|0|||6||", "LY50|16|ETH|0|||6|Kraken margin|", "LY51|4|ETH|1.5|||6|Kraken settled|", "LY52|5|ETH|2.5|||6|Kraken settled|", "LY53|16|ETH|0|||6|Kraken settled|", "LY54|4|ETH|1.5|||6|Kraken sale|", "LY55|5|ETH|2.5|||6|Kraken sale|", "LY56|16|ETH|0|||6|Kraken sale|", "LY57|4|ETH|1.5|||6|Kraken none|", "LY58|5|ETH|2.5|||6|Kraken none|", "LY59|16|ETH|0|||6|Kraken none|", "LY6|0|ETH|1.01|||6||", "LY7|1|ETH|0.99|||6||", "LY8|0|ETH|0.01|||6||", "LY9|4|ETH|1.5|||6|Kraken deposit|"],
            requests: &[&["start=1789340400&with_cursor=true", "cursor=c1&start=1789340400&with_cursor=true", "aclass=tokenized_asset&start=1789340400&with_cursor=true"]],
            keys: ["2026-09-16 00:32:00|", "2026-09-16 00:59:00|"],
            raised: [&[false], &[false]] },
        // D-KR-6: a listing that is unavailable names its asset (as 2.x's does here); the label only.
        "kraken-ledger-unavailable_listing" => KrakenLedger {
            v2: &["LA1|4|ADA|7|||11||"],
            rust: &["LA1|4|ADA|7|||11|Kraken deposit|"],
            requests: &[&["start=1789340400&with_cursor=true", "aclass=tokenized_asset&start=1789340400&with_cursor=true"]],
            keys: ["2026-09-16 04:00:00|", "2026-09-16 04:00:00|"],
            raised: [&[false], &[false]] },
        // Kit-wide: an unreadable amount fails the sync (raised), nothing stored; 2.x stores 0.
        "kraken-ledger-unreadable_amount" => KrakenLedger {
            v2: &["LG1|4|ETH|0|||6||", "LT1|1|USD|600|USD|1.2|1||", "LT2|0|BTC|0.01|||||", "LT3|1|USD|270|||1||"],
            rust: &[],
            requests: &[&["start=1789340400&with_cursor=true"]],
            keys: ["2026-09-18 12:00:00|", "2026-09-15 00:00:00|ledger entry: unreadable amount: not a plain decimal number"],
            raised: [&[false], &[true]] },
        _ => return None,
    })
}

/// D-IBKR-REMOVED: no balance is read for an Interactive Brokers key (here 2, beside Alpaca's 1); a file's rows are kept the same.
fn ibkr_removed(name: &str, v2: &Value, rust: &Value) -> Option<Result<(), String>> {
    if !matches!(name, "import-ibkr_luna" | "import-ibkr_luna_no_terra") { return None; }
    let mut want = v2.clone();
    if want["reading"] != json!([1, 2]) { return Some(Err("2.x no longer reads both keys".into())); }
    want["reading"] = json!([1]);
    Some(if want == *rust { Ok(()) } else { Err("more than the key's balance read differs".into()) })
}

/// D-ALPACA-SPLIT-GROUPING: exact changes to the recorded 2.x scenarios. Other
/// columns, requests, key watermarks and unrelated rows still compare byte for byte.
fn alpaca_split_grouping(name: &str, v2: &Value, rust: &Value) -> Option<Result<(), String>> {
    if !name.starts_with("ledger-") || !rows(rust,"account_transactions").iter().any(|r| r["after"]["raw_data"]["rust_split_legs"].is_array()) { return None; }
    Some((|| {
        let mut actual = rust.clone();
        for change in actual["changes"]["account_transactions"].as_array_mut().unwrap() {
            let row = &mut change["after"];
            let Some(legs) = row["raw_data"]["rust_split_legs"].as_array().cloned() else { continue };
            let mut ids = vec![];
            let mut sum = deltabadger::v2::BigDec::zero();
            for text in legs {
                let raw = deltabadger::sync::activities::Raw::parse(text.as_str().ok_or("leg text absent")?).ok_or("leg unreadable")??;
                let id = raw.value["id"].clone();
                check(!ids.contains(&id),"a retained leg was counted twice")?;
                check(raw.value["symbol"] == row["base_currency"] && raw.value["date"] == row["raw_data"]["date"],"leg escaped its symbol/date")?;
                sum = &sum + &raw.decimal("qty")?;
                ids.push(id);
            }
            check(num(&row["base_amount"]) == Some(sum.to_f()),"stored net differs from retained legs")?;
            if ids.len() > 1 { check(row["raw_data"]["merged_activity_ids"] == json!(ids),"merged IDs differ from retained legs")?; }
            row["raw_data"].as_object_mut().unwrap().shift_remove("rust_split_legs");
            let text = row["raw_data_text"].as_str().ok_or("raw text absent")?;
            let end = text.rfind(",\"rust_split_legs\":").ok_or("provenance text absent")?;
            row["raw_data_text"] = json!(format!("{}}}",&text[..end]));
        }
        // (2.x triples, Rust triples, retained leg IDs, counters after each sync).
        let rule = match name {
            "ledger-split_third_leg_later" | "ledger-split_overlap_new_leg_last" => Some((json!([["ssp-remove",5,"3:2"]]),json!([["ssp-remove",20,"3:1"]]),vec![vec!["ssp-remove","ssp-add-1","ssp-add-2"]],vec![1,2])),
            "ledger-split_overlap_new_leg_first" => Some((json!([["ssp-remove",5,"3:2"],["ssp-add-2",30,null]]),json!([["ssp-remove",20,"3:1"]]),vec![vec!["ssp-remove","ssp-add-1","ssp-add-2"]],vec![1,2])),
            "ledger-split_leg_changed" => Some((json!([["klac-remove",90,"10:1"]]),json!([["klac-remove",190,"20:1"]]),vec![vec!["klac-remove","klac-add"]],vec![1,2])),
            "ledger-split_remove_then_pair" => Some((json!([["klac-remove",-10,null]]),json!([["klac-remove",90,"10:1"]]),vec![vec!["klac-remove","klac-add"]],vec![1,2])),
            "ledger-split_add_then_pair" => Some((json!([["klac-add",100,null],["klac-remove",90,"10:1"]]),json!([["klac-add",90,"10:1"]]),vec![vec!["klac-add","klac-remove"]],vec![1,2])),
            "ledger-split_legs_apart" => Some((json!([["x-remove",-2,null],["y-remove",-100,null],["x-add",4,null]]),json!([["x-remove",2,"2:1"],["y-remove",-100,null]]),vec![vec!["x-remove","x-add"],vec!["y-remove"]],vec![1])),
            "ledger-split_two_on_one_date" => Some((json!([["one-remove",50,"8:3"]]),json!([["one-remove",50,null]]),vec![vec!["one-remove","one-add","two-remove","two-add"]],vec![1])),
            "ledger-split_two_near_one_on_one_date" => Some((json!([["one-remove",5,"287:286"]]),json!([["one-remove",5,null]]),vec![vec!["one-remove","one-add","two-remove","two-add"]],vec![1])),
            "ledger-split_two_alike_on_one_date" => Some((json!([["one-remove",5,"182:181"]]),json!([["one-remove",5,null]]),vec![vec!["one-remove","one-add","two-remove","two-add"]],vec![1])),
            _ => None,
        };
        let Some((old,new,leg_ids,counters)) = rule else { return check(v2 == &actual,"beyond retained split legs, 2.x and Rust differ"); };
        let triples = |out: &Value| json!(rows(out,"account_transactions").iter().filter(|r|r["after"]["entry_type"]==15).map(|r|json!([r["after"]["tx_id"],r["after"]["base_amount"],r["after"]["raw_data"]["split_ratio"]])).collect::<Vec<_>>());
        check(triples(v2)==old,"2.x no longer exhibits the recorded split defect")?;
        check(triples(&actual)==new,"Rust split rows do not match the named correction")?;
        let mut expected = v2.clone();
        let desired = new.as_array().unwrap();
        let before_count = rows(&expected,"account_transactions").len();
        expected["changes"]["account_transactions"].as_array_mut().unwrap().retain_mut(|change| {
            let row = &mut change["after"];
            if row["entry_type"] != 15 { return true; }
            let Some(i) = desired.iter().position(|r|r[0]==row["tx_id"]) else { return false };
            row["base_amount"] = desired[i][1].clone();
            let raw = &mut row["raw_data"];
            if leg_ids[i].len()>1 { raw["merged_activity_ids"] = json!(leg_ids[i]); }
            raw.as_object_mut().unwrap().shift_remove("split_ratio");
            if !desired[i][2].is_null() { raw["split_ratio"] = desired[i][2].clone(); }
            row["description"] = json!(format!("Split ({}){}",row["base_currency"].as_str().unwrap(),desired[i][2].as_str().map(|r|format!(" {r}")).unwrap_or_default()));
            row["raw_data_text"] = json!(row["raw_data"].to_string());
            if counters.len()==2 {
                // The recorded second sync time; the key stays untouched when its watermark does not move.
                row["updated_at"] = json!("2026-09-21 02:00:07.500000");
            }
            true
        });
        let removed = before_count - rows(&expected,"account_transactions").len();
        expected["splits_read"] = json!(v2["splits_read"].as_u64().unwrap()-removed as u64);
        for (step,counter) in expected["steps"].as_array_mut().unwrap().iter_mut().zip(&counters) { step["generations"][0][1]=json!(counter); }
        for bot in expected["changes"]["bots"].as_array_mut().unwrap() { bot["after"]["restatement_generation"]=json!(counters.last().unwrap()); }
        for log in expected["changes"]["bot_activity_logs"].as_array_mut().unwrap() {
            let details = &mut log["after"]["details"];
            details.as_object_mut().unwrap().shift_remove("ratio");
            if !desired[0][2].is_null() { details["ratio"] = desired[0][2].clone(); }
        }
        check(expected == actual, &format!("outside the exact split correction:\nexpected {expected}\nactual {actual}"))
    })())
}
