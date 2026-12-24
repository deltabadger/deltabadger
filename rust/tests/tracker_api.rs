//! PLAN-A11, Rust-only: the tracker through REST and MCP against the web form for the same input, its lock, its guard, the
//! wakes after a commit, and the bounds 2.x has none of (D-EXPORT-SIZE, D-MCP-LIST-TEXT). The 2.x parity is the page
//! grid's `api_tracker_*` and the control grid's `tracker_*` scenarios.
mod common;
use axum::{body::{to_bytes, Body}, http::Request};
use common::web::{self, Browser, Csrf, TestClock};
use deltabadger::web::{csrf, session, tracker::api, App};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

const HEADERS: &[(&str, &str)] = &[("origin", "http://localhost:3000"), ("accept", "text/vnd.turbo-stream.html, text/html")];
const TOOLS: [&str; 6] = ["list_account_transactions", "export_transactions_csv", "set_transfer_link", "set_transaction_price", "sync_tracker", "list_indices"];

fn install() -> (tempfile::TempDir, Connection, i64, App, Browser) { let (dir, c, owner, app, b, _) = install_clocked(); (dir, c, owner, app, b) }
fn install_clocked() -> (tempfile::TempDir, Connection, i64, App, Browser, Arc<TestClock>) { install_with(true) }
/// `wakers`: attach idle wakers (else the caller attaches its scheduler's).
fn install_with(wakers: bool) -> (tempfile::TempDir, Connection, i64, App, Browser, Arc<TestClock>) {
    let (dir, opened, seeded) = common::install_alpaca();
    let c = opened.primary;
    c.execute("UPDATE users SET confirmed_at=created_at, setup_completed=1, time_zone='UTC'", []).unwrap();
    let hash: String = c.query_row("SELECT encrypted_password FROM users WHERE id=?1", [seeded.user_id], |r| r.get(0)).unwrap();
    let clock = TestClock::at("2026-09-10T12:00:30.123456Z");
    let app = web::app(dir.path(), web::SECRET, clock.clone());
    if wakers { app.attach_jobs(deltabadger::jobs::Wakers::default()).unwrap(); }
    let token = csrf::new_token();
    let data = session::SessionData { user: Some((seeded.user_id, hash.chars().take(29).collect())), csrf: Some(token.clone()), ..Default::default() };
    let browser = Browser { cookie: Some(session::seal(&app.keys.session, &data, app.now())), page: Some(format!("<meta name=\"csrf-token\" content=\"{}\">", csrf::masked(&token))) };
    c.execute("INSERT INTO oauth_applications(name,uid,redirect_uri,confidential,scopes,created_at,updated_at) VALUES ('a11','a11','http://localhost/cb',0,'mcp api','2026-09-01 12:00:00','2026-09-01 12:00:00')", []).unwrap();
    let application = c.last_insert_rowid();
    for (token, scope) in [("a11-mcp", "mcp"), ("a11-api", "api")] {
        c.execute("INSERT INTO oauth_access_tokens(application_id,resource_owner_id,token,scopes,created_at,expires_in) VALUES (?1,?2,?3,?4,'2026-09-10 11:00:00',86400)", (application, seeded.user_id, token, scope)).unwrap();
    }
    c.execute("INSERT INTO connected_clients(user_id,oauth_application_id,mcp_tools,rest_tools,created_at,updated_at) VALUES (?1,?2,NULL,NULL,'2026-09-01 12:00:00','2026-09-01 12:00:00')", (seeded.user_id, application)).unwrap();
    let on: serde_json::Map<String, Value> = TOOLS.iter().map(|t| (t.to_string(), json!(true))).collect();
    c.execute("UPDATE users SET mcp_settings=?1,rest_settings=?1", [json!({"tool_permissions": on}).to_string()]).unwrap();
    (dir, c, seeded.user_id, app, browser, clock)
}

fn exchange(c: &Connection) -> i64 { c.query_row("SELECT id FROM exchanges ORDER BY id LIMIT 1", [], |r| r.get(0)).unwrap() }

fn row(c: &Connection, user: i64, kind: i64, base: &str, amount: &str, at: &str) -> i64 {
    c.execute("INSERT INTO account_transactions(user_id,exchange_id,entry_type,base_currency,base_amount,transacted_at,raw_data,manual_values,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,'{}','{}','2026-01-01 00:00:00','2026-01-01 00:00:00')",
              (user, exchange(c), kind, base, amount, at)).unwrap();
    c.last_insert_rowid()
}

/// One account_transactions row, every column.
fn stored(c: &Connection, id: i64) -> Value {
    let mut q = c.prepare("SELECT * FROM account_transactions WHERE id=?1").unwrap();
    let names: Vec<String> = q.column_names().iter().map(|s| s.to_string()).collect();
    q.query_row([id], |r| {
        Ok(Value::Object(names.iter().enumerate().map(|(i, n)| (n.clone(), match r.get_ref(i).unwrap() {
            rusqlite::types::ValueRef::Null => Value::Null, rusqlite::types::ValueRef::Integer(v) => json!(v), rusqlite::types::ValueRef::Real(v) => json!(v),
            rusqlite::types::ValueRef::Text(v) => json!(std::str::from_utf8(v).unwrap()), rusqlite::types::ValueRef::Blob(_) => panic!("blob"),
        })).collect()))
    }).unwrap()
}

async fn send(app: &App, method: &str, path: &str, token: &str, body: Option<Value>, session: Option<&str>) -> (u16, Option<String>, String) {
    let mut request = Request::builder().method(method).uri(path).header("host", "localhost:3000").header("authorization", format!("Bearer {token}"))
        .header("accept", "application/json, text/event-stream");
    if body.is_some() { request = request.header("content-type", "application/json"); }
    if let Some(session) = session { request = request.header("mcp-session-id", session).header("mcp-protocol-version", "2025-11-25"); }
    let response = deltabadger::web::router(app.clone()).oneshot(request.body(Body::from(body.map(|b| b.to_string()).unwrap_or_default())).unwrap()).await.unwrap();
    let status = response.status().as_u16();
    let session = response.headers().get("mcp-session-id").map(|v| v.to_str().unwrap().to_string());
    (status, session, String::from_utf8(to_bytes(response.into_body(), 64_000_000).await.unwrap().to_vec()).unwrap())
}

async fn rest(app: &App, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let (status, _, body) = send(app, method, path, "a11-api", body, None).await;
    (status, serde_json::from_str(&body).unwrap_or(json!(body)))
}

