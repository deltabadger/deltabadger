//! While the ledger is updating (rows landed since the walk, during an import or not), the tracker page re-shows the tiles
//! and the positions exactly as it last rendered them warm, marked "Updating…", instead of spinners (beta.15 plan item 2).
//! Anything else that makes the walk Cold (a stopped import, another key, a Merge, no snapshot for the view) is as before.
mod common;
use deltabadger::jobs::{state, Outcome};
use deltabadger::sync::jobs::LEDGER_SYNC;

#[path = "support/tracker_fx.rs"]
mod fx;
use fx::*;

const MARKER: &str = "<i class=\"tracker-sync__dot\"></i>Updating…";
const SPINNER: &str = "loader--small";

fn between<'a>(body: &'a str, from: &str, to: &str) -> &'a str {
    let start = body.find(from).unwrap_or_else(|| panic!("{from} not in {body}"));
    let end = start + body[start..].find(to).unwrap_or_else(|| panic!("{to} not after {from}"));
    &body[start..end]
}
/// The six tiles, as the page placed them.
fn tiles(body: &str) -> &str { between(body, "<div class=\"widget data-grid data-grid--six\">", "<div class=\"widget widget--controls tracker-record\"") }
/// The record's Positions pane: its status filter and its table.
fn positions(body: &str) -> &str { between(body, "data-pane=\"pos\"", "<div class=\"tracker-record__actions\">") }

/// An incremental import under way that has stored a row the walk has not read yet (an import alone, with nothing new
/// stored, leaves the publication as it is: the page shows it).
fn importing(fx: &Fx) {
    state::mark_incomplete(&fx.c(), LEDGER_SYNC, Some(&fx.s.api_key_id.to_string()), at()).unwrap();
    fx.exec("UPDATE account_transactions SET updated_at='2026-09-30 12:00:00' WHERE id=(SELECT max(id) FROM account_transactions)");
}
fn imported(fx: &Fx) { state::record_success(&fx.c(), LEDGER_SYNC, Some(&fx.s.api_key_id.to_string()), at()).unwrap(); }
fn snapshot_shown(warm: &str, body: &str) {
    assert_eq!(tiles(body), tiles(warm), "the tiles as last rendered warm");
    assert_eq!(positions(body), positions(warm), "the positions as last rendered warm");
    assert!(body.contains(MARKER), "marked as updating: {body}");
}
fn cold(body: &str) {
    assert!(!body.contains(MARKER), "no marker: {body}");
    assert!(positions(body).contains(SPINNER), "the positions wait, as before: {body}");
}

/// A warm page, then the import starts: the same tiles and positions, byte for byte, beside the marker. Rows landing
/// (a buy, a sale), or the live Binance writer's invalidation, keep it so; the walk's publication brings fresh figures
/// with no marker.
#[tokio::test(flavor = "current_thread")]
async fn an_import_reshows_the_last_warm_figures_until_the_walk_publishes() {
    let fx = alpaca_synced("0.02").await;
    assert_eq!(run(&fx).await, Outcome::Done);
    let app = app(&fx);
    let warm = get(&fx, &app, "/tracker").await.body;
    assert!(!warm.contains(MARKER) && !tiles(&warm).contains(SPINNER) && positions(&warm).contains("BTC"), "{warm}");

    importing(&fx);
    snapshot_shown(&warm, &get(&fx, &app, "/tracker").await.body);
    insert_row(&fx.c(), fx.owner(), fx.s.exchange_id, 0, "BTC", "0.01", Some(("USD", "600")), "2026-09-03 00:00:00");
    snapshot_shown(&warm, &get(&fx, &app, "/tracker").await.body);
    // The import done, its rows not walked yet: still updating.
    imported(&fx);
    snapshot_shown(&warm, &get(&fx, &app, "/tracker").await.body);
    insert_row(&fx.c(), fx.owner(), fx.s.exchange_id, 1, "BTC", "0.001", Some(("USD", "70")), "2026-09-04 00:00:00");
    snapshot_shown(&warm, &get(&fx, &app, "/tracker").await.body);
    // The live Binance writer's invalidation keeps the publication (the fingerprint moved; strict readers are Cold).
    deltabadger::tracker::invalidate_derived(&fx.c(), fx.owner(), at().date_naive()).unwrap();
    snapshot_shown(&warm, &get(&fx, &app, "/tracker").await.body);
    assert!(matches!(deltabadger::tracker::cache::read(&fx.c(), fx.owner(), None, at()).unwrap(), deltabadger::tracker::cache::State::Cold), "strict readers stay Cold");

    assert_eq!(run(&fx).await, Outcome::Done);
    let fresh = get(&fx, &app, "/tracker").await.body;
    assert!(!fresh.contains(MARKER), "{fresh}");
    assert_ne!(tiles(&fresh), tiles(&warm), "the walk's own figures");
    assert!(!tiles(&fresh).contains(SPINNER) && !positions(&fresh).contains(SPINNER));
}

