#![cfg(unix)] // Unix only: it ran 2.x until B11 froze its answers into tests/recorded
//! Figures parity: 2.x's metrics, live figures, chart and account totals against this library's, on identical
//! databases built through the 2.x models, with the market scripted on both sides and the clock frozen
//! (the recorded figures are the 2.x half, deltabadger::figures::parity the Rust half).
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
mod common;

/// The recorded figures scenarios: 149 written by hand, one per branch of the code they name, 24 seeded
/// histories that mix every kind of order with splits, and 8 of a pair bot's.
const SCENARIOS: usize = 183;

/// The named divergences from 2.x, each a defect there, asserted on their own (`the_named_divergences_hold`) and
/// left out of the comparisons: D1, a closed row with no value reported is valued at the units it executed (2.x: at
/// the units it asked for); D2, a fill with a zero or NULL price counts, priced at its value over its quantity (2.x
/// values it at zero, or skips it). D-PAIR-FILL-VALUE additionally counts executions without a positive reported
/// quote: its exact 2.x/Rust cells are asserted separately, and its computed figures join the normalized comparison.
/// D-SPLIT-NEVER-A-COIN (`crypto_security_split_nameonly`): 2.x restates the coin by a security's split; asserted in
/// `a_security_split_never_restates_the_coin`.
const DIVERGENT: [&str; 4] = ["pair_row_requested_fallback", "pair_row_zero_price", "pair_row_null_price_reported", "crypto_security_split_nameonly"];

/// D-REBALANCE-REALISES: a rebalance sale realises its P/L and the bought asset costs what the sale fetched (2.x
/// carried the sold asset's cost over and realised nothing). In these scenarios only the cells it moves (`moved`) may
/// differ, and chart points only from the first rebalance sale on; every other cell, and the shape of every figure, stays
/// exact. That they do move is asserted in `rebalance_sales_realise_their_pnl`.
const REALISES: [&str; 24] = ["never_bought", "random_1", "random_10", "random_12", "random_13", "random_14", "random_15", "random_16", "random_17",
    "random_18", "random_19", "random_2", "random_20", "random_21", "random_22", "random_23", "random_24", "random_3", "random_4", "random_5",
    "random_7", "random_8", "random_9", "swaps"];
/// Of those, where what went in or the value moves too: a sale beyond the holding (its excess is money that came in) or a
/// later unpriced liquidation of the bought asset (estimated at what it was paid).
const REALISES_TOTALS: [&str; 7] = ["random_10", "random_12", "random_18", "random_19", "random_2", "random_3", "random_9"];

/// Every leaf of a figure by its path (the figures inside a text read as JSON).
fn leaves(path: &[String], v: &Value, out: &mut Vec<(Vec<String>, Value)>) {
    let text = v.as_str().filter(|s| s.starts_with(['{', '['])).and_then(|s| serde_json::from_str::<Value>(s).ok());
    let at = |k: String| [path, &[k]].concat();
    match text.as_ref().unwrap_or(v) {
        Value::Object(o) if !o.is_empty() => for (k, x) in o { leaves(&at(k.clone()), x, out) },
        Value::Array(a) if !a.is_empty() => for (i, x) in a.iter().enumerate() { leaves(&at(i.to_string()), x, out) },
        other => out.push((path.to_vec(), other.clone())),
    }
}

/// Whether D-REBALANCE-REALISES moves the cell at `path` of a picked figure: None when it does not; else the chart point
/// it belongs to, when it is one, as the path of its labels in the scenario's document and its index. The marked chart
/// keeps the walk's own cost and cash series, at the walk's points (the metrics' labels), as 2.x's does.
fn moved(path: &[String], totals: bool) -> Option<Option<(Vec<String>, usize)>> {
    let p: Vec<&str> = path.iter().map(String::as_str).collect();
    let point = |labels: &[&str], i: &str| Some(Some((labels.iter().map(|s| s.to_string()).collect(), i.parse().ok()?)));
    let walked = |f: &str| if f == "marked" { "metrics" } else { f }.to_string();
    // A bot's figure: [bot, figure, ...]; the account's: [figure, ...].
    match p.as_slice() {
        [_, _, "realised_pnl"] | [_, _, "asset_breakdown", _, "quote_invested"] | [_, _, "asset_values", _, "quote_invested" | "avg_price" | "pnl_percentage"] => Some(None),
        [b, f, "chart", "invested_series", i, _] => point(&["bots", b, &walked(f), "chart", "labels"], i),
        [b, "chart", "assets", _, "invested", i] => point(&["bots", b, "chart", "labels"], i),
        [b, f, "chart", "assets", _, "invested", i] => point(&["bots", b, f, "chart", "labels"], i),
        _ if !totals => None,
        [_, _, "pnl" | "total_quote_amount_invested" | "rebalance_cash" | "estimated_proceeds" | "total_amount_value_in_quote"] => Some(None),
        [b, f, "chart", "series", _, i] => point(&["bots", b, f, "chart", "labels"], i),
        [b, f, "chart", "cash_series", i] => point(&["bots", b, &walked(f), "chart", "labels"], i),
        [b, "chart", "series", _, i] | [b, "chart", "pnl", i] => point(&["bots", b, "chart", "labels"], i),
        ["profit_in_usd", ..] | ["global_pnl", ..] | ["global_pnl_snapshot", "result", _] => Some(None),
        ["pnl_history", "result", "percent" | "profit_usd", i] => point(&["pnl_history", "result", "at"], i),
        _ => None,
    }
}

/// `difference` for a D-REBALANCE-REALISES scenario: the same leaves on both sides, equal but where `moved` allows, and a
/// chart point only from `first` (the first rebalance sale) on. `doc`: the scenario's 2.x document, for the labels.
fn realised_difference(name: &str, doc: &Value, v2: &Value, rust: &Value, first: chrono::DateTime<chrono::Utc>, totals: bool, out: &mut Vec<String>) {
    let (mut a, mut b, mut labelled) = (vec![], vec![], vec![]);
    leaves(&[], doc, &mut labelled);
    leaves(&[], v2, &mut a);
    leaves(&[], rust, &mut b);
    if a.iter().map(|(p, _)| p).ne(b.iter().map(|(p, _)| p)) { out.push(format!("{name}: the figures' shape differs from 2.x's")); return; }
    // A point past the walk's last (the marked chart's series run on to now) is later than every fill.
    let time = |labels: &[String], i: usize| -> Option<chrono::DateTime<chrono::Utc>> {
        let points: Vec<&Value> = labelled.iter().filter(|(p, _)| p.len() == labels.len() + 1 && p.starts_with(labels)).map(|(_, v)| v).collect();
        match *points.get(i.min(points.len().checked_sub(1)?))? {
            Value::String(t) => chrono::DateTime::parse_from_rfc3339(t).ok().map(|t| t.to_utc()),
            Value::Number(n) => chrono::DateTime::from_timestamp(n.as_i64()?, 0),
            _ => None,
        }
    };
    for ((path, x), (_, y)) in a.iter().zip(&b) {
        if x == y { continue; }
        let allowed = match moved(path, totals) {
            None => false,
            Some(None) => true,
            Some(Some((labels, i))) => time(&labels, i).is_some_and(|t| t >= first),
        };
        if !allowed { out.push(format!("{name} {} (point {:?}, first sale {first})\n  2.x: {x}\n  rust:  {y}", path.join("."), moved(path, totals).flatten().map(|(l, i)| (l.join("."), i, time(&l, i))))); }
    }
}