/// A tool's result, from a fresh session.
async fn mcp(app: &App, name: &str, args: Value) -> Value {
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"a11","version":"1"}}});
    let (_, session, _) = send(app, "POST", "/mcp", "a11-mcp", Some(init), None).await;
    let session = session.unwrap();
    assert_eq!(send(app, "POST", "/mcp", "a11-mcp", Some(json!({"jsonrpc":"2.0","method":"notifications/initialized"})), Some(&session)).await.0, 202);
    let (_, _, body) = send(app, "POST", "/mcp", "a11-mcp", Some(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":name,"arguments":args}})), Some(&session)).await;
    serde_json::from_str::<Value>(&body).unwrap()["result"].clone()
}

fn text(result: &Value) -> (&str, bool) { (result["content"][0]["text"].as_str().unwrap(), result["isError"] == true) }

fn wakes(app: &App) -> Vec<(String, Option<String>)> { app.job_wakers().unwrap().pending() }

/// The same stated price through the web's form (a USD account: no conversion), REST and MCP writes the same row.
#[tokio::test(flavor = "current_thread")]
async fn a_price_is_the_same_row_from_the_web_rest_and_mcp() {
    let mut rows = vec![];
    for surface in ["web", "rest", "mcp"] {
        let (_dir, c, owner, app, mut b) = install();
        c.execute("UPDATE users SET display_currency='USD'", []).unwrap();
        let id = row(&c, owner, 8, "ETH", "2", "2026-09-02 10:00:00");
        match surface {
            "web" => assert_eq!(b.send(&app, "PATCH", &format!("/tracker/transactions/{id}/price"), Some(&[("price", "12.5")]), Csrf::Header, HEADERS).await.status, 200),
            "rest" => assert_eq!(rest(&app, "PATCH", &format!("/api/v1/transactions/account/{id}/price"), Some(json!({"price_usd":"12.5"}))).await,
                                 (200, json!({"data":{"id":id,"price_usd":"12.5"},"error":null}))),
            _ => assert_eq!(text(&mcp(&app, "set_transaction_price", json!({"transaction_id":id,"price_usd":"12.5"})).await), (format!("Transaction #{id} priced at 12.5 USD.").as_str(), false)),
        }
        rows.push(stored(&c, id));
    }
    assert_eq!(rows[0]["manual_values"], json!("{\"price\":\"12.5\"}"));
    assert_eq!(rows[0], rows[1]);
    assert_eq!(rows[0], rows[2]);
}

/// The web's toggle, REST's `linked: true` and MCP link (then unlink) the same pair the same way.
#[tokio::test(flavor = "current_thread")]
async fn a_link_and_an_unlink_are_the_same_rows_from_the_web_rest_and_mcp() {
    let mut linked = vec![];
    let mut unlinked = vec![];
    for surface in ["web", "rest", "mcp"] {
        let (_dir, c, owner, app, mut b) = install();
        let w = row(&c, owner, 5, "BTC", "0.3", "2026-09-03 12:00:00");
        let d = row(&c, owner, 4, "BTC", "0.2999", "2026-09-04 12:00:00");
        for link in [true, false] {
            match surface {
                "web" => assert_eq!(b.send(&app, "PATCH", &format!("/tracker/transactions/{w}/toggle_transfer"), Some(&[]), Csrf::Header, HEADERS).await.status, 200),
                "rest" => assert_eq!(rest(&app, "POST", &format!("/api/v1/transactions/account/{w}/transfer_link"), Some(json!({"linked":link}))).await,
                                     (200, json!({"data":{"withdrawal_id":w,"deposit_id":d,"linked":link},"error":null}))),
                _ => assert!(!text(&mcp(&app, "set_transfer_link", json!({"transaction_id":w,"linked":link})).await).1),
            }
            (if link { &mut linked } else { &mut unlinked }).push((stored(&c, w), stored(&c, d)));
        }
    }
    assert_eq!(linked[0].0["linked_transaction_id"], json!(linked[0].1["id"]));
    assert_eq!(unlinked[0].0["transfer_link_rejected"], json!(1));
    for rows in [&linked, &unlinked] { assert_eq!(rows[0], rows[1]); assert_eq!(rows[0], rows[2]); }
}

/// A write while another connection holds a write transaction waits for it (the IMMEDIATE transaction), then lands: both
/// writes are there.
#[tokio::test(flavor = "current_thread")]
async fn a_write_waits_for_a_held_write_and_then_lands() {
    let (dir, c, owner, app, _b) = install();
    let id = row(&c, owner, 8, "ETH", "2", "2026-09-02 10:00:00");
    let _ = &dir;
    let other = Connection::open(c.path().unwrap()).unwrap();
    other.execute_batch("BEGIN IMMEDIATE; UPDATE account_transactions SET description='engine' WHERE id=1;").unwrap();
    let request = tokio::spawn({ let app = app.clone(); async move { rest(&app, "PATCH", &format!("/api/v1/transactions/account/{id}/price"), Some(json!({"price_usd":"3"}))).await } });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!request.is_finished(), "the API write must wait for the held transaction");
    assert_eq!(stored(&c, id)["manual_values"], json!("{}"));
    other.execute_batch("COMMIT").unwrap();
    assert_eq!(request.await.unwrap().0, 200);
    let row = stored(&c, id);
    assert_eq!((row["description"].clone(), row["manual_values"].clone()), (json!("engine"), json!("{\"price\":\"3.0\"}")));
}

/// D-API-GUARD and r3 item 2: a write the engine's guard refuses is rolled back and wakes nothing; a refusal found inside
/// the transaction stays that refusal (the guard never runs) and wakes nothing either.
#[tokio::test(flavor = "current_thread")]
async fn a_guard_refusal_and_an_inner_refusal_write_and_wake_nothing() {
    let (_dir, c, owner, app, _b) = install();
    let wake = Arc::new(tokio::sync::Notify::new());
    app.attach_engine(wake.clone());
    let id = row(&c, owner, 8, "ETH", "2", "2026-09-02 10:00:00");
    // A working bot the guard cannot read (as tests/tracker_writes.rs engine_guard_refuses_and_rolls_back_each_write).
    c.execute("INSERT INTO bots(user_id,exchange_id,type,status,settings,transient_data,created_at,updated_at) VALUES(?1,1,'Bots::DcaSingleAsset',1,'{}','{}','2026-01-01','2026-01-01')", [owner]).unwrap();
    let before = stored(&c, id);
    let path = format!("/api/v1/transactions/account/{id}/price");
    let (status, body) = rest(&app, "PATCH", &path, Some(json!({"price_usd":"3"}))).await;
    assert_eq!((status, body["error"]["code"].clone()), (409, json!("write_refused")), "{body}");
    assert_eq!(rest(&app, "PATCH", &path, Some(json!({"price_usd":"abc"}))).await.1["error"]["code"], "invalid_price");
    assert_eq!(rest(&app, "POST", &format!("/api/v1/transactions/account/{id}/transfer_link"), Some(json!({"linked":false}))).await.1["error"]["code"], "not_linked");
    let result = mcp(&app, "set_transaction_price", json!({"transaction_id":id,"price_usd":"3"})).await;
    assert_eq!(text(&result), (body["error"]["message"].as_str().unwrap(), true), "MCP says the same refusal");
    assert_eq!(stored(&c, id), before);
    assert!(wakes(&app).is_empty(), "{:?}", wakes(&app));
    assert!(tokio::time::timeout(std::time::Duration::from_millis(10), wake.notified()).await.is_err());
}