/// A stopped import is named as before, never re-shown as updating.
#[tokio::test(flavor = "current_thread")]
async fn a_stopped_import_keeps_its_notice() {
    let fx = alpaca_synced("0.02").await;
    assert_eq!(run(&fx).await, Outcome::Done);
    let app = app(&fx);
    get(&fx, &app, "/tracker").await;
    let stopped = serde_json::json!({"last_run_at": "2026-09-01T10:00:00Z", "last_success_at": "2026-09-01T10:00:00Z", "last_error_at": "2026-09-02T09:00:00Z",
                                     "last_error": "venue refused", "incomplete_since": "2026-09-02T08:00:00Z"}).to_string();
    deltabadger::app_config::set_plain(&fx.c(), &format!("rust_job.ledger_sync:{}", fx.s.api_key_id), &stopped, at()).unwrap();
    let body = get(&fx, &app, "/tracker").await.body;
    assert!(body.contains("its history hasn't imported since 2026/09/02.") && !body.contains(MARKER), "{body}");
    assert!(positions(&body).contains("Paused until every exchange"), "{body}");
}

/// Nothing old is re-shown for another key: a rotated key or a lost ledger stamp is an import not complete under the
/// current credential, so the page states the balances and names the account (never the old figures, never a spinner);
/// with no healthy reader the page is Cold, as before.
#[tokio::test(flavor = "current_thread")]
async fn a_rotated_key_or_a_lost_stamp_pauses_and_no_reader_is_cold() {
    type Change = fn(&Fx);
    let cases: [(&str, Change, bool); 3] = [
        ("key rotated", |fx| { fx.c().execute("UPDATE api_keys SET secret=?1 WHERE id=?2", rusqlite::params![common::seed::cipher().encrypt("rotated"), fx.s.api_key_id]).unwrap(); }, true),
        ("no producer stamp", |fx| { fx.c().execute("UPDATE app_configs SET value='{}' WHERE key=?1", [format!("rust_job.ledger_origin:{}", fx.s.api_key_id)]).unwrap(); }, true),
        ("no healthy reader", |fx| { fx.c().execute("UPDATE api_keys SET status=0 WHERE id=?1", [fx.s.api_key_id]).unwrap(); }, false),
    ];
    for (name, change, paused) in cases {
        let fx = alpaca_synced("0.02").await;
        assert_eq!(run(&fx).await, Outcome::Done);
        let app = app(&fx);
        get(&fx, &app, "/tracker").await;
        importing(&fx);
        change(&fx);
        let body = get(&fx, &app, "/tracker").await.body;
        assert!(!body.contains(MARKER), "{name}: {body}");
        if paused {
            assert!(positions(&body).contains("Paused until every exchange") && body.contains("finished importing yet"), "{name}: {body}");
        } else {
            assert!(positions(&body).contains(SPINNER), "{name}: {body}");
        }
    }
}