fn sha(path: &Path) -> String { hex::encode(Sha256::digest(std::fs::read(path).unwrap())) }

/// Every row of every table, in order: what "the database did not change" means, row for row.
fn rows(path: &Path) -> String {
    let c = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let tables: Vec<String> = c.prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name").unwrap()
        .query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap();
    let mut hash = Sha256::new();
    for table in tables {
        let mut statement = c.prepare(&format!("SELECT * FROM \"{table}\" ORDER BY rowid")).unwrap();
        let columns = statement.column_count();
        let mut query = statement.query([]).unwrap();
        while let Some(row) = query.next().unwrap() {
            hash.update(table.as_bytes());
            for i in 0..columns { hash.update(format!("{:?}|", row.get_ref(i).unwrap()).as_bytes()); }
        }
    }
    hex::encode(hash.finalize())
}

struct Scenario {
    name: String,
    v2: Value,
    normalized: Value,
    rust: Result<Value, String>,
    /// The database copy's bytes and its rows, before and after this library read it.
    before: (String, String),
    after: (String, String),
    /// Bytes in the copy's write-ahead log afterwards.
    logged: u64,
    /// How long this library took over the scenario.
    took: std::time::Duration,
    /// When its first rebalance sale (any sell `Fill::of` books as one) was made.
    first_rebalance_sale: Option<chrono::DateTime<chrono::Utc>>,
}

struct Grid { scenarios: Vec<Scenario> }

/// Frozen (common::frozen; 2.x runs only in a freeze run): 2.x builds every scenario's install, the installs are copied
/// before 2.x reads them, and 2.x records its figures. Each test process then computes this library's figures
/// from its own copy of those copies. Only the results are kept: a static is never dropped, so installs held in it
/// would stay on disk after the process ends (gigabytes per run).
fn grid() -> &'static Grid {
    static GRID: OnceLock<Grid> = OnceLock::new();
    GRID.get_or_init(|| {
        let recorded = common::frozen("figures-grid", |dir| dir.join("expected").is_dir() && dir.join("input").is_dir());
        let v2_root = recorded.join("expected");
        let rust_root = tempfile::tempdir().unwrap();
        common::copy_tree(&recorded.join("input"), rust_root.path());
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(&v2_root).unwrap().map(|e| e.unwrap().path()).filter(|p| p.join("scenario.json").exists()).collect();
        dirs.sort();
        let scenarios = dirs.iter().map(|dir| {
            let name = dir.file_name().unwrap().to_string_lossy().to_string();
            let copy = rust_root.path().join(&name);
            let database = copy.join("production.sqlite3");
            let state = || (sha(&database), rows(&database));
            let before = state();
            let started = std::time::Instant::now();
            let rust = deltabadger::figures::parity::figures(&copy).map_err(|e| format!("{e:?}"));
            let took = started.elapsed();
            // Reading a database in WAL mode creates its -wal and -shm files; a write would put bytes in the first.
            let logged = std::fs::metadata(copy.join("production.sqlite3-wal")).map_or(0, |log| log.len());
            let first_rebalance_sale = rusqlite::Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap()
                .query_row("SELECT MIN(created_at) FROM transactions WHERE side = 1 AND transaction_type NOT IN ('REGULAR', 'LIQUIDATION')", [], |r| r.get::<_, Option<String>>(0)).unwrap()
                .map(|t| chrono::NaiveDateTime::parse_from_str(&t, "%Y-%m-%d %H:%M:%S%.f").unwrap().and_utc());
            Scenario { normalized: serde_json::from_str(&std::fs::read_to_string(dir.join("normalized.json")).unwrap()).unwrap(), v2: serde_json::from_str(&std::fs::read_to_string(dir.join("expected.json")).unwrap()).unwrap(), rust, before, after: state(), logged, took, name, first_rebalance_sale }
        }).collect();
        Grid { scenarios } // rust_root is dropped here, and its directory removed
    })
}

/// Where two figures part: both sides around the first character that differs.
/// A figure this library does not compute is an object (`{"not_computed": reason}`) where 2.x has a text. It is
/// not a difference: `what_is_not_computed_is_named` holds the list of them, one by one.
fn difference(name: &str, path: &str, v2: &Value, rust: &Value, out: &mut Vec<String>) {
    match (v2, rust) {
        (_, Value::Object(b)) if b.contains_key("not_computed") => {}
        (Value::Object(a), Value::Object(b)) => {
            let mut keys: Vec<&String> = a.keys().chain(b.keys()).collect();
            keys.sort();
            keys.dedup();
            for key in keys { difference(name, &format!("{path}.{key}"), a.get(key).unwrap_or(&Value::Null), b.get(key).unwrap_or(&Value::Null), out); }
        }
        (Value::String(a), Value::String(b)) if a != b => {
            let at = a.bytes().zip(b.bytes()).position(|(x, y)| x != y).unwrap_or(a.len().min(b.len()));
            let cut = |s: &str| s.get(at.saturating_sub(120)..(at + 80).min(s.len())).unwrap_or("<not on a character boundary>").to_string();
            out.push(format!("{name} {path}, character {at}\n  2.x: {}\n  rust:  {}", cut(a), cut(b)));
        }
        (a, b) if a != b => out.push(format!("{name} {path}\n  2.x: {a}\n  rust:  {b}")),
        _ => {}
    }
}

/// Compares what `pick` takes from each side of every scenario, character for character.
fn compare(what: &str, pick: impl Fn(&Value) -> Value) {
    let grid = grid();
    assert_eq!(grid.scenarios.len(), SCENARIOS, "the grid has {} scenarios", grid.scenarios.len());
    let (mut out, mut differing) = (vec![], 0);
    for scenario in grid.scenarios.iter().filter(|s| !DIVERGENT.contains(&s.name.as_str())) {
        let before = out.len();
        match &scenario.rust {
            Ok(rust) => {
                let mut expected=scenario.normalized.clone();
                if scenario.name.starts_with("account_string_price_") {
                    let control=grid.scenarios.iter().find(|s|s.name=="account_deltabadger").unwrap();
                    for field in ["global_pnl","global_pnl_snapshot"] {
                        let recorded = &expected[field];
                        assert!(recorded.as_str().is_some_and(|text| text.contains("TypeError")), "{}: 2.x's {field} was {recorded}, not its TypeError", scenario.name);
                        expected[field]=control.normalized[field].clone();
                    }
                }
                if REALISES.contains(&scenario.name.as_str()) {
                    let first = scenario.first_rebalance_sale.unwrap_or_else(|| panic!("{}: no rebalance sale", scenario.name));
                    realised_difference(&scenario.name, &expected, &pick(&expected), &pick(rust), first, REALISES_TOTALS.contains(&scenario.name.as_str()), &mut out);
                } else {
                    difference(&scenario.name, "", &pick(&expected), &pick(rust), &mut out);
                }
            },
            Err(error) => out.push(format!("{}: {error}", scenario.name)),
        }
        if out.len() > before { differing += 1; }
    }
    assert!(out.is_empty(), "{what}: {differing} of {SCENARIOS} scenarios differ:\n{}", out[..out.len().min(8)].join("\n"));
}