/// After a commit, and only then: a price wakes the ledger; a link the backfill and the ledger; a sync each reading key's
/// ledger and balance syncs (D-SYNC-WAKES); on both surfaces.
#[tokio::test(flavor = "current_thread")]
async fn wakes_follow_commits_on_both_surfaces() {
    let (_dir, c, owner, app, _b) = install();
    let id = row(&c, owner, 8, "ETH", "2", "2026-09-02 10:00:00");
    let w = row(&c, owner, 5, "BTC", "0.3", "2026-09-03 12:00:00");
    row(&c, owner, 4, "BTC", "0.2999", "2026-09-04 12:00:00");
    let key: i64 = c.query_row("SELECT id FROM api_keys WHERE user_id=?1", [owner], |r| r.get(0)).unwrap();
    let me = Some(owner.to_string());
    let delta = |before: usize| wakes(&app)[before..].to_vec();
    let mut seen = wakes(&app).len();
    let mut step = |expected: Vec<(&str, Option<String>)>| { let got = delta(seen); seen += got.len(); assert_eq!(got, expected.into_iter().map(|(n, s)| (n.to_string(), s)).collect::<Vec<_>>()); };
    assert_eq!(rest(&app, "PATCH", &format!("/api/v1/transactions/account/{id}/price"), Some(json!({"price_usd":"3"}))).await.0, 200);
    step(vec![("tracker_ledger", me.clone())]);
    assert_eq!(rest(&app, "PATCH", &format!("/api/v1/transactions/account/{id}/price"), Some(json!({"price_usd":"-3"}))).await.0, 422);
    step(vec![]);
    assert!(!text(&mcp(&app, "set_transfer_link", json!({"transaction_id":w,"linked":true})).await).1);
    step(vec![("portfolio_backfill", me.clone()), ("tracker_ledger", me.clone())]);
    assert!(text(&mcp(&app, "set_transfer_link", json!({"transaction_id":w,"linked":true})).await).1);
    step(vec![]);
    assert_eq!(rest(&app, "POST", "/api/v1/tracker/sync", None).await.0, 202);
    step(vec![("ledger_sync", Some(key.to_string())), ("balance_sync", Some(key.to_string()))]);
    assert!(!text(&mcp(&app, "sync_tracker", json!({})).await).1);
    step(vec![("ledger_sync", Some(key.to_string())), ("balance_sync", Some(key.to_string()))]);
    c.execute("DELETE FROM api_keys", []).unwrap();
    assert_eq!(rest(&app, "POST", "/api/v1/tracker/sync", None).await.0, 422);
    step(vec![]);
}

/// D-EXPORT-SIZE: past 4 MB the export is refused on both surfaces (2.x builds any size).
#[tokio::test(flavor = "current_thread")]
async fn an_export_past_four_megabytes_is_refused() {
    let (_dir, c, owner, app, _b) = install();
    for i in 0..3 {
        let id = row(&c, owner, 4, "BTC", "1", &format!("2026-09-0{} 12:00:00", i + 1));
        c.execute("UPDATE account_transactions SET description=?1 WHERE id=?2", ("x".repeat(1_500_000), id)).unwrap();
    }
    assert_eq!(rest(&app, "GET", "/api/v1/transactions/export", None).await,
               (422, json!({"data":null,"error":{"code":"export_too_large","message":api::EXPORT_TOO_LARGE}})));
    assert_eq!(text(&mcp(&app, "export_transactions_csv", json!({})).await), (api::EXPORT_TOO_LARGE, true));
    c.execute("UPDATE account_transactions SET description='small'", []).unwrap();
    assert_eq!(rest(&app, "GET", "/api/v1/transactions/export?from_date=2026-09-02", None).await.0, 200);
}

/// #1110: a truncated export never ends inside a second: the second the row limit cuts is left out whole.
#[tokio::test(flavor = "current_thread")]
async fn a_truncated_export_leaves_the_cut_second_out_whole() {
    let (_dir, c, owner, app, _b) = install();
    let tx = c.unchecked_transaction().unwrap();
    let start = chrono::NaiveDate::from_ymd_opt(2026, 9, 1).unwrap().and_hms_opt(0, 0, 0).unwrap();
    for i in 0..(api::MAX_ROWS - 1) { row(&tx, owner, 4, "BTC", "1", &(start + chrono::Duration::seconds(i + 10)).format("%Y-%m-%d %H:%M:%S").to_string()); }
    for _ in 0..2 { row(&tx, owner, 4, "ETH", "1", "2026-09-01 00:00:05"); }
    tx.commit().unwrap();
    let answer = mcp(&app, "export_transactions_csv", json!({})).await;
    let (text, failed) = text(&answer);
    assert!(!failed);
    assert!(!text.contains("ETH"), "the cut second is left out whole");
    assert!(text.contains(&format!("Showing first {} of {}", api::MAX_ROWS - 1, api::MAX_ROWS + 1)), "{}", &text[text.len().saturating_sub(200)..]);
}

/// D-MCP-LIST-TEXT: the list's text passes read_limits (64 KB), as every MCP read's.
#[tokio::test(flavor = "current_thread")]
async fn the_mcp_list_is_bounded_at_64_kilobytes() {
    let (_dir, c, owner, app, _b) = install();
    let id = row(&c, owner, 4, "B", "1", "2026-09-02 10:00:00");
    let length = |result: Value| text(&result).0.len();
    let one = length(mcp(&app, "list_account_transactions", json!({})).await);
    let fits = 65_536 - one + 1;
    c.execute("UPDATE account_transactions SET base_currency=?1 WHERE id=?2", ("B".repeat(fits), id)).unwrap();
    let at_limit = mcp(&app, "list_account_transactions", json!({})).await;
    assert_eq!(text(&at_limit).0.len(), 65_536);
    c.execute("UPDATE account_transactions SET base_currency=?1 WHERE id=?2", ("B".repeat(fits + 1), id)).unwrap();
    assert_eq!(text(&mcp(&app, "list_account_transactions", json!({})).await), ("Read unavailable: response exceeds 65536 bytes", false));
}

async fn patch(app: &App, b: &mut Browser, id: i64, value: &str) -> web::Answer {
    b.send(app, "PATCH", &format!("/tracker/transactions/{id}/price"), Some(&[("price", value)]), Csrf::Header, HEADERS).await
}