/// A Merge (and a Binance CSV rewrite) replaces the history: the snapshot goes with the publication, so a later
/// publication's update is not shown the figures from before.
#[tokio::test(flavor = "current_thread")]
async fn a_merge_forgets_the_snapshot() {
    let fx = alpaca_synced("0.02").await;
    assert_eq!(run(&fx).await, Outcome::Done);
    let app = app(&fx);
    get(&fx, &app, "/tracker").await;
    deltabadger::tracker::invalidate_user(&fx.c(), fx.owner()).unwrap();
    assert_eq!(run(&fx).await, Outcome::Done);
    importing(&fx);
    assert!(matches!(deltabadger::tracker::cache::read_page(&fx.c(), fx.owner(), at()).unwrap(), deltabadger::tracker::cache::Published::Updating), "republished, now updating");
    cold(&get(&fx, &app, "/tracker").await.body);
}

/// The snapshot is of one view: another locale, display currency, hidden balances or scope has none of its own.
#[tokio::test(flavor = "current_thread")]
async fn another_view_has_no_snapshot() {
    let fx = alpaca_synced("0.02").await;
    assert_eq!(run(&fx).await, Outcome::Done);
    let app = app(&fx);
    let warm = get(&fx, &app, "/tracker").await.body;
    importing(&fx);
    cold(&get(&fx, &app, "/pl/tracker").await.body);
    cold(&get(&fx, &app, &format!("/tracker?exchange_id={}", fx.s.exchange_id)).await.body);
    fx.exec("UPDATE users SET hide_balances=1");
    cold(&get(&fx, &app, "/tracker").await.body);
    let currency: Option<String> = fx.c().query_row("SELECT display_currency FROM users WHERE id=?1", [fx.owner()], |r| r.get(0)).unwrap();
    fx.exec("UPDATE users SET hide_balances=0, display_currency='EUR'");
    cold(&get(&fx, &app, "/tracker").await.body);
    fx.c().execute("UPDATE users SET display_currency=?1 WHERE id=?2", rusqlite::params![currency, fx.owner()]).unwrap();
    snapshot_shown(&warm, &get(&fx, &app, "/tracker").await.body);
}

/// The current balances withhold the money (here: unpriced): the page states that, as today, and never re-shows the
/// figures the balances no longer vouch for.
#[tokio::test(flavor = "current_thread")]
async fn balances_that_withhold_are_not_covered_by_the_snapshot() {
    let fx = alpaca_synced("0.02").await;
    assert_eq!(run(&fx).await, Outcome::Done);
    let app = app(&fx);
    get(&fx, &app, "/tracker").await;
    importing(&fx);
    fx.exec("UPDATE exchange_account_balances SET usd_value=NULL, usd_price=NULL");
    let body = get(&fx, &app, "/tracker").await.body;
    assert!(!body.contains(MARKER), "{body}");
    assert!(positions(&body).contains(SPINNER), "{body}");
}

/// The app of `fx` on a clock the test moves.
fn app_on(fx: &Fx, clock: std::sync::Arc<common::web::TestClock>) -> deltabadger::web::App {
    let app = common::web::app(fx._dir.path(), common::web::SECRET, clock);
    for (key, value) in [("market_data_provider", "deltabadger"), ("market_data_url", "http://127.0.0.1:1"), ("market_data_token", "synthetic-token")] {
        deltabadger::app_config::set(&fx.c(), &app.cipher, key, value, app.now()).unwrap();
    }
    app
}
fn set_expiry(fx: &Fx, expires: chrono::DateTime<chrono::Utc>) {
    let key = deltabadger::tracker::cache::key(fx.owner());
    let mut v: serde_json::Value = serde_json::from_str(&fx.cache().0).unwrap();
    v["expires"] = serde_json::json!(expires.to_rfc3339());
    deltabadger::app_config::set_plain(&fx.c(), &key, &v.to_string(), at()).unwrap();
}

/// A snapshot is only as good as the publication it was drawn from: past that publication's expiry it is not re-shown,
/// though a later publication is still updating.
#[tokio::test(flavor = "current_thread")]
async fn a_snapshot_past_its_publications_expiry_is_cold() {
    let fx = alpaca_synced("0.02").await;
    assert_eq!(run(&fx).await, Outcome::Done);
    let clock = common::web::TestClock::at(AT);
    let app = app_on(&fx, clock.clone());
    set_expiry(&fx, at() + chrono::Duration::hours(1));
    let warm = get(&fx, &app, "/tracker").await.body;
    assert!(!positions(&warm).contains(SPINNER), "warm under the short-lived publication: {warm}");
    set_expiry(&fx, at() + chrono::Duration::days(30));
    importing(&fx);
    snapshot_shown(&warm, &get(&fx, &app, "/tracker").await.body);
    clock.set(at() + chrono::Duration::hours(2));
    cold(&get(&fx, &app, "/tracker").await.body);
}