/// One figure of every computed bot of a scenario.
fn of_bots(names: &'static [&'static str]) -> impl Fn(&Value) -> Value {
    move |out: &Value| {
        Value::Object(out["bots"].as_object().into_iter().flatten().filter(|(_, bot)| bot.get("metrics").is_some())
            .map(|(id, bot)| (id.clone(), Value::Object(names.iter().map(|name| (name.to_string(), bot[*name].clone())).collect()))).collect())
    }
}

#[test]
fn the_walk_over_the_orders_matches_v2_in_every_scenario() {
    compare("metrics", of_bots(&["metrics"]));
    // The grid means what it says only if the figures in it are figures: no scenario's walk ends in a raise.
    let walked = grid().scenarios.iter().flat_map(|s| s.v2["bots"].as_object().unwrap().values()).filter_map(|bot| bot["metrics"].as_str())
        .filter(|metrics| !metrics.contains("\"raised\"")).count();
    assert_eq!(walked, 214, "bots walked on the 2.x side");
}

#[test]
fn the_database_is_only_read() {
    for scenario in &grid().scenarios {
        assert!(scenario.rust.is_ok(), "{}: {:?}", scenario.name, scenario.rust);
        assert_eq!(scenario.before.0, scenario.after.0, "{}: production.sqlite3 changed", scenario.name);
        assert_eq!(scenario.before.1, scenario.after.1, "{}: a row changed", scenario.name);
        assert_eq!(scenario.logged, 0, "{}: something was written to the write-ahead log", scenario.name);
    }
}

#[test]
fn figures_are_computed_only_from_a_marked_scratch_copy() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("scenario.json"), r#"{"at": "2026-09-01T00:00:00Z", "bot_ids": [1], "script": {}}"#).unwrap();
    let error = deltabadger::figures::parity::figures(dir.path()).unwrap_err();
    assert!(matches!(&error, deltabadger::figures::FiguresError::Data(m) if m.contains("parity_scratch")), "{error:?}");
}

/// 20,000 orders of one asset, a sale of all of them, a holding with no price and no candles: 2.x's figures for a
/// long history, equal like any other, and within a bound no build should come near. What a quadratic pass
/// cannot meet is in rust/examples/figures_limits.rs: 100,000 orders against 6,250, with no 2.x to wait for.
#[test]
fn a_long_history_is_computed_in_linear_time() {
    let scenario = grid().scenarios.iter().find(|s| s.name == "long_history").unwrap();
    assert!(scenario.took < std::time::Duration::from_secs(60), "long_history took {:?}", scenario.took);
    let slowest = grid().scenarios.iter().filter(|s| s.name != "long_history").map(|s| s.took).max().unwrap();
    println!("long_history took {:?}; the slowest other scenario {slowest:?}", scenario.took);
    // Beside them, for the record: what 2.x took over the same figures (with its cache cold, as here).
    for scenario in grid().scenarios.iter().filter(|s| ["long_history", "priced_pairs", "unpriced_rebalances"].contains(&s.name.as_str())) {
        println!("{}: 2.x {} s, this library {:?}", scenario.name, scenario.v2["seconds"], scenario.took);
    }
}

#[test]
fn the_live_figures_match_v2_in_every_scenario() {
    compare("live", of_bots(&["live"]));
    let lives: Vec<&str> = grid().scenarios.iter().flat_map(|s| s.v2["bots"].as_object().unwrap().values()).filter_map(|bot| bot["live"].as_str()).collect();
    let count = |needle: &str| lives.iter().filter(|live| live.contains(needle)).count();
    // Every way the pass can end is met: marked at the market, fallen back to the last fills, or raised to a retry.
    assert_eq!((count("\"live_prices\""), count("\"prices_stale\":true"), count("\"raised\"")), (176, 21, 4), "of {} bots", lives.len());
}