/// D-PRICE-WAITING: a row whose own daily price can still come (its UTC day is not over, and its key has been priced
/// before) shows "Waiting…" with the box disabled and refuses a stated price on every surface, changing nothing. Once
/// the day is over, or when waiting could never end, the box is open as before.
#[tokio::test(flavor = "current_thread")]
async fn a_row_waits_for_its_days_price_until_the_utc_day_is_over() {
    let (_dir, c, owner, app, mut b, clock) = install_clocked();
    c.execute("UPDATE users SET display_currency='USD', time_zone='Europe/Warsaw'", []).unwrap();
    // Delisted coins: a coin's price is stored by the coin (fixtures/coin_prices_mirror.sql copies these by identity).
    c.execute("INSERT INTO assets(category,external_id,symbol,name,created_at,updated_at) VALUES ('Cryptocurrency','ethereum','ETH','Ethereum','2026-01-01','2026-01-01')", []).unwrap();
    c.execute_batch(include_str!("fixtures/coin_prices_mirror.sql")).unwrap();
    let venue: String = c.query_row("SELECT type FROM exchanges WHERE id=?1", [exchange(&c)], |r| r.get(0)).unwrap();
    let key = |c: &Connection, base: &str| deltabadger::tracker::prices::row_price_key(c, owner, exchange(c), &venue, base, None, chrono::NaiveDate::from_ymd_opt(2026, 9, 10).unwrap()).unwrap().unwrap();
    let price = |c: &Connection, asset: &str, currency: &str, date: &str, value: &str| { c.execute("INSERT INTO historical_prices(asset,currency,date,price) VALUES (?1,?2,?3,?4)", (asset, currency, date, value)).unwrap(); };
    let eth = key(&c, "ETH");
    price(&c, &eth, "USD", "2026-09-01", "2500");

    // Today and a future day wait; every surface refuses, nothing changes, nothing wakes.
    for at in ["2026-09-10 00:00:00", "2026-09-12 10:00:00"] {
        let id = row(&c, owner, 10, "ETH", "0.01", at);
        let (before, woken) = (stored(&c, id), wakes(&app));
        let answer = patch(&app, &mut b, id, "5").await;
        assert_eq!(answer.status, 422, "{at}: {}", answer.body);
        let (status, body) = rest(&app, "PATCH", &format!("/api/v1/transactions/account/{id}/price"), Some(json!({"price_usd":"5"}))).await;
        assert_eq!((status, body["error"]["code"].clone()), (409, json!("price_pending")), "{body}");
        assert_eq!(text(&mcp(&app, "set_transaction_price", json!({"transaction_id":id,"price_usd":"5"})).await), (body["error"]["message"].as_str().unwrap(), true));
        assert_eq!(stored(&c, id), before);
        assert_eq!(wakes(&app), woken);
        // Clearing is always allowed, and a cleared stated price goes back to waiting.
        c.execute("UPDATE account_transactions SET manual_values='{\"price\":\"0\"}' WHERE id=?1", [id]).unwrap();
        let answer = patch(&app, &mut b, id, "").await;
        assert_eq!(answer.status, 200, "{}", answer.body);
        assert!(answer.body.contains("tracker-row__price--waiting") && answer.body.contains(" disabled placeholder=\"Waiting…\"") && answer.body.contains("Waiting for the end-of-day price."), "{}", answer.body);
        assert!(!answer.body.contains("could not price"), "{}", answer.body);
        assert_eq!(rest(&app, "PATCH", &format!("/api/v1/transactions/account/{id}/price"), Some(json!({"price_usd":null}))).await.0, 200);
        let cleared = mcp(&app, "set_transaction_price", json!({"transaction_id":id,"price_usd":""})).await;
        assert!(!text(&cleared).1, "{cleared}");
    }

    // Open as before: yesterday's row, a zero amount, a key never priced, only zero or non-USD history, a stated price.
    let yesterday = row(&c, owner, 10, "ETH", "0.01", "2026-09-09 23:59:59");
    let zero = row(&c, owner, 10, "ETH", "0", "2026-09-10 10:00:00");
    let unknown = row(&c, owner, 10, "ZZQX", "1", "2026-09-10 10:00:00");
    let zeroed = row(&c, owner, 10, "ZZQY", "1", "2026-09-10 10:00:00");
    price(&c, &key(&c, "ZZQY"), "USD", "2026-09-01", "0");
    let euro = row(&c, owner, 10, "ZZQZ", "1", "2026-09-10 10:00:00");
    price(&c, &key(&c, "ZZQZ"), "EUR", "2026-09-01", "3");
    for id in [yesterday, zero, unknown, zeroed, euro] {
        let answer = patch(&app, &mut b, id, "5").await;
        assert_eq!(answer.status, 200, "{id}: {}", answer.body);
        assert!(!answer.body.contains("--waiting"), "{}", answer.body);
    }
    let stated = row(&c, owner, 10, "ETH", "0.01", "2026-09-10 10:00:00");
    c.execute("UPDATE account_transactions SET manual_values='{\"price\":\"7\"}' WHERE id=?1", [stated]).unwrap();
    // D-KNOWN-PRICE-READ-ONLY: a price typed over a waiting row (before this build) waits too: it shows, can be cleared, and
    // is not restated.
    let (status, body) = rest(&app, "PATCH", &format!("/api/v1/transactions/account/{stated}/price"), Some(json!({"price_usd":"0"}))).await;
    assert_eq!((status, body["error"]["code"].clone()), (409, json!("price_pending")), "{body}");

    // A price we have for today is shown, never hidden behind waiting.
    let priced = row(&c, owner, 10, "ETH", "0.01", "2026-09-10 11:00:00");
    price(&c, &eth, "USD", "2026-09-10", "2600");
    let answer = patch(&app, &mut b, priced, "").await;
    assert!(answer.body.contains("tracker-row__price--ours") && answer.body.contains("<small>$</small>2,600.00</span>") && !answer.body.contains("name=\"price\" id=\"price\""), "{}", answer.body);
    c.execute_batch("DELETE FROM historical_prices WHERE date='2026-09-10'; DELETE FROM asset_prices WHERE date='2026-09-10'").unwrap();

    // The UTC midnight decides, not the owner's zone (Warsaw is already on the 11th at 22:00Z).
    let edge = row(&c, owner, 10, "ETH", "0.01", "2026-09-10 23:00:00");
    clock.set(web::at("2026-09-10T23:59:59Z"));
    assert_eq!(patch(&app, &mut b, edge, "5").await.status, 422);
    clock.set(web::at("2026-09-11T00:00:00Z"));
    let answer = patch(&app, &mut b, edge, "5").await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert!(answer.body.contains("tracker-row__price--stated"), "{}", answer.body);
}

fn fill(c: &Connection, user: i64, kind: i64, base: &str, amount: &str, (quote, paid): (&str, &str), at: &str) -> i64 {
    let id = row(c, user, kind, base, amount, at);
    c.execute("UPDATE account_transactions SET quote_currency=?1, quote_amount=?2 WHERE id=?3", (quote, paid, id)).unwrap();
    id
}
fn cfee(c: &Connection, user: i64, base: &str, amount: &str, at: &str) -> i64 {
    let id = row(c, user, 10, base, amount, at);
    c.execute("UPDATE account_transactions SET raw_data='{\"activity_type\":\"CFEE\"}' WHERE id=?1", [id]).unwrap();
    id
}
fn fill_price(c: &Connection, owner: i64, id: i64) -> Option<(String, String)> {
    let all = deltabadger::tracker::rows::load_all(c, owner).unwrap();
    let mine = all.iter().find(|r| r.id == id).unwrap().cfee.fill_price.clone();
    // The page reads the same rows on its own.
    assert_eq!(deltabadger::tracker::rows::cfee_price(c, owner, id).unwrap(), mine);
    mine.map(|(p, u)| (p.to_s_f(), u))
}

/// D-TAX-CFEE-PREVIOUS-DAY: an Alpaca CFEE dated D is priced at its coin's fills on the UTC day before (buys, else
/// sales), Σquote / Σbase, when all are quoted in one cash currency (a stablecoin reads as dollars); no price otherwise.
#[test]
fn a_cfee_is_priced_at_the_fills_of_the_day_before() {
    let (_dir, c, owner, _app, _b) = install();
    let at = |day: u32, time: &str| format!("2026-09-{day:02} {time}");
    // One buy.
    fill(&c, owner, 0, "BTC", "0.5", ("USD", "30000"), &at(1, "10:00:00"));
    let one = cfee(&c, owner, "BTC", "0.001", &at(2, "00:00:00"));
    assert_eq!(fill_price(&c, owner, one), Some(("60000.0".into(), "USD".into())));
    // Buys at two prices, a sale beside them, a stablecoin quote: the buys only, by amount.
    fill(&c, owner, 0, "ETH", "1", ("USD", "2000"), &at(3, "00:00:00"));
    fill(&c, owner, 0, "ETH", "3", ("USDC", "6600"), &at(3, "23:59:59"));
    fill(&c, owner, 1, "ETH", "1", ("USD", "9999"), &at(3, "12:00:00"));
    let buys = cfee(&c, owner, "ETH", "0.01", &at(4, "00:00:00"));
    assert_eq!(fill_price(&c, owner, buys), Some(("2150.0".into(), "USD".into())));
    // Only sales.
    fill(&c, owner, 1, "SOL", "2", ("USD", "300"), &at(5, "08:00:00"));
    let sold = cfee(&c, owner, "SOL", "0.1", &at(6, "00:00:00"));
    assert_eq!(fill_price(&c, owner, sold), Some(("150.0".into(), "USD".into())));
    // A fill on the fee's own day, or two days before, is not its fill.
    fill(&c, owner, 0, "AVAX", "1", ("USD", "20"), &at(8, "00:00:00"));
    fill(&c, owner, 0, "AVAX", "1", ("USD", "20"), &at(6, "23:59:59"));
    let none = cfee(&c, owner, "AVAX", "0.1", &at(8, "00:00:00"));
    assert_eq!(fill_price(&c, owner, none), None);
    // Two cash currencies, or a buy quoted in a coin (buys first: the dollar sale beside it is not taken).
    fill(&c, owner, 0, "DOT", "1", ("USD", "5"), &at(9, "10:00:00"));
    fill(&c, owner, 0, "DOT", "1", ("EUR", "5"), &at(9, "11:00:00"));
    let mixed = cfee(&c, owner, "DOT", "0.01", &at(10, "00:00:00"));
    assert_eq!(fill_price(&c, owner, mixed), None);
    fill(&c, owner, 0, "LINK", "1", ("BTC", "0.0002"), &at(11, "10:00:00"));
    fill(&c, owner, 1, "LINK", "1", ("USD", "12"), &at(11, "11:00:00"));
    let coin = cfee(&c, owner, "LINK", "0.01", &at(12, "00:00:00"));
    assert_eq!(fill_price(&c, owner, coin), None);
    // A fee row that is not a CFEE has none.
    fill(&c, owner, 0, "ADA", "10", ("USD", "5"), &at(13, "10:00:00"));
    let plain = row(&c, owner, 10, "ADA", "1", &at(14, "00:00:00"));
    assert_eq!(fill_price(&c, owner, plain), None);
}