/// Forgetting an owner's snapshots is per install: another install's user of the same id keeps theirs.
#[tokio::test(flavor = "current_thread")]
async fn forgetting_is_per_install() {
    let (one, two) = (alpaca_synced("0.02").await, alpaca_synced("0.02").await);
    assert_eq!(one.owner(), two.owner(), "the same user id on both installs");
    let mut warm = vec![];
    for fx in [&one, &two] {
        assert_eq!(run(fx).await, Outcome::Done);
        warm.push(get(fx, &app(fx), "/tracker").await.body);
    }
    deltabadger::tracker::invalidate_user(&one.c(), one.owner()).unwrap();
    assert_eq!(run(&one).await, Outcome::Done);
    for fx in [&one, &two] { importing(fx); }
    cold(&get(&one, &app(&one), "/tracker").await.body);
    snapshot_shown(&warm[1], &get(&two, &app(&two), "/tracker").await.body);
}

/// Plan chart-wait §1b: live Binance rows landing keep the chart's stored days drawn (no loader) while the sweep they
/// make owed (`wanted`) runs; a rewrite (a Binance CSV import, a Merge) still empties them.
#[tokio::test(flavor = "current_thread")]
async fn live_rows_keep_the_stored_chart_days() {
    use deltabadger::tracker::backfill;
    let fx = alpaca_synced("0.02").await;
    assert_eq!(run(&fx).await, Outcome::Done);
    let app = app(&fx);
    let cipher = app.cipher.clone();
    for d in ["2026-09-01", "2026-09-15", "2026-09-30"] {
        fx.c().execute("INSERT INTO portfolio_snapshots(user_id,date,value_usd,invested_usd,held_value_usd,held_cost_usd,partial,created_at,updated_at) VALUES (?1,?2,1000,1000,600,600,0,?2,?2)", rusqlite::params![fx.owner(), d]).unwrap();
    }
    deltabadger::app_config::set(&fx.c(), &cipher, &backfill::history_key(fx.owner()), &backfill::history_version(&fx.c(), fx.owner()).unwrap(), at()).unwrap();
    backfill::mark_calculated(&fx.c(), &cipher, fx.owner(), at()).unwrap();
    let drawn = |body: &str| body.contains("data-bot--chart-labels-value") && !between(body, "widget--chart", "</div>\n</div>").contains("class=\"loader\"");
    assert!(drawn(&get(&fx, &app, "/tracker").await.body), "the stored days are drawn");

    insert_row(&fx.c(), fx.owner(), fx.s.exchange_id, 0, "BTC", "0.001", Some(("USD", "70")), "2026-09-20 00:00:00");
    deltabadger::tracker::invalidate_derived(&fx.c(), fx.owner(), at().date_naive()).unwrap();
    let body = get(&fx, &app, "/tracker").await.body;
    assert!(drawn(&body), "live rows keep the stored days: {body}");
    assert!(backfill::wanted(&fx.c(), &cipher, fx.owner(), at().date_naive()).unwrap(), "the new rows are swept");
    assert!(deltabadger::app_config::get(&fx.c(), &cipher, &backfill::history_key(fx.owner())).unwrap().is_some(), "the history version stays");

    deltabadger::tracker::invalidate_user(&fx.c(), fx.owner()).unwrap();
    assert_eq!(fx.c().query_row("SELECT count(*) FROM portfolio_snapshots WHERE user_id=?1", [fx.owner()], |r| r.get::<_, i64>(0)).unwrap(), 0, "a rewrite empties them");
    assert!(deltabadger::app_config::get(&fx.c(), &cipher, &backfill::history_key(fx.owner())).unwrap().is_none());
}