/// 2.x leaves a held asset it cannot price out of the value without a word. The figures stay 2.x's; beside them
/// the library names what was left out and why. Everywhere else the list is empty.
#[test]
fn holdings_left_out_of_the_value_are_named_beside_the_figures() {
    let mut named = std::collections::BTreeMap::new();
    for scenario in &grid().scenarios {
        for (id, bot) in scenario.rust.as_ref().unwrap()["bots"].as_object().unwrap() {
            if bot["unpriced"].as_array().is_some_and(|list| !list.is_empty()) { named.insert(format!("{} {id}", scenario.name), bot["unpriced"].to_string()); }
        }
    }
    let expected: std::collections::BTreeMap<String, String> = [
        // The venue lists it and does not trade it: a member, both members, a quitter of an index, a member never priced.
        ("delisted_member 1", r#"[["BBB","delisted"]]"#),
        ("all_delisted 1", r#"[["AAA","delisted"],["BBB","delisted"]]"#),
        ("index_rotation 1", r#"[["LLL","delisted"]]"#),
        ("unpriceable_first 1", r#"[["LLL","delisted"]]"#),
        // It has a ticker, and the venue's answer has no price for it.
        ("price_missing 1", r#"[["BBB","no_price"]]"#),
        ("price_nan 1", r#"[["BBB","no_price"]]"#),
        ("price_infinity 1", r#"[["BTC","no_price"]]"#),
        ("price_unreadable 1", r#"[["BBB","no_price"]]"#),
        ("candles_end_early 1", r#"[["BBB","no_price"]]"#),
        ("split_fill_past_the_candles 1", r#"[["AAA","no_price"]]"#),
        ("long_history 1", r#"[["BBB","no_price"]]"#),
        // A Kraken code the venue no longer knows (`Unknown asset pair`), skipped as 2.x skips it.
        ("kraken_unknown_pair 1", r#"[["BTC","no_price"]]"#),
        // Rows recorded under a string that no listing of the venue is spelled as.
        ("old_rows 1", r#"[["ZZZ","no_ticker"],["aaa","no_ticker"]]"#),
    ].into_iter().map(|(bot, list)| (bot.to_string(), list.to_string())).collect();
    assert_eq!(named, expected);
}

#[test]
fn the_chart_marked_at_market_matches_v2_in_every_scenario() {
    compare("marked", of_bots(&["marked"]));
    compare("chart", of_bots(&["chart"]));
    let charts: Vec<&Value> = grid().scenarios.iter().flat_map(|s| s.v2["bots"].as_object().unwrap().values()).map(|bot| &bot["chart"]).filter(|chart| chart.is_object()).collect();
    let with = |name: &str, needle: &str| charts.iter().filter(|chart| chart[name].as_str().is_some_and(|text| text.contains(needle))).count();
    // Points that kept their fill mark (a null in a holding's series) and prices outside a grid's reach are both met.
    assert_eq!((charts.len(), with("assets", "null"), with("prices", "null"), with("pnl-only", "true")), (198, 24, 55, 1));
}

/// The chart marked at market leaves out of every point a holding the bot has no ticker for today, though the
/// money that bought it stays in what went in. Named beside the chart, as the live pass names its own; everywhere
/// else the list is empty.
#[test]
fn holdings_left_out_of_the_chart_are_named_beside_it() {
    let mut named = std::collections::BTreeMap::new();
    for scenario in &grid().scenarios {
        let rust = scenario.rust.as_ref().unwrap();
        let mut by_bot = vec![];
        for (id, bot) in rust["bots"].as_object().unwrap() {
            let Some(list) = bot["chart_omitted"].as_array().filter(|list| !list.is_empty()) else { continue };
            named.insert(format!("{} {id}", scenario.name), Value::Array(list.clone()).to_string());
            by_bot.extend(list.iter().map(|u| serde_json::json!([id.parse::<i64>().unwrap(), u[0], u[1]])));
        }
        // The account's list is the same, by bot, wherever the totals are computed.
        if let Some(listed) = rust["chart_omitted"].as_array() { assert_eq!(listed, &by_bot, "{}", scenario.name); }
    }
    let expected: std::collections::BTreeMap<String, String> = [
        // Delisted while held: the live pass names them too.
        ("delisted_member 1", r#"[["BBB","delisted"]]"#),
        ("index_rotation 1", r#"[["LLL","delisted"]]"#),
        ("unpriceable_first 1", r#"[["LLL","delisted"]]"#),
        ("old_rows 1", r#"[["ZZZ","no_ticker"],["aaa","no_ticker"]]"#),
        // Sold out, then delisted: nothing of it is held, so only the chart leaves it out.
        ("sold_out_then_delisted 1", r#"[["AAA","delisted"]]"#),
        // all_delisted is not here: with no ticker at all there are no candles, and the chart is the walk's own.
    ].into_iter().map(|(bot, list)| (bot.to_string(), list.to_string())).collect();
    assert_eq!(named, expected);
}

/// The figures the bots list is made of, for the scenarios whose every bot is computed.
fn totals(out: &Value) -> Value {
    serde_json::json!({ "profit_in_usd": of_bots(&["profit_in_usd"])(out), "global_pnl": out["global_pnl"], "global_pnl_snapshot": out["global_pnl_snapshot"],
                        "pnl_history": out["pnl_history"], "denomination": out["denomination"] })
}

#[test]
fn the_accounts_totals_match_v2_in_every_scenario() {
    compare("totals", |out| if out["bots"].as_object().is_some_and(|bots| bots.values().all(|bot| bot.get("metrics").is_some())) { totals(out) } else { Value::Null });
}

#[test]
fn the_market_is_asked_for_exactly_what_v2_asks_it() {
    // Where a figure is not computed the library stops asking, so those scenarios are left out here.
    let whole = |s: &&Scenario| !s.rust.as_ref().is_ok_and(|out| out.to_string().contains("not_computed"));
    // R3 refuses negative_fill; D-PAIR-FILL-VALUE names the unpriceable pair fill before asking the market.
    assert_eq!(grid().scenarios.iter().filter(whole).count(), SCENARIOS - 12);
    for scenario in grid().scenarios.iter().filter(whole) {
        assert_eq!(scenario.normalized["requests"], scenario.rust.as_ref().unwrap()["requests"], "{}", scenario.name);
    }
    let asked: usize = grid().scenarios.iter().map(|s| s.v2["requests"].as_array().map_or(0, Vec::len)).sum();
    assert_eq!(asked, 972, "requests on the 2.x side");
}

/// The one scenario with a bot this library does not compute: a bot of a type no build knows, beside a basket.
const NOT_COMPUTED: &str = "account_unknown_type";

#[test]
fn a_bot_of_another_type_is_not_computed_and_neither_is_a_total_that_needs_it() {
    let scenario = grid().scenarios.iter().find(|s| s.name == NOT_COMPUTED).unwrap();
    let rust = scenario.rust.as_ref().unwrap();
    assert_eq!(scenario.v2["bots"]["2"], serde_json::json!({ "type": "Bots::Withdrawal" }));
    let reason = "bot 2 is a Bots::Withdrawal: only baskets and index bots are computed";
    assert_eq!(rust["bots"]["2"], serde_json::json!({ "not_computed": reason }));
    for total in ["global_pnl", "global_pnl_snapshot", "pnl_history"] {
        assert_eq!(rust[total], serde_json::json!({ "not_computed": reason }), "{total}");
        // 2.x cannot load the bot either, and raises.
        assert!(scenario.v2[total].as_str().is_some_and(|text| text.contains("SubclassNotFound")), "2.x's {total}: {}", scenario.v2[total]);
    }
    // The basket beside it is computed as in any other scenario (the three tests above compare it).
    assert!(rust["bots"]["1"]["metrics"].is_string());
}

/// A pair bot's three layers are compared above with every other bot's. Beside them, what 2.x leaves in its cache
/// after a cold pass (the headline's snapshot and the page's inline chart read only that): every way each can end.
#[test]
fn a_pair_bots_caches_are_written_as_v2_writes_them() {
    compare("cache flags", of_bots(&["cached", "chart_cache"]));
    let mut ways = std::collections::BTreeMap::new();
    for scenario in &grid().scenarios {
        for bot in scenario.v2["bots"].as_object().unwrap().values().filter(|bot| bot.get("cached").is_some()) {
            *ways.entry((bot["cached"].as_bool().unwrap(), bot["chart_cache"].as_bool().unwrap())).or_insert(0) += 1;
        }
    }
    assert_eq!(ways.into_iter().collect::<Vec<_>>(), vec![((false, false), 8), ((false, true), 5), ((true, false), 3), ((true, true), 29)]);
}

/// D-SPLIT-NEVER-A-COIN: a 4:1 split of the BTC security that recorded no asset. 2.x's name fallback restates the coin
/// (its BTC amount is four times its twin's, where the report recorded the security); this library's figures are the twin's.
#[test]
fn a_security_split_never_restates_the_coin() {
    let of = |name: &str| grid().scenarios.iter().find(|s| s.name == name).unwrap();
    let (nameonly, recorded) = (of("crypto_security_split_nameonly"), of("crypto_security_split"));
    // 2.x restated the coin: its walk marks the restatement that moved a position; the twin's has none.
    let marked = |sc: &Scenario| sc.normalized["bots"].as_object().unwrap().values().any(|b| b["metrics"].as_str().is_some_and(|m| m.contains("\"restated_at\"")));
    assert!(marked(nameonly) && !marked(recorded), "2.x no longer restates the coin: drop the divergence");
    // The account's figures (totals, snapshot, history) are the twin's too.
    let whole = nameonly.rust.as_ref().unwrap();
    for (figure, value) in recorded.normalized.as_object().unwrap().iter().filter(|(k, _)| *k != "bots") {
        assert_eq!(&whole[figure], value, "{figure}: the account reads the coin as if the report had named the security");
    }
    // Every figure 2.x records, as the comparisons read them (the Rust side names more: what it leaves out).
    let rust = &whole["bots"];
    for (id, bot) in recorded.normalized["bots"].as_object().unwrap() {
        for (figure, value) in bot.as_object().unwrap() {
            assert_eq!(&rust[id][figure], value, "bot {id} {figure}: Rust reads the coin as if the report had named the security");
        }
    }
}

/// D1 and D2 (`DIVERGENT`): 2.x's recorded number, and this library's.
#[test]
fn the_named_divergences_hold() {
    let of = |name: &str| grid().scenarios.iter().find(|s| s.name == name).unwrap();
    let metrics = |scenario: &Scenario| -> (Value, Value) {
        let parse = |v: &Value| serde_json::from_str::<Value>(v["bots"]["1"]["metrics"].as_str().unwrap()).unwrap();
        (parse(&scenario.v2), parse(scenario.rust.as_ref().unwrap()))
    };
    // D1: 0.4 executed of 1 asked at 101, with no value reported. 2.x books what was asked (101), this library what
    // executed (40.4); both hold the 0.4.
    let (v2, rust) = metrics(of("pair_row_requested_fallback"));
    assert_eq!((&v2["total_quote_amount_invested"], &v2["total_base_amount"]), (&serde_json::json!("201.0"), &serde_json::json!("1.4")));
    assert_eq!((&rust["total_quote_amount_invested"], &rust["total_base_amount"]), (&serde_json::json!("140.4"), &serde_json::json!("1.4")));
    // D2, a zero price: 0.5 bought for 50. 2.x values the holding at that price, zero, and averages it in at zero.
    let (v2, rust) = metrics(of("pair_row_zero_price"));
    assert_eq!((&v2["chart"]["series"][0][1], &v2["average_buy_price"]), (&serde_json::json!("0.0"), &serde_json::json!("66.666666666666666666666666666667")));
    assert_eq!((&rust["chart"]["series"][0][1], &rust["average_buy_price"]), (&serde_json::json!("150.0"), &serde_json::json!("100.0")));
    // D2, a NULL price: 0.5 bought for 51. 2.x skips the fill; this library counts it, at 102.
    let (v2, rust) = metrics(of("pair_row_null_price_reported"));
    assert_eq!((v2["chart"]["labels"].as_array().unwrap().len(), &v2["total_quote_amount_invested"]), (1, &serde_json::json!("100.0")));
    assert_eq!((rust["chart"]["labels"].as_array().unwrap().len(), &rust["total_quote_amount_invested"]), (2, &serde_json::json!("151.0")));
    assert_eq!(rust["average_buy_price"], serde_json::json!("100.66666666666666666666666666667"));
}

/// D-PAIR-FILL-VALUE: each affected 2.x cell and the corrected or unavailable Rust metric.
#[test]
fn pair_fill_value_divergence_is_validated_against_v2() {
    let of = |name: &str| grid().scenarios.iter().find(|s| s.name == name).unwrap();
    let metrics = |v: &Value| serde_json::from_str::<Value>(v["bots"]["1"]["metrics"].as_str().unwrap()).unwrap();
    // D-PAIR-FILL-VALUE: 2.x omits these executions; Rust values the executed units at the stored price.
    for (name, quantity, value) in [("pair_row_open_partial", "1.4", "140.4"), ("pair_row_zero_proceeds", "1.3", "130.6")] {
        let s = of(name);
        let (v2, rust) = (metrics(&s.v2), metrics(s.rust.as_ref().unwrap()));
        assert_eq!(v2["total_base_amount"], "1.0", "{name}: 2.x no longer omits the fill");
        assert_eq!(v2["total_quote_amount_invested"], "100.0");
        assert_eq!(rust["total_base_amount"], quantity);
        assert_eq!(rust["total_quote_amount_invested"], value);
        assert_eq!(rust["chart"]["labels"].as_array().unwrap().len(), 2);
    }
    let s = of("pair_row_nil_amounts");
    assert!(metrics(&s.v2)["raised"].as_str().unwrap().contains("nil can't be coerced"));
    let rust = metrics(s.rust.as_ref().unwrap());
    assert_eq!(rust["total_base_amount"], "1.5");
    assert_eq!(rust["total_quote_amount_invested"], "150.0");
    let s = of("pair_row_nil_price_nil_quote");
    assert!(metrics(&s.v2)["raised"].as_str().unwrap().contains("undefined method"));
    assert_eq!(s.rust.as_ref().unwrap()["bots"]["1"]["metrics"], serde_json::json!({"not_computed": "executed fill value unavailable"}));
}

/// Beside the account's totals: the same holdings, by bot. A deleted bot is in no total and in no list.
#[test]
fn the_accounts_totals_name_what_they_leave_out() {
    for scenario in &grid().scenarios {
        let rust = scenario.rust.as_ref().unwrap();
        let Some(listed) = rust["unpriced"].as_array() else { continue };
        let by_bot: Vec<Value> = rust["bots"].as_object().unwrap().iter()
            .flat_map(|(id, bot)| bot["unpriced"].as_array().into_iter().flatten().map(move |u| serde_json::json!([id.parse::<i64>().unwrap(), u[0], u[1]]))).collect();
        assert_eq!(listed, &by_bot, "{}", scenario.name);
    }
    let of = |name: &str| grid().scenarios.iter().find(|s| s.name == name).unwrap().rust.as_ref().unwrap()["unpriced"].to_string();
    assert_eq!(of("all_delisted"), r#"[[1,"AAA","delisted"],[1,"BBB","delisted"]]"#);
    assert_eq!(of("basket_buys"), "[]");
}

/// Everything this library returns as "not computed", figure by figure, with what 2.x has in its place.
#[test]
fn what_is_not_computed_is_named() {
    fn collect(name: &str, path: &str, v2: &Value, rust: &Value, out: &mut Vec<(String, String, String)>) {
        match rust {
            Value::Object(b) if b.contains_key("not_computed") => out.push((format!("{name}{path}"), b["not_computed"].as_str().unwrap().to_string(), v2.to_string())),
            Value::Object(b) => for (key, value) in b { collect(name, &format!("{path}.{key}"), &v2[key], value, out); },
            _ => {}
        }
    }
    let mut found = vec![];
    for scenario in &grid().scenarios { collect(&scenario.name, "", &scenario.v2, scenario.rust.as_ref().unwrap(), &mut found); }
    let listed: Vec<String> = found.iter().map(|(place, reason, _)| format!("{place}: {reason}")).collect();
    let unknown = "bot 2 is a Bots::Withdrawal: only baskets and index bots are computed";
    let number = deltabadger::figures::NOT_A_NUMBER;
    let mut expected: Vec<String> = [".bots.2", ".global_pnl", ".global_pnl_snapshot", ".pnl_history"].iter().map(|place| format!("account_unknown_type{place}: {unknown}")).collect();
    // A candle that is no number: the walk and the live figures stand, the chart and what is drawn from it do not.
    expected.extend([".bots.1.marked", ".bots.1.chart", ".pnl_history"].iter().map(|place| format!("candle_nan{place}: {number}")));
    // RULING-R2: the existing row_readings fixture has a positive execution without a price.
    for name in ["row_readings","tax_lots","unpriced_rebalances","unpriced_sales","pair_row_nil_price_nil_quote"] {
        expected.extend([".bots.1.metrics", ".bots.1.live", ".bots.1.marked", ".bots.1.chart", ".bots.1.profit_in_usd", ".global_pnl", ".global_pnl_snapshot", ".pnl_history"].iter().map(|place|format!("{name}{place}: executed fill value unavailable")));
    }
    expected.extend([".bots.1.metrics", ".bots.1.live", ".bots.1.marked", ".bots.1.chart", ".bots.1.profit_in_usd", ".global_pnl", ".global_pnl_snapshot", ".pnl_history"].iter().map(|place|format!("negative_fill{place}: negative fill field")));
    expected.push("account_no_provider.denomination: Currency conversion unavailable".into());
    for name in ["account_rate_missing","account_rates_down","account_rates_refused"] {
        for field in ["bots.2.profit_in_usd","global_pnl","global_pnl_snapshot","pnl_history"] {
            expected.push(format!("{name}.{field}: Currency conversion unavailable"));
        }
        if name!="account_rates_refused" {expected.push(format!("{name}.denomination: Currency conversion unavailable"));}
    }
    let mut listed=listed;listed.sort();expected.sort();
    assert_eq!(listed, expected);
    // Unreadable batch prices are omitted by 2.x and named as no_price above; an unreadable candle
    // still prevents the chart from being computed.
    for (place, reason, v2) in &found {
        if reason == number { assert!(v2.contains("null"), "{place}: 2.x has {v2}"); }
    }
}

#[test]
fn normalized_oracle_changes_only_the_named_fill_histories() {
    let mut changed=vec![];
    for scenario in &grid().scenarios {
        let mut original=scenario.v2.clone(); original.as_object_mut().unwrap().remove("seconds");
        if original!=scenario.normalized{changed.push(scenario.name.as_str());}
    }
    // 2.x reads buys through Transaction.normalized_fill itself; what is left is a sale with no reported proceeds,
    // which 2.x books P/L-neutral and judges "unknown" on purpose. B2b: random_6 and unpriced_sales differed from
    // 2.x only in unpriced LIQUIDATION sells, which the counterfactual now reads raw, as 2.x does (RULING-B2B-1 MQ6).
    // D-PAIR-FILL-VALUE and D1 additionally normalize these four row cases and six seeded pair histories.
    assert_eq!(changed, vec!["pair_row_nil_amounts", "pair_row_open_partial", "pair_row_requested_fallback", "pair_row_zero_proceeds",
        "random_10", "random_12", "random_14", "random_15", "random_17", "random_18", "random_19", "random_2", "random_20", "random_22", "random_24", "random_3", "random_4", "random_7", "random_9",
        "random_pair_1", "random_pair_4", "random_pair_5", "random_pair_6", "random_pair_7", "random_pair_8"]);
}

/// KuCoin's candles (Exchanges::Kucoin#get_candles under CandleSeriesCache), one market cache across a scenario's steps:
/// a cold walk over two windows (and an empty one before a listing), a tail from the last stored candle, a tail whose
/// overlapping candle moved and the whole series read again; and a failed later window, which leaves that holding
/// without a grid. Every step asks the venue for exactly what 2.x asked.
#[test]
fn a_kucoin_series_is_kept_across_steps_and_asked_for_as_v2_asks() {
    let of = |name: &str| grid().scenarios.iter().find(|s| s.name == name).unwrap();
    for name in ["kucoin_series", "kucoin_failed_window"] {
        let scenario = of(name);
        assert_eq!(scenario.v2["steps"], scenario.rust.as_ref().unwrap()["steps"], "{name}");
    }
    let steps = of("kucoin_series").v2["steps"].as_array().unwrap().clone();
    let asked = |step: usize| steps[step]["requests"].as_array().unwrap().iter().filter(|r| r.as_str().unwrap().contains("/candles?")).count();
    assert_eq!((asked(0), asked(1), asked(2)), (4, 2, 4), "a cold walk, two tails, a tail and a rebuild");
    assert!(steps[1]["requests"].to_string().contains("startAt=1773187200"), "the tail starts AT the last stored candle");
    // The failed window: that holding has no grid in the chart, the other has.
    let chart = &of("kucoin_failed_window").v2["bots"].as_object().unwrap().values().next().unwrap()["chart"]["prices"];
    assert!(chart.as_str().unwrap().contains("\"BTC\":[50000.0"), "{chart}");
}

/// Binance's candles (Exchanges::Binance#get_candles under CandleSeriesCache), as KuCoin's: a cold walk over pages of 1000
/// (ETH's ending at an empty page after its last candle), a tail from the last stored candle, a moved overlap and the whole
/// series read again; a failed later page, which leaves that holding without a grid; and Binance.US, the same code at its
/// own host. Every step asks the venue for exactly what 2.x asked.
#[test]
fn a_binance_series_is_kept_across_steps_and_asked_for_as_v2_asks() {
    let of = |name: &str| grid().scenarios.iter().find(|s| s.name == name).unwrap();
    for name in ["binance_series", "binance_failed_page", "binance_us_pair"] {
        let scenario = of(name);
        assert_eq!(scenario.v2["steps"], scenario.rust.as_ref().unwrap()["steps"], "{name}");
    }
    let steps = of("binance_series").v2["steps"].as_array().unwrap().clone();
    let asked = |step: usize| steps[step]["requests"].as_array().unwrap().iter().filter(|r| r.as_str().unwrap().contains("/klines?")).count();
    assert_eq!((asked(0), asked(1), asked(2)), (5, 3, 5), "a cold walk, two tails, a tail and a rebuild");
    assert!(steps[1]["requests"].to_string().contains("startTime=1773187200000"), "the tail starts AT the last stored candle");
    let chart = &of("binance_failed_page").v2["bots"].as_object().unwrap().values().next().unwrap()["chart"]["prices"];
    assert!(chart.as_str().unwrap().contains("\"BTC\":[50000.0"), "{chart}");
    assert!(of("binance_us_pair").v2["requests"].to_string().contains("GET api.binance.us/api/v3/klines?"));
}

/// Kraken (Exchanges::Kraken#get_tickers_prices and #get_candles under CandleSeriesCache): the bulk Ticker, then XBTUSD on
/// its own (the bulk names it XXBTZUSD); one OHLC read per series from a second before its start, a tail from a second
/// before the last stored candle, a moved overlap and the whole series read again; the `error` array failing a series (that
/// holding ungridded) and the bulk read (the bot's prices stale); and `Unknown asset pair` skipping one code.
#[test]
fn a_kraken_series_is_kept_across_steps_and_asked_for_as_v2_asks() {
    let of = |name: &str| grid().scenarios.iter().find(|s| s.name == name).unwrap();
    for name in ["kraken_series", "kraken_errors", "kraken_unknown_pair"] {
        let scenario = of(name);
        assert_eq!(scenario.v2["steps"], scenario.rust.as_ref().unwrap()["steps"], "{name}");
    }
    let steps = of("kraken_series").v2["steps"].as_array().unwrap().clone();
    let asked = |step: usize| steps[step]["requests"].as_array().unwrap().iter().filter(|r| r.as_str().unwrap().contains("/OHLC?")).count();
    assert_eq!((asked(0), asked(1), asked(2)), (2, 2, 3), "a cold read, two tails, a tail and a rebuild");
    assert!(steps[1]["requests"].to_string().contains("pair=XBTUSD&since=1773187199"), "the tail starts a second before the last stored candle");
    assert!(steps[0]["requests"].to_string().contains("Ticker?pair=XBTUSD"), "the code the bulk read did not return is asked for alone");
    let bot = |name: &str| of(name).v2["bots"].as_object().unwrap().values().next().unwrap().clone();
    assert!(bot("kraken_errors")["live"].as_str().unwrap().contains("\"prices_stale\":true"));
    assert!(bot("kraken_errors")["chart"]["prices"].as_str().unwrap().contains("40000.0,null]"), "BTC has no grid");
}

/// MEXC, Bitrue and BingX (each Exchange's #get_tickers_prices and #get_candles under CandleSeriesCache): MEXC's 500-kline
/// windows from the start to now, an empty one too; Bitrue's pages of 1440 read back from now by fromIdx, to where its
/// history starts; BingX's one read of the newest 1000 klines and its code/msg/data envelope. Each a cold read, a tail
/// from the last stored candle, a moved overlap and the whole series read again; a failed page leaves that holding without
/// a grid, and BingX's refusing ticker leaves the bot's prices stale.
#[test]
fn mexc_bitrue_and_bingx_series_are_kept_across_steps_and_asked_for_as_v2_asks() {
    let of = |name: &str| grid().scenarios.iter().find(|s| s.name == name).unwrap();
    for venue in ["mexc", "bitrue", "bingx"] {
        for name in [format!("{venue}_series"), format!("{venue}_failed_page")] {
            let scenario = of(&name);
            assert_eq!(scenario.v2["steps"], scenario.rust.as_ref().unwrap()["steps"], "{name}");
        }
        let chart = &of(&format!("{venue}_failed_page")).v2["bots"].as_object().unwrap().values().next().unwrap()["chart"]["prices"];
        assert!(chart.as_str().unwrap().contains("\"BTC\":[50000.0"), "{venue}: {chart}");
    }
    // Each step's requests are the distinct ones: a rebuild's first page is the tail's own request.
    let asked = |name: &str, needle: &str| -> Vec<usize> {
        of(name).v2["steps"].as_array().unwrap().iter().map(|step| step["requests"].as_array().unwrap().iter().filter(|r| r.as_str().unwrap().contains(needle)).count()).collect()
    };
    assert_eq!(asked("mexc_series", "/api/v3/klines?"), [8, 2, 6], "four windows a series cold, one a tail, a tail and a rebuild");
    assert_eq!(asked("bitrue_series", "/market/kline?"), [3, 2, 3], "BTC's two pages and ETH's one, one each a tail, a tail and a rebuild (its first page the tail's)");
    assert_eq!(asked("bingx_series", "/market/kline?"), [2, 2, 2], "one read a series, the rebuild the tail's own");
    let bingx = of("bingx_failed_page").v2["bots"].as_object().unwrap().values().next().unwrap().clone();
    assert!(bingx["live"].as_str().unwrap().contains("\"prices_stale\":true"));
}

/// Bitvavo, Bitget and Bybit (each Exchange's #get_tickers_prices and #get_candles under CandleSeriesCache): Bitvavo's pages
/// of 1440 read back from now by `end`; Bitget's pages of 1000 from the start to endTime = now; Bybit's pages of 1000 from
/// the start, newest first within a page, under its retCode envelope. Each a cold read, a tail from the last stored candle,
/// a moved overlap and the whole series read again; a failed later page leaves that holding without a grid, and Bybit's
/// refusing ticker leaves the bot's prices stale.
#[test]
fn bitvavo_bitget_and_bybit_series_are_kept_across_steps_and_asked_for_as_v2_asks() {
    let of = |name: &str| grid().scenarios.iter().find(|s| s.name == name).unwrap();
    for venue in ["bitvavo", "bitget", "bybit"] {
        for name in [format!("{venue}_series"), format!("{venue}_failed_page")] {
            let scenario = of(&name);
            assert_eq!(scenario.v2["steps"], scenario.rust.as_ref().unwrap()["steps"], "{name}");
        }
        let chart = &of(&format!("{venue}_failed_page")).v2["bots"].as_object().unwrap().values().next().unwrap()["chart"]["prices"];
        assert!(chart.as_str().unwrap().contains("\"BTC\":[50000.0"), "{venue}: {chart}");
    }
    let asked = |name: &str, needle: &str| -> Vec<usize> {
        of(name).v2["steps"].as_array().unwrap().iter().map(|step| step["requests"].as_array().unwrap().iter().filter(|r| r.as_str().unwrap().contains(needle)).count()).collect()
    };
    for (name, needle) in [("bitvavo_series", "/candles?"), ("bitget_series", "/market/candles?"), ("bybit_series", "/market/kline?")] {
        assert_eq!(asked(name, needle), [3, 2, 4], "{name}: BTC's two pages and ETH's one, one each a tail, then BTC's tail and its two-page rebuild beside ETH's tail");
    }
    let bybit = of("bybit_failed_page").v2["bots"].as_object().unwrap().values().next().unwrap().clone();
    assert!(bybit["live"].as_str().unwrap().contains("\"prices_stale\":true"));
}

/// Gemini, Hyperliquid and Coinbase (each Exchange's #get_tickers_prices and #get_candles under CandleSeriesCache): Gemini's
/// one read of its fixed recent window, kept from the start on; Hyperliquid's allMids and one candleSnapshot, both POST
/// /info, the body in the line; Coinbase's windows of 350 days to now. Each a cold read, a tail from the last stored candle, a
/// moved overlap and the whole series read again; a failed read leaves only that holding without a grid; a price read
/// answering an error, or refused (2.x returns it a Failure), leaves the bot's prices stale; a tokenized stock priced and charted by its pair;
/// and a pair bot whose listing is not available, unpriced.
#[test]
fn gemini_hyperliquid_and_coinbase_series_are_kept_across_steps_and_asked_for_as_v2_asks() {
    let of = |name: &str| grid().scenarios.iter().find(|s| s.name == name).unwrap();
    let bot = |name: &str| of(name).v2["bots"].as_object().unwrap().values().next().unwrap().clone();
    for venue in ["gemini", "hyperliquid", "coinbase"] {
        for name in ["series", "failed_page", "stale", "refused"].map(|kind| format!("{venue}_{kind}")) {
            let scenario = of(&name);
            assert_eq!(scenario.v2["steps"], scenario.rust.as_ref().unwrap()["steps"], "{name}");
        }
        for name in ["series", "failed_page"].map(|kind| format!("{venue}_{kind}")) {
            assert!(bot(&name)["live"].as_str().unwrap().contains("\"live_prices\""), "{name}");
        }
        for name in ["stale", "refused"].map(|kind| format!("{venue}_{kind}")) {
            assert!(bot(&name)["live"].as_str().unwrap().contains("\"prices_stale\":true"), "{name}");
        }
        // The failed read costs BTC its grid (its fill marks only); ETH is charted.
        let chart: Value = serde_json::from_str(bot(&format!("{venue}_failed_page"))["chart"]["prices"].as_str().unwrap()).unwrap();
        assert!(chart["BTC"].as_array().unwrap().last().unwrap().is_null() && chart["ETH"].as_array().unwrap().last().unwrap().is_number(), "{venue}: {chart}");
    }
    let asked = |name: &str, needle: &str| -> Vec<usize> {
        of(name).v2["steps"].as_array().unwrap().iter().map(|step| step["requests"].as_array().unwrap().iter().filter(|r| r.as_str().unwrap().contains(needle)).count()).collect()
    };
    // Gemini's tail and rebuild are one GET (the steps list it once); Hyperliquid's are two bodies; Coinbase's BTC walk is
    // six windows cold, ETH's six (empty before its listing).
    assert_eq!(asked("gemini_series", "/v2/candles/"), [2, 2, 2]);
    assert_eq!(asked("hyperliquid_series", "candleSnapshot"), [2, 2, 3]);
    assert_eq!(asked("coinbase_series", "/candles?"), [12, 2, 8]);
    for name in ["hyperliquid_stock", "hyperliquid_unavailable"] {
        let scenario = of(name);
        assert_eq!(scenario.v2["steps"], scenario.rust.as_ref().unwrap()["steps"], "{name}");
    }
    assert!(bot("hyperliquid_stock")["live"].as_str().unwrap().contains("\"live_prices\""));
    assert!(bot("hyperliquid_stock")["chart"]["prices"].as_str().unwrap().contains("\"AAA\":["));
    assert!(bot("hyperliquid_unavailable")["live"].as_str().unwrap().contains("\"prices_stale\":true"));
}

/// PLAN-A17 A17-3: the recorded CoinGecko accounts (`account_coingecko`, `account_string_price_coingecko`) through the web's
/// conversions (web::tracker::fx over jobs::market::Feed, as the bots page and the tracker get them), not only this
/// library's scripted market: the display rate equals 2.x's Denomination, from one `exchange_rates` answer, and every
/// CoinGecko request is one 2.x made (the pro plan ping aside: the recording harness pre-seeds the plan).
#[test]
fn coingecko_accounts_convert_through_the_web_as_v2_does() {
    let _ = grid(); // computed on its own runtime, before this test's
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(coingecko_accounts_convert());
}
async fn coingecko_accounts_convert() {
    let recorded = common::frozen("figures-grid", |dir| dir.join("expected").is_dir() && dir.join("input").is_dir());
    for name in ["account_coingecko", "account_string_price_coingecko"] {
        let v2 = &grid().scenarios.iter().find(|s| s.name == name).unwrap().v2;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("production.sqlite3");
        std::fs::copy(recorded.join("input").join(name).join("production.sqlite3"), &file).unwrap();
        let sc: Value = serde_json::from_str(&std::fs::read_to_string(recorded.join("input").join(name).join("scenario.json")).unwrap()).unwrap();
        // The recording harness keys a price by its ids and currency; the wire keys a request by its whole sorted query.
        let mut script = serde_json::Map::new();
        for (key, reply) in sc["script"].as_object().unwrap() {
            let key = match key.strip_prefix("GET api.coingecko.com/api/v3/simple/price?") {
                Some(query) => {
                    let mut pairs: Vec<&str> = query.split('&').chain(["include_24hr_change=false", "include_24hr_vol=false", "include_last_updated_at=false", "include_market_cap=false", "precision=full"]).collect();
                    pairs.sort_unstable();
                    format!("GET api.coingecko.com/api/v3/simple/price?{}", pairs.join("&"))
                }
                None => key.clone(),
            };
            script.insert(key, reply.clone());
        }
        script.insert("GET pro-api.coingecko.com/api/v3/ping".into(), serde_json::json!({"status": 401, "body": {}}));
        // 2.x stored the rows under its own secret: the copy holds them as plaintext, which both read.
        rusqlite::Connection::open(&file).unwrap().execute_batch("UPDATE app_configs SET value='coingecko' WHERE key='market_data_provider';
            UPDATE app_configs SET value='CG-demo-key' WHERE key='coingecko_api_key';").unwrap();
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let env = common::web::env(common::web::SECRET);
        let app = deltabadger::web::App::new(deltabadger::web::Config::from_env(&env).unwrap(), &env, rusqlite::Connection::open(&file).unwrap(), common::web::TestClock::at(sc["at"].as_str().unwrap())).unwrap()
            .with_figure_source(deltabadger::web::figure::loading::Source::Counted(Value::Object(script), log.clone())).unwrap();
        let user = sc["user_id"].as_i64().unwrap();
        let prepared = deltabadger::web::tracker::fx::prepare(&app, user).await.unwrap();
        let now = app.now().timestamp();
        let denomination = app.db(move |c| prepared.denomination(c, user, now)).await.unwrap().unwrap_or_else(|| panic!("{name}: no rate"));
        let expected: Value = serde_json::from_str(v2["denomination"].as_str().unwrap()).unwrap();
        assert_eq!((denomination.currency.as_str(), denomination.rate.to_s_f()), (expected["currency"].as_str().unwrap(), expected["rate"].as_str().unwrap().to_string()), "{name}");
        let asked = log.lock().unwrap().clone();
        assert_eq!(asked.iter().filter(|k| k.ends_with("/exchange_rates")).count(), 1, "{name}: {asked:?}");
        let theirs: Vec<&str> = v2["requests"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        for request in asked.iter().filter(|k| !k.contains("/ping")) { assert!(theirs.contains(&request.as_str()), "{name}: 2.x never asked {request}: {theirs:?}"); }
    }
}

/// D-REBALANCE-REALISES (`REALISES`): in every listed scenario the cells it moves do move, 2.x's evidence and this
/// library's are pinned for `swaps`, and the totals move only where a sale beyond the holding or an unpriced
/// liquidation of a bought asset says they must.
#[test]
fn rebalance_sales_realise_their_pnl() {
    let of = |name: &str| grid().scenarios.iter().find(|s| s.name == name).unwrap();
    let metrics = |v: &Value| serde_json::from_str::<Value>(v["bots"]["1"]["metrics"].as_str().unwrap()).unwrap();
    let d = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_string).parse::<f64>().unwrap();
    for name in REALISES {
        let s = of(name);
        let (v2, rust) = (metrics(&s.normalized), metrics(s.rust.as_ref().unwrap()));
        let cost = |m: &Value| (m["realised_pnl"].clone(), m["chart"]["invested_series"].clone(),
            m["asset_breakdown"].as_object().unwrap().iter().map(|(k, e)| (k.clone(), e["quote_invested"].clone())).collect::<Vec<_>>());
        assert_ne!(cost(&v2), cost(&rust), "{name}: realised P/L or a holding's cost, now or along the way, moves");
        assert_eq!(v2["asset_breakdown"].as_object().unwrap().keys().collect::<Vec<_>>(), rust["asset_breakdown"].as_object().unwrap().keys().collect::<Vec<_>>(), "{name}");
        if REALISES_TOTALS.contains(&name) {
            assert_ne!(v2["pnl"], rust["pnl"], "{name}: the total moves");
            let (was, now) = (d(&v2["total_quote_amount_invested"]), d(&rust["total_quote_amount_invested"]));
            let (was_estimate, now_estimate) = (d(&v2["estimated_proceeds"]), d(&rust["estimated_proceeds"]));
            // The excess of a sale beyond the holding is money that came in; an unpriced liquidation of a bought asset
            // is estimated at what it was paid, not at the cost carried over.
            assert!(now > was || now_estimate != was_estimate, "{name}: contributed {was} -> {now}, estimated {was_estimate} -> {now_estimate}");
        }
    }
    let s = of("swaps");
    let (v2, rust) = (metrics(&s.v2), metrics(s.rust.as_ref().unwrap()));
    let cost = |m: &Value| ["realised_pnl", "AAA", "BBB"].map(|k| m.get(k).unwrap_or(&m["asset_breakdown"][k]["quote_invested"]).to_string());
    // 2.x: the swaps realise nothing, and BBB carries AAA's old cost.
    assert_eq!(cost(&v2), ["0", "\"179.1035623747160009382142960823275291971930482013218122157713364242158246515998959437647358961042542687665188\"",
        "\"120.6964376163239990617857039176724708028069517986781877842286635757841753484001040562352641038957457312334812\""]);
    // Rust: the swaps realise their gain and BBB costs what it was bought for; cost less realised is 2.x's 299.8 to the digit.
    assert_eq!(cost(&rust), ["\"0.706961267662527682\"", "\"179.106961226522527682\"", "\"121.40000003218\""]);
    assert_eq!(v2["pnl"], rust["pnl"], "swaps: the total stands");
}