/// The walk values a priced CFEE at its fills' price, with no daily price fetched for it (NoFetch fails on any request),
/// and keeps today's lookup for one with no fills.
#[test]
fn the_walk_values_a_cfee_at_its_fills_price_without_fetching() {
    use deltabadger::tracker::{fx::FxTable, prices::{NoFetch, PriceService, Reference}, rows, walk};
    let (_dir, c, owner, _app, _b) = install();
    fill(&c, owner, 0, "BTC", "0.5", ("USD", "30000"), "2026-09-01 10:00:00");
    fill(&c, owner, 0, "BTC", "0.5", ("USD", "31000"), "2026-09-01 20:00:00");
    let fee = cfee(&c, owner, "BTC", "0.001", "2026-09-02 00:00:00");
    let stored = rows::load(&c, owner).unwrap();
    let deposits = stored.iter().map(|r| (r.id, r.amount.clone())).collect();
    let (reference, table) = (Reference::default(), FxTable::default());
    let mut none = NoFetch;
    let mut ps = PriceService::new(&reference, &table, chrono::NaiveDate::from_ymd_opt(2026, 9, 20).unwrap(), &mut none);
    let w = walk::walk_rows(&stored, &deposits, &mut ps).unwrap();
    let uid = stored.iter().position(|r| r.id == fee).unwrap();
    let r = w.rows.iter().find(|r| r.uid == uid).unwrap();
    assert_eq!((r.fiat_value.to_s_f(), r.price_missing), ("61.0".to_string(), false));
    assert!(ps.warnings.is_empty(), "{:?}", ps.warnings);
}

/// A timed CFEE booked at 00:00 of its charge's day.
fn timed_cfee(c: &Connection, user: i64, base: &str, symbol: &str, amount: &str, price: &str, created: &str) -> i64 {
    let id = row(c, user, 10, base, amount, &format!("{} 00:00:00", &created[..10]));
    let raw = serde_json::json!({ "activity_type": "CFEE", "created_at": created, "symbol": symbol, "price": price }).to_string();
    c.execute("UPDATE account_transactions SET raw_data=?1 WHERE id=?2", (raw, id)).unwrap();
    id
}

/// D-TAX-CFEE-MATCHED-FILL: a timed CFEE is not read through the day before: beside a buy of another price that day, the
/// walk values it, and the row shows it, at Alpaca's own price, with nothing fetched; a coin-quoted pair's price is not
/// dollars (neither side reads it).
#[tokio::test(flavor = "current_thread")]
async fn a_timed_cfee_is_worth_alpacas_price_on_both_sides() {
    use deltabadger::tracker::{fx::FxTable, prices::{NoFetch, PriceService, Reference}, rows, walk};
    let (_dir, c, owner, app, mut b, _clock) = install_clocked();
    c.execute("UPDATE users SET display_currency='USD'", []).unwrap();
    fill(&c, owner, 0, "BTC", "0.5", ("USD", "30000"), "2026-09-09 10:00:00");
    let fee = timed_cfee(&c, owner, "BTC", "BTCUSD", "0.001", "61000", "2026-09-10T08:00:00Z");
    let all = rows::load_all(&c, owner).unwrap();
    let mine = all.iter().find(|r| r.id == fee).unwrap();
    assert_eq!((mine.cfee.fill, mine.cfee.fill_price.clone(), mine.cfee.raw_price.as_ref().map(|p| p.to_s_f())), (None, None, Some("61000.0".to_string())));
    assert_eq!(rows::cfee_price(&c, owner, fee).unwrap(), None);
    let stored = rows::walk_rows(&all).unwrap();
    let deposits = stored.iter().map(|r| (r.id, r.amount.clone())).collect();
    // A reference that names BTC's coin, and no stored close: any daily price asked for the fee would be fetched (and
    // NoFetch fails the walk).
    let mut reference = Reference::load(&c, &deltabadger::tracker::prices::Venue::alpaca(&c).unwrap(), &deltabadger::tracker::prices::symbols(&stored)).unwrap();
    reference.record_coins(&c, owner).unwrap();
    assert!(deltabadger::tracker::prices::coin_id(&reference, "BTC", None, chrono::NaiveDate::from_ymd_opt(2026, 9, 10)).is_some(), "BTC resolves");
    let table = FxTable::default();
    let mut none = NoFetch;
    let mut ps = PriceService::new(&reference, &table, chrono::NaiveDate::from_ymd_opt(2026, 9, 20).unwrap(), &mut none);
    let w = walk::walk_rows(&stored, &deposits, &mut ps).unwrap();
    let uid = stored.iter().position(|r| r.id == fee).unwrap();
    assert_eq!(w.rows.iter().find(|r| r.uid == uid).unwrap().fiat_value.to_s_f(), "61.0");
    let answer = patch(&app, &mut b, fee, "").await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert!(answer.body.contains("tracker-row__price--fills") && answer.body.contains("<small>$</small>61,000.00</span>") && !answer.body.contains("name=\"price\" id=\"price\""), "{}", answer.body);
    assert!(answer.body.contains("<td class=\"tracker-row__value\">61.00</td>"), "{}", answer.body);
    let coin = timed_cfee(&c, owner, "ETH", "ETHBTC", "0.01", "0.03", "2026-09-10T08:00:00Z");
    assert_eq!(rows::load_all(&c, owner).unwrap().iter().find(|r| r.id == coin).unwrap().cfee.raw_price, None);
    let answer = patch(&app, &mut b, coin, "").await;
    assert!(!answer.body.contains("--fills"), "{}", answer.body);
}

/// Codex r2-6: a fee charged on 27 May 2022 (Terra's LUNA) and booked Monday 30 May (Terra 2's) has no price of its own:
/// its value is unknown, in the walk (missing, warned) and on its row, never Terra 2's close of the booking day.
#[tokio::test(flavor = "current_thread")]
async fn a_timed_fee_charged_as_another_coin_has_no_known_value() {
    use deltabadger::tracker::{fx::FxTable, prices::{self, NoFetch, PriceService, Reference}, rows, walk};
    let (_dir, c, owner, app, mut b, _clock) = install_clocked();
    c.execute("UPDATE users SET display_currency='USD'", []).unwrap();
    c.execute_batch("INSERT INTO assets (external_id, symbol, name, category, market_cap_rank, created_at, updated_at) VALUES ('terra-luna-2', 'LUNA', 'Terra', 'Cryptocurrency', 300, 'now', 'now');
                     INSERT INTO historical_prices (asset, currency, date, price) VALUES ('LUNA', 'USD', '2022-05-27', 80), ('LUNA', 'USD', '2022-05-30', 5);").unwrap();
    // Bought before (no opening to price), its own quote valuing it.
    fill(&c, owner, 0, "LUNA", "10", ("USD", "800"), "2022-05-27 10:00:00");
    let fee = row(&c, owner, 10, "LUNA", "2", "2022-05-30 00:00:00");
    let raw = serde_json::json!({ "activity_type": "CFEE", "created_at": "2022-05-27T12:00:05Z", "symbol": "LUNAUSD", "price": null }).to_string();
    c.execute("UPDATE account_transactions SET raw_data=?1 WHERE id=?2", (raw, fee)).unwrap();
    let stored = rows::walk_rows(&rows::load_all(&c, owner).unwrap()).unwrap();
    let deposits = stored.iter().map(|r| (r.id, r.amount.clone())).collect();
    let mut reference = Reference::load(&c, &prices::Venue::alpaca(&c).unwrap(), &prices::symbols(&stored)).unwrap();
    reference.record_coins(&c, owner).unwrap();
    let table = FxTable::default();
    let mut none = NoFetch;
    let mut ps = PriceService::new(&reference, &table, chrono::NaiveDate::from_ymd_opt(2022, 6, 10).unwrap(), &mut none);
    let w = walk::walk_rows(&stored, &deposits, &mut ps).unwrap();
    let uid = stored.iter().position(|r| r.id == fee).unwrap();
    let r = w.rows.iter().find(|r| r.uid == uid).unwrap();
    assert_eq!((r.fiat_value.to_s_f(), r.price_missing), ("0.0".to_string(), true));
    let answer = patch(&app, &mut b, fee, "").await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert!(answer.body.contains("tracker-row__price--none") && !answer.body.contains("placeholder=\"5"), "{}", answer.body);
}

/// The tracker row shows a priced CFEE's price as ours is shown, with its own explanation; a stated price still wins;
/// with no fills it is the daily close, or waiting, as before.
#[tokio::test(flavor = "current_thread")]
async fn a_cfee_row_shows_its_fills_price() {
    let (_dir, c, owner, app, mut b, _clock) = install_clocked();
    c.execute("UPDATE users SET display_currency='USD'", []).unwrap();
    fill(&c, owner, 0, "BTC", "0.5", ("USD", "30000"), "2026-09-09 10:00:00");
    // Charged today, before today's close exists: priced at once, not waiting.
    let fee = cfee(&c, owner, "BTC", "0.001", "2026-09-10 00:00:00");
    let answer = patch(&app, &mut b, fee, "").await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert!(answer.body.contains("tracker-row__price--fills") && answer.body.contains("<span class=\"tracker-row__price__known\" title=\"The price of the trades this fee was charged on.\"><small>$</small>60,000.00</span>"), "{}", answer.body);
    assert!(answer.body.contains("<td class=\"tracker-row__value\">60.00</td>"), "{}", answer.body);
    // D-KNOWN-PRICE-READ-ONLY: its fills' price is not typed over.
    assert_eq!(patch(&app, &mut b, fee, "55000").await.status, 422);
    // No fills the day before: today's own behaviour.
    let alone = cfee(&c, owner, "ETH", "0.01", "2026-09-10 00:00:00");
    let answer = patch(&app, &mut b, alone, "").await;
    assert!(!answer.body.contains("--fills"), "{}", answer.body);
}

/// D-KNOWN-PRICE-READ-ONLY: a price the app has (cash, a fee's fills, our daily close) is read-only. The row shows it, every
/// digit, with no box; the web refuses a typed one (422), REST answers 409 `price_known`, MCP an error with the same text;
/// nothing changes and nothing wakes. Clearing stays a write. A row with no price of ours (none, or a zero amount) takes a
/// typed price as before; a venue-priced one, even at a zero amount, is still `venue_valued`. A price typed over a known
/// or awaited one before this build still counts: it shows read-only with a Clear button that brings back the app's.
#[tokio::test(flavor = "current_thread")]
async fn a_known_price_is_read_only_on_every_surface() {
    let (_dir, c, owner, app, mut b, _clock) = install_clocked();
    c.execute("UPDATE users SET display_currency='USD'", []).unwrap();
    c.execute("INSERT INTO assets(category,external_id,symbol,name,created_at,updated_at) VALUES ('Cryptocurrency','ethereum','ETH','Ethereum','2026-01-01','2026-01-01')", []).unwrap();
    c.execute_batch(include_str!("fixtures/coin_prices_mirror.sql")).unwrap();
    let venue: String = c.query_row("SELECT type FROM exchanges WHERE id=?1", [exchange(&c)], |r| r.get(0)).unwrap();
    let eth = deltabadger::tracker::prices::row_price_key(&c, owner, exchange(&c), &venue, "ETH", None, chrono::NaiveDate::from_ymd_opt(2026, 9, 2).unwrap()).unwrap().unwrap();
    for (date, value) in [("2026-09-02", "0.004"), ("2026-09-03", "2500"), ("2026-09-01", "2400"), ("2026-09-04", "0.0000000012")] {
        c.execute("INSERT INTO historical_prices(asset,currency,date,price) VALUES (?1,'USD',?2,?3)", (&eth, date, value)).unwrap();
    }
    let ours = row(&c, owner, 8, "ETH", "2", "2026-09-02 10:00:00");
    fill(&c, owner, 0, "BTC", "0.5", ("USD", "30000"), "2026-09-09 10:00:00");
    let fills = cfee(&c, owner, "BTC", "0.001", "2026-09-10 00:00:00");
    let cash = row(&c, owner, 4, "USD", "100", "2026-09-02 10:00:00");
    let refusal = "This row already has a price; only a missing price can be typed.";

    // Shown read-only at full precision (a cash formatter would write $0.00), with its source's tooltip.
    let answer = patch(&app, &mut b, ours, "").await;
    assert!(answer.body.contains("<span class=\"tracker-row__price__known\" title=\"Our own price for that day.\"><small>$</small>0.004</span>"), "{}", answer.body);
    assert!(!answer.body.contains("name=\"price\" id=\"price\""), "{}", answer.body);
    // Too small for 8 places: every digit, never a 0.
    let tiny = row(&c, owner, 8, "ETH", "2", "2026-09-04 10:00:00");
    let answer = patch(&app, &mut b, tiny, "").await;
    assert!(answer.body.contains("<small>$</small>0.0000000012</span>"), "{}", answer.body);
    for id in [ours, fills, cash] {
        let before = (stored(&c, id), wakes(&app));
        assert_eq!(patch(&app, &mut b, id, "5").await.status, 422, "{id}");
        let (status, body) = rest(&app, "PATCH", &format!("/api/v1/transactions/account/{id}/price"), Some(json!({"price_usd":"5"}))).await;
        assert_eq!((status, body["error"]["code"].clone(), body["error"]["message"].clone()), (409, json!("price_known"), json!(refusal)), "{body}");
        assert_eq!(text(&mcp(&app, "set_transaction_price", json!({"transaction_id":id,"price_usd":"5"})).await), (refusal, true));
        assert_eq!((stored(&c, id), wakes(&app)), before, "{id}: nothing changes");
        // Clearing (there is nothing to clear) is a write on every surface.
        assert_eq!(patch(&app, &mut b, id, "").await.status, 200, "{id}");
        assert_eq!(rest(&app, "PATCH", &format!("/api/v1/transactions/account/{id}/price"), Some(json!({"price_usd":""}))).await.0, 200, "{id}");
        assert!(!text(&mcp(&app, "set_transaction_price", json!({"transaction_id":id,"price_usd":""})).await).1, "{id}");
    }

    // Open as before: no price of ours, or a zero amount with no venue price.
    let unknown = row(&c, owner, 8, "ZZQX", "1", "2026-09-02 10:00:00");
    let zero = row(&c, owner, 8, "ETH", "0", "2026-09-02 10:00:00");
    for id in [unknown, zero] {
        assert_eq!(rest(&app, "PATCH", &format!("/api/v1/transactions/account/{id}/price"), Some(json!({"price_usd":"3"}))).await.0, 200, "{id}");
        assert!(!text(&mcp(&app, "set_transaction_price", json!({"transaction_id":id,"price_usd":"4"})).await).1, "{id}");
        let answer = patch(&app, &mut b, id, "5").await;
        assert_eq!(answer.status, 200, "{id}: {}", answer.body);
        assert_eq!(stored(&c, id)["manual_values"], json!("{\"price\":\"5.0\"}"));
    }
    assert!(patch(&app, &mut b, unknown, "").await.body.contains(" placeholder=\"—\" title=\"We could not price this one."));
    let answer = patch(&app, &mut b, unknown, "6").await;
    assert!(answer.body.contains("tracker-row__price--stated") && answer.body.contains(" value=\"6.0\"") && answer.body.contains("Your own price. We have none for that day."), "{}", answer.body);
    // A venue-priced row, even at a zero amount, is the venue's: its typed price stays ignored and none is taken.
    let quoted = fill(&c, owner, 0, "ETH", "0", ("USD", "12"), "2026-09-03 10:00:00");
    c.execute("UPDATE account_transactions SET manual_values='{\"price\":\"17\"}' WHERE id=?1", [quoted]).unwrap();
    let (status, body) = rest(&app, "PATCH", &format!("/api/v1/transactions/account/{quoted}/price"), Some(json!({"price_usd":"5"}))).await;
    assert_eq!((status, body["error"]["code"].clone()), (409, json!("venue_valued")), "{body}");
    let held = fill(&c, owner, 0, "ETH", "1", ("USD", "12"), "2026-09-03 10:00:00");
    c.execute("UPDATE account_transactions SET manual_values='{\"price\":\"17\"}' WHERE id=?1", [held]).unwrap();
    let cell = page_cell(&app, &mut b, held).await;
    assert!(cell.contains("tracker-row__price--exchange") && cell.contains("12.00 <small>USD</small>") && !cell.contains("17"), "{cell}");
    assert_eq!(stored(&c, held)["manual_values"], json!("{\"price\":\"17\"}"), "seen while still stored");
    // At a zero amount the venue's row has no unit price: read-only, no box to type into.
    let cell = page_cell(&app, &mut b, quoted).await;
    assert!(cell.contains("tracker-row__price--trade") && cell.contains("title=\"Priced by the trade it belongs to.\"") && !cell.contains("name=\"price\""), "{cell}");
    let cell = page_cell(&app, &mut b, zero).await;
    assert!(cell.contains("tracker-row__price--none") && cell.contains("name=\"price\" id=\"price\""), "an unquoted zero amount keeps its box: {cell}");

    // A price typed before this build over a fills, ours or waiting row: shown, not replaced, cleared by its button.
    let waiting = row(&c, owner, 10, "ETH", "0.01", "2026-09-10 10:00:00");
    let form = regex::Regex::new(r#"<form class="tracker-row__price__clear" action="([^"]+)" accept-charset="UTF-8" method="post">((?:<input type="hidden" name="[^"]+" value="[^"]*" />)+)<button type="submit" class="rbutton rbutton--small">Clear</button></form>"#).unwrap();
    let hidden = regex::Regex::new(r#"<input type="hidden" name="([^"]+)" value="([^"]*)" />"#).unwrap();
    for (id, back) in [(ours, "ours"), (fills, "fills"), (waiting, "waiting")] {
        c.execute("UPDATE account_transactions SET manual_values='{\"price\":\"7\"}' WHERE id=?1", [id]).unwrap();
        let (status, body) = rest(&app, "PATCH", &format!("/api/v1/transactions/account/{id}/price"), Some(json!({"price_usd":"8"}))).await;
        assert_eq!((status, body["error"]["code"].clone()), (409, json!(if back == "waiting" { "price_pending" } else { "price_known" })), "{back}: {body}");
        assert_eq!(patch(&app, &mut b, id, "8").await.status, 422, "{back}");
        let cell = page_cell(&app, &mut b, id).await;
        assert!(cell.contains("tracker-row__price--stated") && cell.contains("<span class=\"tracker-row__price__known\" title=\"You typed this price. Clear it to use ours.\"><small>$</small>7.0</span>"), "{back}: {cell}");
        assert!(!cell.contains("name=\"price\" id=\"price\""), "{back}: {cell}");
        // The rendered form as a browser submits it: a POST of its own fields (the method override, its token, the blank price).
        let found = form.captures(&cell).unwrap_or_else(|| panic!("{back}: no Clear form: {cell}"));
        let fields: Vec<(String, String)> = hidden.captures_iter(&found[2]).map(|m| (m[1].to_string(), m[2].to_string())).collect();
        assert_eq!(fields.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["_method", "authenticity_token", "currency", "price"], "{back}");
        let fields: Vec<(&str, &str)> = fields.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
        let answer = b.send(&app, "POST", &found[1], Some(&fields), Csrf::None, HEADERS).await;
        assert_eq!(answer.status, 200, "{back}");
        assert!(answer.body.contains(&format!("tracker-row__price--{back}")) && !answer.body.contains("tracker-row__price__clear"), "{back}: {}", answer.body);
        assert_eq!(stored(&c, id)["manual_values"], json!("{}"), "{back}");
    }
}

/// The row's cell on the transactions page, as it is drawn.
async fn page_cell(app: &App, b: &mut Browser, id: i64) -> String {
    let page = b.send(app, "GET", "/tracker?tab=transactions", None, Csrf::None, &[]).await.body;
    page.split(&format!("id=\"account_transaction_{id}\"")).nth(1).unwrap_or_else(|| panic!("row {id} not on the page")).split("</tr>").next().unwrap().to_string()
}

/// D-KNOWN-PRICE-READ-ONLY, the walk's other prices: a CFEE's fills in another unit than dollars, a coin leg valued by the
/// cash of its group (three legs: no counterpart), and a stablecoin's price typed before this build (the walk counts it).
/// Each is read-only on the page and refused on every writer; the typed stablecoin price shows as it counts, clearable.
#[tokio::test(flavor = "current_thread")]
async fn the_walks_other_prices_are_read_only_too() {
    let (_dir, c, owner, app, mut b, _clock) = install_clocked();
    c.execute("UPDATE users SET display_currency='USD'", []).unwrap();
    let refused = |code: &'static str| move |(status, body): (u16, Value)| assert_eq!((status, body["error"]["code"].clone()), (409, json!(code)), "{body}");
    // EUR fills: no rate, their own unit; with a rate, in dollars.
    fill(&c, owner, 0, "BTC", "0.5", ("EUR", "27000"), "2026-09-09 10:00:00");
    let fee = cfee(&c, owner, "BTC", "0.001", "2026-09-10 00:00:00");
    assert_eq!(fill_price(&c, owner, fee), Some(("54000.0".into(), "EUR".into())));
    let cell = page_cell(&app, &mut b, fee).await;
    assert!(cell.contains("tracker-row__price--fills") && cell.contains("54,000.00 <small>EUR</small>") && !cell.contains("name=\"price\""), "{cell}");
    c.execute("INSERT INTO fx_rates(currency,date,rate) VALUES ('USD','2026-09-09','1.1')", []).unwrap();
    let cell = page_cell(&app, &mut b, fee).await;
    assert!(cell.contains("<small>$</small>59,400.00</span>"), "{cell}");
    // A buy paid with two dollar outflows of its group.
    let buy = row(&c, owner, 0, "BTC", "0.1", "2026-09-05 10:00:00");
    let paid = [row(&c, owner, 1, "USD", "3000", "2026-09-05 10:00:00"), row(&c, owner, 1, "USD", "1000", "2026-09-05 10:00:00")];
    for id in [buy, paid[0], paid[1]] { c.execute("UPDATE account_transactions SET group_id='g3' WHERE id=?1", [id]).unwrap(); }
    c.execute("UPDATE account_transactions SET manual_values='{\"price\":\"17\"}' WHERE id=?1", [buy]).unwrap();
    let cell = page_cell(&app, &mut b, buy).await;
    assert!(cell.contains("tracker-row__price--trade") && cell.contains("title=\"Priced by the trade it belongs to.\"") && !cell.contains("name=\"price\"") && !cell.contains("17"), "the walk reads the cash, not 17: {cell}");
    // A stablecoin's typed price counts in the walk: shown, clearable; USD's never counted and shows as cash.
    let usdc = row(&c, owner, 8, "USDC", "10", "2026-09-05 10:00:00");
    c.execute("UPDATE account_transactions SET manual_values='{\"price\":\"2\"}' WHERE id=?1", [usdc]).unwrap();
    let cell = page_cell(&app, &mut b, usdc).await;
    assert!(cell.contains("tracker-row__price--stated") && cell.contains("<small>$</small>2.0</span>") && cell.contains("tracker-row__price__clear") && cell.contains("<td class=\"tracker-row__value\">20.00</td>"), "{cell}");
    let before = [fee, buy, usdc].map(|id| stored(&c, id));
    for id in [fee, buy, usdc] {
        assert_eq!(patch(&app, &mut b, id, "5").await.status, 422, "{id}");
        refused("price_known")(rest(&app, "PATCH", &format!("/api/v1/transactions/account/{id}/price"), Some(json!({"price_usd":"5"}))).await);
        assert!(text(&mcp(&app, "set_transaction_price", json!({"transaction_id":id,"price_usd":"5"})).await).1, "{id}");
    }
    assert_eq!([fee, buy, usdc].map(|id| stored(&c, id)), before);
    let answer = patch(&app, &mut b, usdc, "").await;
    assert!(answer.body.contains("tracker-row__price--cash") && answer.body.contains("<td class=\"tracker-row__value\">10.00</td>"), "{}", answer.body);
}

/// A history the walk cannot read leaves which coin a row is unknown: no price is typed (`price_unresolved`), clearing is.
#[tokio::test(flavor = "current_thread")]
async fn an_unreadable_history_refuses_a_typed_price() {
    let (_dir, c, owner, app, mut b, _clock) = install_clocked();
    let id = row(&c, owner, 8, "ZZQX", "1", "2026-09-02 10:00:00");
    c.execute("UPDATE account_transactions SET manual_values='{\"price\":\"3\"}' WHERE id=?1", [id]).unwrap();
    assert!(deltabadger::web::tracker::row::labels(&c, owner).unwrap().is_some());
    let broken = row(&c, owner, 8, "ETH", "1", "2026-09-03 10:00:00");
    c.execute("UPDATE account_transactions SET raw_data='{not json' WHERE id=?1", [broken]).unwrap();
    assert!(deltabadger::web::tracker::row::labels(&c, owner).unwrap().is_none(), "the history no longer reads");
    assert_eq!(patch(&app, &mut b, id, "5").await.status, 422);
    let (status, body) = rest(&app, "PATCH", &format!("/api/v1/transactions/account/{id}/price"), Some(json!({"price_usd":"5"}))).await;
    assert_eq!((status, body["error"]["code"].clone()), (409, json!("price_unresolved")), "{body}");
    assert!(text(&mcp(&app, "set_transaction_price", json!({"transaction_id":id,"price_usd":"5"})).await).1);
    assert_eq!(stored(&c, id)["manual_values"], json!("{\"price\":\"3\"}"));
    assert_eq!(patch(&app, &mut b, id, "").await.status, 200);
    assert_eq!(stored(&c, id)["manual_values"], json!("{}"));
}

/// A ledger sync that runs until released.
struct Held { key: i64, entered: Arc<tokio::sync::Notify>, release: Arc<tokio::sync::Notify> }
impl deltabadger::jobs::Job for Held {
    fn spec(&self) -> deltabadger::jobs::Spec {
        deltabadger::jobs::Spec { name: deltabadger::sync::jobs::LEDGER_SYNC, scope: Some(self.key.to_string()), schedule: None, jitter: deltabadger::jobs::schedule::Jitter::NONE, retry: deltabadger::jobs::Retry::None, deadline: std::time::Duration::from_secs(30) }
    }
    fn run<'a>(&'a self, _cx: deltabadger::jobs::Cx<'a>, _wakes: Vec<deltabadger::jobs::Wake>) -> deltabadger::jobs::JobFuture<'a> {
        Box::pin(async move { self.entered.notify_one(); self.release.notified().await; deltabadger::jobs::Outcome::Failed("held".into()) })
    }
}

/// 2.x's sync jobs (`on_conflict: :discard`): a REST or MCP sync while the key's import runs answers as ever, with every
/// exchange, and queues no second import; the idle balance sync is still woken.
#[tokio::test(flavor = "current_thread")]
async fn a_sync_while_the_import_runs_answers_as_ever_and_queues_no_second_import() {
    let (dir, c, owner, app, _b, clock) = install_with(false);
    let key: i64 = c.query_row("SELECT id FROM api_keys WHERE user_id=?1", [owner], |r| r.get(0)).unwrap();
    let (entered, release) = (Arc::new(tokio::sync::Notify::new()), Arc::new(tokio::sync::Notify::new()));
    let s = deltabadger::jobs::Scheduler::new(Connection::open(dir.path().join("production.sqlite3")).unwrap(), app.cipher.clone(),
        vec![Box::new(Held { key, entered: entered.clone(), release: release.clone() })], None);
    let w = s.wakers();
    app.attach_jobs(w.clone()).unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let requests = async {
        w.wake(deltabadger::sync::jobs::LEDGER_SYNC, Some(&key.to_string()), None);
        tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified()).await.unwrap();
        let (status, body) = rest(&app, "POST", "/api/v1/tracker/sync", None).await;
        assert_eq!((status, &body["data"]["exchanges"]), (202, &json!(["Alpaca"])));
        assert!(!text(&mcp(&app, "sync_tracker", json!({})).await).1);
        let balance = ("balance_sync".to_string(), Some(key.to_string()));
        assert_eq!(w.pending(), [balance.clone(), balance], "the idle balance sync (both wakes merge into one run), no ledger import");
        release.notify_one();
        stop.send(true).unwrap();
    };
    let ((), run) = tokio::join!(requests, s.run(stopped, clock.as_ref()));
    run.unwrap();
}
