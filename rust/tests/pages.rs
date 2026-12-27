//! Page parity: the 2.x app and this crate answer the same requests on identical installs with the
//! same frozen clock, and every response must be the same page (the recorded pages are the 2.x half).
//! `PAGES=login,two_factor cargo test --test pages` runs only the scenarios with those name prefixes.
mod common;
#[allow(dead_code)]
#[path = "support/tabs_3_0.rs"]
mod tabs;
#[path="support/settings_snapshot.rs"] mod settings_snapshot;
#[path = "support/wizard_sheet.rs"]
mod wizard_sheet;
use common::html;
use common::web::{self, Answer, Browser, Csrf, TestClock};
use deltabadger::web::{cable, csrf, session, App};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Headers compared exactly (after masking). Everything else 2.x sends (etag, x-request-id,
/// x-runtime, content-length, vary) is not part of what a page is.
const HEADERS: [&str; 11] = ["location", "content-type", "cache-control", "x-frame-options", "x-xss-protection", "x-content-type-options",
                             "x-permitted-cross-domain-policies", "referrer-policy", "content-security-policy-report-only", "retry-after", "set-cookie"];
const USER_COLUMNS: [&str; 6] = ["id", "failed_attempts", "locked_at", "last_otp_at", "remember_created_at", "updated_at"];
/// Legacy read-only scenarios retain their final bot-row check; actions compare all columns per step.
const BOT_COLUMNS: [&str; 9] = ["id", "status", "label", "position", "settings", "transient_data", "stop_message_key", "started_at", "updated_at"];

fn masked_nonce(policy: &str) -> (String, Option<String>) {
    let Some(start) = policy.find("'nonce-") else { return (policy.to_string(), None) };
    let end = start + 7 + policy[start + 7..].find('\'').unwrap_or(0);
    (format!("{}'nonce-[nonce]{}", &policy[..start], &policy[end..]), Some(policy[start + 7..end].to_string()))
}

/// A step's `headers_extra`: the headers compared beside HEADERS on that step alone (an API answer's etag).
fn extra_headers(step: &Value) -> Vec<String> {
    step["headers_extra"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
}

/// One response as the comparison sees it: status, the listed headers, and the normalised body.
fn comparable(status: u64, headers: &BTreeMap<String, Vec<String>>, body: &str, extra: &[String]) -> Value {
    let mut out = BTreeMap::new();
    for name in HEADERS.iter().copied().chain(extra.iter().map(String::as_str)) {
        let Some(values) = headers.get(name) else { continue };
        let value = match name {
            "location" => html::location(&values[0]),
            "content-security-policy-report-only" => {
                let (masked, nonce) = masked_nonce(&values[0]);
                if let Some(meta) = html::meta(body, "csp-nonce") {
                    assert_eq!(Some(meta), nonce, "the page's csp-nonce meta tag must be the nonce of its own policy header");
                }
                masked
            }
            // The session cookie under either name, its value masked; the attributes must match exactly.
            "set-cookie" => match values.iter().find_map(|v| v.strip_prefix("_deltabadger_session=").or_else(|| v.strip_prefix("_deltabadger_rust_session="))) {
                Some(cookie) => format!("[session]{}", cookie.find(';').map_or("", |at| &cookie[at..])),
                None => continue,
            },
            _ => values[0].clone(),
        };
        out.insert(name, value);
    }
    // A Turbo stream is markup too: `<turbo-stream>` elements around `<template>`s.
    let html_body = headers.get("content-type").is_some_and(|v| v[0].starts_with("text/html") || v[0].starts_with("text/vnd.turbo-stream.html"));
    json!({ "status": status, "headers": out, "body": if html_body { json!(html::normalize(body)) } else { json!(body) } })
}

/// A listed divergence of the `countdown_*` scenarios: when a bot acts next. 2.x reads it from its
/// job table. This build reads a current persisted engine wait or derives the next interval checkpoint
/// from the bot's row. These fixture rows have neither the engine's in-memory retry time nor its
/// persisted continue decision, so the corresponding 2.x jobs remain unknown here. There the countdown's end,
/// and with it the progress bar's end and width, differ: 2.x has the job's time, this build the
/// checkpoint or nothing. The three values are taken out of both pages, and what they were is
/// returned, so the caller can hold the two sides to differing exactly there.
fn without_countdown(body: &mut Value) -> Vec<String> {
    let mut taken = vec![];
    let Value::Array(lines) = body else { return taken };
    for line in lines.iter_mut() {
        let mut text = line.as_str().unwrap_or_default().to_string();
        if !text.contains("data-controller=\"countdown\"") && !text.contains("data-controller=\"progress-bar\"") { continue; }
        for attribute in [" data-countdown-end-time-value=\"", " data-progress-bar-end-time-value=\""] {
            if let Some(start) = text.find(attribute) {
                let end = start + attribute.len() + text[start + attribute.len()..].find('"').unwrap() + 1;
                taken.push(text[start..end].trim().to_string());
                text.replace_range(start..end, "");
            }
        }
        if let Some(start) = text.find("width: ") {
            let end = start + text[start..].find('%').unwrap();
            taken.push(text[start..end].to_string());
            text.replace_range(start..end, "width: [progress]");
        }
        *line = json!(text);
    }
    taken
}

/// 2.x writes its session cookie on every response, this crate only when the request changed the
/// session's content (web::session says why). So 2.x's `Set-Cookie` counts only on the responses
/// where the recording harness recorded that the content changed (`session_changed`). The comparison then demands
/// both directions: where 2.x's session changed, this crate must set a cookie with the same
/// attributes; where it did not, this crate must set none.
/// D-EMPTY-DASHBOARD-BUTTON (styling only): the empty bots page's New bot is the big sky link the tracker's and rules'
/// welcome screens show, where 2.x's bots/_new_menu_start has an rbutton--primary button_to.
fn empty_dashboard_button(body: &str) -> String {
    let Some(at) = body.find("<div class=\"welcome-screen\">") else { return body.to_string() };
    let form = regex::Regex::new(r#"(?s)<form class="button_to" method="get" action="([^"]*/bots/new)"><button class="rbutton rbutton--primary" data-turbo-frame="modal" aria-label="([^"]*)" type="submit">(.*?)</button></form>"#).unwrap();
    format!("{}{}", &body[..at], form.replace(&body[at..], r#"<a class="sbutton sbutton--accent" data-turbo-frame="modal" aria-label="$2" href="$1">$3</a>"#))
}

/// D-CONTROLS-IN-WIDGET (styling only): a bot's order list is one widget, its filters and CSV buttons inside it, where
/// 2.x's sat above the table's widget in a flex column of their own.
fn controls_in_widget(body: &str) -> String {
    let list = regex::Regex::new(r#"(data-order-filter-current-value="[^"]*") style="gap: 1rem; display: flex; flex-direction: column">"#).unwrap();
    list.replace_all(body, r#"$1 class="widget widget--controls">"#).into_owned()
}

/// D-FULL-PAGE-DIALOG-BACKDROP-CLOSES: a click on the backdrop of a full-page dialog (the new-bot wizard, the tracker's
/// connect-an-exchange steps) closes it, as the small modals and settings do; 2.x's full-page dialogs had no such action.
fn full_page_dialog_backdrop_closes(body: &str) -> String {
    body.replace("<dialog data-controller=\"modal--base\" data-modal--base-close-url-value=",
        "<dialog data-controller=\"modal--base\" data-action=\"click->modal--base#clickOutside\" data-modal--base-close-url-value=")
}

/// D-NO-WIZARD-AUTO-OPEN: the bots page never opens the new-bot wizard by itself. 2.x's first empty bots page after a
/// sign-in hides its chrome and loads the exchange step into the modal frame with `?auto_open=true`, whose dialog then
/// closes to nowhere; this crate's page is the plain empty dashboard, and that step's dialog closes to the bots page.
fn no_wizard_auto_open(body: &str, step: &Value) -> String {
    let frame = regex::Regex::new(r#"<turbo-frame id="modal" src="[^"]*\?auto_open=true"></turbo-frame>"#).unwrap();
    let body = frame.replace(body, r#"<turbo-frame id="modal"></turbo-frame>"#);
    let body = body.replace(" class=\"hide-chrome\">", ">").replace(" class=\"hide-chrome ", " class=\"");
    let path = step["path"].as_str().unwrap_or_default();
    if !path.contains("auto_open=true") { return body; }
    let locale = path.split('/').nth(1).filter(|segment| segment.len() == 2).map(|l| format!("/{l}")).unwrap_or_default();
    body.replace("data-modal--base-close-url-value=\"\"", &format!("data-modal--base-close-url-value=\"{locale}/bots\""))
}

/// D-NO-WIZARD-AUTO-OPEN: 2.x's first empty bots page after a sign-in starts every wizard over (`bot_config = {}`); this
/// crate drops a wizard at the sign-in itself and the bots page leaves the session alone, so that page's session is
/// compared by tests/web.rs, not against 2.x, and so is whether that answer writes the session cookie.
fn session_compared(step: &Value) -> bool {
    let path = step["path"].as_str().unwrap_or_default();
    !(step["method"] == "GET" && regex::Regex::new(r"^(/[a-z]{2})?/bots$").unwrap().is_match(path))
}

/// D-NO-WIZARD-AUTO-OPEN: the `{}` 2.x's bots page left behind stays in its session on the steps after it, where this
/// crate's session has no wizard: the same empty wizard, until either side writes one. The step where this crate starts
/// that empty wizard writes the cookie 2.x wrote on the bots page.
fn no_wizard_reset(scenario: &Value, v2: &mut Value, rust: &mut Value) {
    let mut carried = false;
    for (index, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
        if !session_compared(step) { carried = true; continue; }
        if !carried { continue; }
        let ours = rust["responses"].get(index).and_then(|a| a.get("session")).and_then(|s| s.get("bot_config")).cloned();
        let Some(theirs) = v2["responses"].get_mut(index).and_then(|a| a.get_mut("session")).and_then(|s| s.get_mut("bot_config")) else { continue };
        if *theirs == json!({}) && ours == Some(Value::Null) { *theirs = Value::Null; continue; }
        carried = false;
        let v2_cookie = v2["responses"][index]["headers"].get("set-cookie").is_some();
        if ours == Some(json!({})) && v2["responses"][index]["session"]["bot_config"] == json!({}) && !v2_cookie {
            if let Some(headers) = rust["responses"].get_mut(index).and_then(|a| a.get_mut("headers")).and_then(Value::as_object_mut) { headers.remove("set-cookie"); }
        }
    }
}

fn v2_answer(recorded: &Value, step: &Value) -> Value {
    let changed = recorded["session_changed"].as_bool().expect("pages.rb records whether the session's content changed");
    let headers = recorded["headers"].as_object().unwrap().iter().filter(|(name, _)| (changed && session_compared(step)) || name.as_str() != "set-cookie").map(|(name, value)| {
        let values = match value {
            Value::Array(all) => all.iter().map(|v| v.as_str().unwrap().to_string()).collect(),
            one => vec![one.as_str().unwrap().to_string()],
        };
        (name.clone(), values)
    }).collect();
    let status = recorded["status"].as_u64().unwrap_or_else(|| panic!("recorded response has no status"));
    let body = &without_name_fields(recorded["body"].as_str().unwrap_or_else(|| panic!("recorded response has no body")));
    // The listed 3.0 bot-list frame (tabs_3_0), applied before the page is normalised.
    let safe_body=controls_in_widget(&full_page_dialog_backdrop_closes(&no_wizard_auto_open(&empty_dashboard_button(&tabs::bots_page(body).unwrap_or_else(|e| panic!("{e}"))), step)));
    // #498 and locale filtering are now the oracle: compare the rendered bytes directly.
    let mut answer = comparable(status, &headers, &safe_body, &extra_headers(step));
    // A tracker index (the listed 3.0 tabs): which shape it takes is the page this crate served, read once both exist.
    if safe_body.contains("<div class=\"widget tracker-holdings") && safe_body.contains("<div class=\"tracker-record\" data-controller=\"tracker--record\">") {
        answer["tracker_raw"] = json!(safe_body);
    }
    for key in ["action_snapshot", "rows_before", "rows_after", "other_rows_before", "other_rows_after", "exception", "settings_rows", "broadcasts",
                "venue_requests", "may_mutate", "raw_rows", "job_classes", "tax_files", "mails", "account_rows"] {
        if let Some(value) = recorded.get(key) { answer[key] = value.clone(); }
    }
    // D-NO-USER-NAME: this build has no users.name; 2.x's user rows are compared without it (no other field normalised).
    without_user_name(answer.get_mut("account_rows"));
    for key in ["settings_rows", "rows_before", "rows_after", "other_rows_before", "other_rows_after"] {
        without_user_name(answer.get_mut(key).and_then(|rows| rows.get_mut("users")));
    }
    if let Some(value) = recorded.get("session").filter(|_| session_compared(step)) { answer["session"] = value.clone(); }
    if let Some(keys) = recorded.get("jobs").and_then(v2_sync_keys) { answer["sync_keys"] = keys; }
    if let Some(asked) = recorded.get("jobs").and_then(v2_tax_jobs) { answer["tax_jobs"] = asked; }
    answer
}

fn rust_answer(answer: &Answer, step: &Value) -> Value {
    let mut headers: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, value) in answer.headers.iter().filter(|(name, _)| session_compared(step) || name.as_str() != "set-cookie") {
        headers.entry(name.clone()).or_default().push(value.clone());
    }
    let mut ours = comparable(answer.status.into(), &headers, &answer.body, &extra_headers(step));
    without_selling_targets(&mut ours["body"]);
    ours
}

/// The 2.x job a wake of this crate's runner stands for, for a step's `jobs` (the recording harness records the classes its
/// step enqueued). A wake with no counterpart is written as its own name, so it can never match a 2.x class.
const JOB_CLASSES: [(&str, &str); 6] = [("api_key_validator", "ApiKeyValidatorJob"), ("tracker_ledger", "Tracker::LedgerJob"),
                                        ("portfolio_backfill", "PortfolioSnapshot::BackfillJob"),
                                        ("ledger_sync", "AccountTransaction::SyncTrackerJob"), ("balance_sync", "AccountBalance::SyncJob"),
                                        ("tax_report", "Tax::GenerateReportJob")];
/// D-SYNC-WAKES (PLAN-A11): 2.x enqueues one job of each class for all the keys it read (`perform_later(user_id, ids)`);
/// this crate wakes each job once per key. Compared as one class each, with the keys each class covers (`sync_keys`).
const SYNC_CLASSES: [&str; 2] = ["AccountTransaction::SyncTrackerJob", "AccountBalance::SyncJob"];

fn job_classes(wakes: &[(String, Option<String>)]) -> Value {
    let mut classes: Vec<String> = wakes.iter().map(|(name, _)| JOB_CLASSES.iter().find(|(rust, _)| rust == name).map_or_else(|| format!("rust:{name}"), |(_, v2)| v2.to_string())).collect();
    classes.sort();
    let mut seen = vec![];
    classes.retain(|class| !SYNC_CLASSES.contains(&class.as_str()) || { let first = !seen.contains(class); seen.push(class.clone()); first });
    json!(classes)
}

/// The keys each sync class covers, from this crate's wakes (their scope is the key id).
fn rust_sync_keys(wakes: &[(String, Option<String>)]) -> Option<Value> {
    let mut keys: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    for (name, scope) in wakes {
        let Some((_, class)) = JOB_CLASSES.iter().find(|(rust, _)| rust == name).filter(|(_, class)| SYNC_CLASSES.contains(class)) else { continue };
        keys.entry(class.to_string()).or_default().push(scope.as_deref().and_then(|s| s.parse().ok()).expect("a sync wake is scoped by its key"));
    }
    for ids in keys.values_mut() { ids.sort_unstable(); }
    (!keys.is_empty()).then(|| json!(keys))
}

/// The same from 2.x's recorded jobs (`args`: the user, then the key ids).
fn v2_sync_keys(jobs: &Value) -> Option<Value> {
    let mut keys: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    for job in jobs.as_array().into_iter().flatten() {
        let Some(class) = job["job_class"].as_str().filter(|c| SYNC_CLASSES.contains(c)) else { continue };
        let ids = keys.entry(class.to_string()).or_default();
        ids.extend(job["args"][1].as_array().expect("a sync job's key ids").iter().map(|id| id.as_i64().unwrap()));
        ids.sort_unstable();
    }
    (!keys.is_empty()).then(|| json!(keys))
}

/// PLAN-A12 A12-1: the reports a step asked for, as (user, country, year, stablecoin_as_fiat, scope). 2.x's: the
/// Tax::GenerateReportJob it enqueued (`perform_later(user_id, country, year, stablecoin[, report_scope])`).
fn v2_tax_jobs(jobs: &Value) -> Option<Value> {
    let mut asked: Vec<Value> = jobs.as_array().into_iter().flatten().filter(|job| job["job_class"] == "Tax::GenerateReportJob").map(|job| {
        let args = &job["args"];
        json!([args[0], args[1], args[2], args[3], if args[4].is_null() { json!("crypto") } else { args[4].clone() }])
    }).collect();
    asked.sort_by_key(Value::to_string);
    (!asked.is_empty()).then(|| json!(asked))
}

/// The same from this crate: the rust_tax_reports rows the step inserted (a request it did not hold before).
fn rust_tax_jobs(before: &Value, after: &Value) -> Option<Value> {
    let held: Vec<&Value> = before["rust_tax_reports"].as_array().into_iter().flatten().map(|row| &row["request"]).collect();
    let mut asked: Vec<Value> = after["rust_tax_reports"].as_array().into_iter().flatten().filter(|row| !held.contains(&&row["request"]))
        .map(|row| json!([row["user_id"], row["country"], row["year"], row["stablecoin_as_fiat"] != 0, row["scope"]])).collect();
    asked.sort_by_key(Value::to_string);
    (!asked.is_empty()).then(|| json!(asked))
}

/// The tax report files under the install's tmp/tax_reports (the recorded tax_files), by name, with their contents.
fn tax_files(dir: &Path) -> Value {
    let mut files = serde_json::Map::new();
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir.join("tmp/tax_reports")).into_iter().flatten().map(|e| e.unwrap().path()).collect();
    entries.sort();
    for path in entries.into_iter().filter(|p| p.is_file()) {
        files.insert(path.file_name().unwrap().to_string_lossy().into_owned(), json!(std::fs::read_to_string(&path).unwrap()));
    }
    Value::Object(files)
}

/// Masking must not hide a broken value: every CSRF token this crate rendered has to unmask to the
/// token of the session the response left the browser with, every signed stream name has to verify,
/// and every `/assets/` path has to be a file this binary serves. (the recording harness checks
/// 2.x's the same way.)
fn assert_genuine(app: &App, browser: &Browser, answer: &Answer, now: chrono::DateTime<chrono::Utc>, step: &str) {
    let html::Masked { tokens, streams, assets } = html::masked_values(&answer.body);
    for signed in &streams {
        assert!(cable::verified_stream_name(&app.keys.streams, signed).is_some(), "{step}: a rendered signed stream name does not verify: {signed}");
    }
    for path in &assets {
        assert!(deltabadger::web::assets::find(path).is_some(), "{step}: the page refers to {path}, which is not an embedded asset");
    }
    if tokens.is_empty() { return; }
    let session = browser.cookie.as_deref().and_then(|cookie| session::open(&app.keys.session, cookie, now));
    let token = session.and_then(|s| s.csrf).unwrap_or_else(|| panic!("{step}: the page carries CSRF tokens but the session has none"));
    for rendered in &tokens {
        assert!(csrf::valid(&token, rendered), "{step}: a rendered CSRF token does not verify against the session: {rendered}");
    }
}

fn users(dir: &Path) -> Value {
    rows(dir, "users", &USER_COLUMNS)
}

const ACTION_TABLES: [&str; 6] = ["bots", "bot_index_assets", "bot_activity_logs", "transactions", "api_keys", "users"];
const ACTION_MUTATION_TABLES: [&str; 3] = ["bots", "bot_index_assets", "bot_activity_logs"];

fn quoted(identifier: &str) -> String { format!("\"{}\"", identifier.replace('"', "\"\"")) }

fn read_rows(c: &rusqlite::Connection, table: &str, columns: &[&str], parse_json: bool) -> Result<Value, Box<dyn std::error::Error>> {
    let selection = if columns.is_empty() { "*".to_string() } else { columns.iter().map(|s| quoted(s)).collect::<Vec<_>>().join(", ") };
    let mut statement = c.prepare(&format!("SELECT {selection} FROM {}", quoted(table)))?;
    let names: Vec<String> = statement.column_names().iter().map(|s| s.to_string()).collect();
    let order = if names.iter().any(|s| s == "id") { quoted("id") } else { names.iter().map(|s| quoted(s)).collect::<Vec<_>>().join(", ") };
    statement = c.prepare(&format!("SELECT {selection} FROM {} ORDER BY {order}", quoted(table)))?;
    let mut cursor = statement.query([])?;
    let mut rows = vec![];
    while let Some(row) = cursor.next()? {
        let mut object = serde_json::Map::new();
        for (index, name) in names.iter().enumerate() {
            let mut value = match row.get_ref(index)? {
                rusqlite::types::ValueRef::Null => Value::Null,
                rusqlite::types::ValueRef::Integer(n) => json!(n),
                rusqlite::types::ValueRef::Real(n) => Value::Number(serde_json::Number::from_f64(n).ok_or("nonfinite SQLite REAL")?),
                rusqlite::types::ValueRef::Text(t) => json!(std::str::from_utf8(t)?),
                // The identity tables' encrypted account ids (#710: Rust's own rows, never 2.x's).
                rusqlite::types::ValueRef::Blob(_) if deltabadger::identity::TABLES.contains(&table) => json!("[encrypted]"),
                rusqlite::types::ValueRef::Blob(_) => return Err(format!("unexpected blob in {table}.{name}").into()),
            };
            let json_column = matches!((table, name.as_str()), ("bots", "settings" | "transient_data")
                | ("bot_activity_logs", "details") | ("transactions", "error_messages"));
            if parse_json && json_column {
                if let Some(text) = value.as_str() { value = serde_json::from_str(text)?; }
            }
            object.insert(name.clone(), value);
        }
        rows.push(Value::Object(object));
    }
    Ok(Value::Array(rows))
}

fn rows(dir: &Path, table: &str, columns: &[&str]) -> Value {
    let result = (|| {
        let c = rusqlite::Connection::open(dir.join("production.sqlite3"))?;
        read_rows(&c, table, columns, false)
    })();
    result.unwrap_or_else(|error| panic!("reading {table}: {error}"))
}

// Called only before send or after its awaited response. The App has no background engine/writer.
// Credentials are compared as they decrypt (settings_snapshot::decrypted), never as ciphertext.
fn action_rows(dir: &Path, cipher: &deltabadger::crypto::Cipher) -> Result<(Value, Value), Box<dyn std::error::Error>> {
    let c = rusqlite::Connection::open(dir.join("production.sqlite3"))?;
    let mut statement = c.prepare("SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")?;
    let tables = statement.query_map([], |row| row.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let (mut actions, mut others) = (serde_json::Map::new(), serde_json::Map::new());
    for table in tables {
        let mut value = read_rows(&c, &table, &[], true)?;
        // D-NO-USER-NAME: an install whose drop is still pending keeps the column; rows are compared without it.
        if table == "users" { without_user_name(Some(&mut value)); }
        if ACTION_TABLES.contains(&table.as_str()) {
            for row in value.as_array_mut().into_iter().flatten().filter_map(Value::as_object_mut) {
                for (name, column) in row.iter_mut() { *column = settings_snapshot::decrypted(&table, name, column.take(), cipher); }
            }
            actions.insert(table, value);
        }
        else {
            // Rust's own rows: the setup run a save asks for (D-CG-SETUP-DURABLE), and the provider the stored ranking
            // came from, which the grid's resync records as the fixture's (parity::resync_marked).
            if table == "app_configs" {
                let own = [deltabadger::jobs::setup_sync::REQUEST, deltabadger::engine::provider::KEY];
                if let Some(rows) = value.as_array_mut() { rows.retain(|row| !own.iter().any(|key| row["key"] == *key)); }
            }
            others.insert(table, value);
        }
    }
    Ok((Value::Object(actions), Value::Object(others)))
}

// Compare row ids and every column, retaining JSON types, absent keys and array order.
fn row_difference(context: &str, before: &Value, after: &Value) -> Option<String> {
    let (Some(a), Some(b)) = (before.as_object(), after.as_object()) else { return Some(format!("{context}: missing row snapshot")) };
    let tables: std::collections::BTreeSet<_> = a.keys().chain(b.keys()).collect();
    for table in tables {
        let (Some(left), Some(right)) = (a.get(table).and_then(Value::as_array), b.get(table).and_then(Value::as_array)) else {
            return Some(format!("{context}: table {table} missing"));
        };
        if left == right { continue; }
        // One map per side, first row per id (as a linear find would): the export scenarios' thousands of rows made
        // the per-id rescan quadratic and hung the page shard on a busy runner.
        fn by_id(rows: &[Value]) -> std::collections::HashMap<String, &Value> {
            let mut map = std::collections::HashMap::new();
            for row in rows { map.entry(row.get("id").unwrap_or(row).to_string()).or_insert(row); }
            map
        }
        let (left_by_id, right_by_id) = (by_id(left), by_id(right));
        let ids: std::collections::BTreeSet<_> = left_by_id.keys().chain(right_by_id.keys()).cloned().collect();
        for id in ids {
            let (l, r) = (left_by_id.get(&id).map(|row| (*row).clone()), right_by_id.get(&id).map(|row| (*row).clone()));
            if l == r { continue; }
            let (Some(l), Some(r)) = (l.as_ref().and_then(Value::as_object), r.as_ref().and_then(Value::as_object)) else {
                return Some(format!("{context}: table {table} id={id} column <row> inserted/deleted: expected/before={l:?}, rust/after={r:?}"));
            };
            for column in l.keys().chain(r.keys()).collect::<std::collections::BTreeSet<_>>() {
                if l.get(column) != r.get(column) {
                    return Some(format!("{context}: table {table} id={id} column {column}: expected/before={:?}, rust/after={:?}", l.get(column), r.get(column)));
                }
            }
        }
        if left.len() != right.len() { return Some(format!("{context}: table {table} duplicate primary key")); }
        if left != right { return Some(format!("{context}: table {table} row order differs")); }
    }
    None
}

/// D-INDEX-UNATTESTED-HELD: the fixture's index rows as this engine's own pull ranks them (parity::rank_fixture_indices),
/// before the resync step's snapshot.
fn rank_fixture(dir: &std::path::Path, cipher: &deltabadger::crypto::Cipher, now: chrono::DateTime<chrono::Utc>) {
    let c = rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
    deltabadger::engine::provider::bind(&c, cipher, &|_| None).unwrap();
    deltabadger::parity::rank_fixture_indices(&c, now).unwrap();
}

fn action_snapshot_difference(context: &str, v2: &Value, rust: &Value) -> Option<String> {
    for (side, response) in [("2.x", v2), ("Rust", rust)] {
        for key in ["rows_before", "rows_after", "other_rows_before", "other_rows_after"] {
            let Some(rows) = response.get(key).and_then(Value::as_object) else { return Some(format!("{context}: {side} missing {key}")) };
            if key.starts_with("rows_") {
                for table in ACTION_TABLES {
                    if !rows.get(table).is_some_and(Value::is_array) { return Some(format!("{context}: {side} {key} missing table {table}")); }
                }
            }
        }
        // A step may declare the tables it may write (`may_mutate`); without one, a bot action's.
        let allowed: Vec<&str> = match response.get("may_mutate") {
            Some(list) => list.as_array().into_iter().flatten().filter_map(Value::as_str).collect(),
            None => ACTION_MUTATION_TABLES.to_vec(),
        };
        let unchanged = |key: &str| -> Value {
            Value::Object(response[key].as_object().into_iter().flatten()
                .filter(|(table, _)| !allowed.contains(&table.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect())
        };
        for (before, after) in [("rows_before", "rows_after"), ("other_rows_before", "other_rows_after")] {
            if let Some(message) = row_difference(&format!("{context} {side} forbidden write"), &unchanged(before), &unchanged(after)) { return Some(message); }
        }
    }
    // 2.x's installs never hold Rust's own tables (2.x's schema has none), so those are left out of 2.x against
    // Rust; the forbidden-write checks above still cover every table on each side.
    let rust_owned = deltabadger::store::REGISTRY.owned_tables();
    let v2_tables = |rows: &Value| -> Value {
        Value::Object(rows.as_object().into_iter().flatten().filter(|(table, _)| !rust_owned.contains(&table.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect())
    };
    for key in ["rows_before", "rows_after", "other_rows_before", "other_rows_after"] {
        if let Some(message) = row_difference(&format!("{context} {key}"), &v2_tables(&v2[key]), &v2_tables(&rust[key])) { return Some(message); }
    }
    None
}

/// Attests `indices` row `id` as ranked now by the install's provider, under its configuration (the engine's `ranked_row`).
fn ranked(c: &rusqlite::Connection, id: i64) {
    let provider = deltabadger::engine::provider::ranking_provider(c).unwrap().expect("a ranking provider");
    let fingerprint = deltabadger::engine::provider::fingerprint(c).unwrap().expect("a provider configuration");
    deltabadger::engine::index::record_ranking(c, id, provider, &fingerprint, chrono::Utc::now()).unwrap();
}

/// Things that happen to the install between two requests, outside any browser (the recorded BEFORE).
fn before(dir: &Path, what: &str, cipher: &deltabadger::crypto::Cipher) {
    let c = rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
    // The provider's configuration decrypts as the engine reads it (engine::provider::bind), for the hooks that rank or retire.
    deltabadger::engine::provider::bind(&c, cipher, &|_| None).unwrap();
    match what {
        "change_password" => c.execute("UPDATE users SET encrypted_password = ?1 WHERE id = (SELECT min(id) FROM users)", [deltabadger::crypto::hash_password("Another-horse-7").unwrap()]).unwrap(),
        "unconfirm" => c.execute("UPDATE users SET confirmed_at = NULL WHERE id = (SELECT min(id) FROM users)", []).unwrap(),
        "disable_kraken_xbt" => c.execute("UPDATE tickers SET available = 0 WHERE ticker = 'XBTEUR'", []).unwrap(),
        "shrink_nasdaq" => c.execute("UPDATE indices SET top_coins = '[\"nvda.us\"]' WHERE external_id = 'nasdaq-100'", []).unwrap(),
        "untradeable_msft" => c.execute("UPDATE tickers SET trading_enabled = 0 WHERE ticker = 'MSFT'", []).unwrap(),
        // PLAN-A12 (A12-1 contract): a tax report already queued for the first user, as this build holds the request.
        "tax_generating" => c.execute("INSERT INTO rust_tax_reports(request, user_id, scope, country, year, stablecoin_as_fiat, locale, state, created_at) \
                                      VALUES ('00000000000000000000000000000001', (SELECT min(id) FROM users), 'crypto', 'US', 2025, 0, 'en', 'queued', '2026-09-10 12:00:00')", []).unwrap(),
        // The report the previous create queued: this build's create already wrote its request row (2.x: the Solid Queue job).
        "tax_queued" => 0,
        // D-INDEX-IN-ASSETS walks: the owner turns advanced bots on; the market data goes away mid-wizard.
        "advanced_bots" => c.execute("UPDATE users SET advanced_bots_enabled = 1", []).unwrap(),
        "no_market_data" => c.execute("DELETE FROM app_configs WHERE key LIKE 'market_data_%' OR key IN ('coingecko_api_key', 'platform_connected_at')", []).unwrap(),
        // PLAN index-as-ingredient slice 6: the engine's ranking of Layer 1 is another row than the picker's, holding two distinct
        // non-stablecoin members (a duplicate and a stablecoin besides); Layer 1 retired; its catalogue row gone; sixty-one
        // indices more; two bounded 600-member indices.
        "ranked_layer1_short" => {
            c.execute("INSERT INTO indices (external_id, source, name, top_coins, top_coins_by_exchange, available_exchanges, created_at, updated_at) \
                       VALUES ('layer-1', 'deltabadger', 'Layer 1', '[\"eth\",\"tether\",\"eth\",\"solana\"]', '{}', '{}', '2026-01-01', '2026-01-01')", []).unwrap();
            let id = c.last_insert_rowid();
            ranked(&c, id);
            1
        }
        "retire_layer1" => c.execute("INSERT INTO rust_index_retired VALUES ('layer-1', ?1, '2026-09-01T00:00:00Z')",
                                     [deltabadger::engine::provider::ranking_provider(&c).unwrap().unwrap()]).unwrap(),
        "layer1_kraken_only" => c.execute("UPDATE indices SET available_exchanges = '{\"Exchanges::Kraken\":6}' WHERE external_id = 'layer-1'", []).unwrap(),
        "drop_layer1_row" => c.execute("DELETE FROM indices WHERE external_id = 'layer-1'", []).unwrap(),
        "drop_nasdaq_row" => c.execute("DELETE FROM indices WHERE external_id = 'nasdaq-100'", []).unwrap(),
        // The data-api provider stays selected, its token gone: no ranking provider for the engine.
        "drop_market_data_token" => c.execute("DELETE FROM app_configs WHERE key = 'market_data_token'", []).unwrap(),
        "many_indices" => {
            for n in 0..66 {
                c.execute("INSERT INTO indices (external_id, source, name, top_coins, top_coins_by_exchange, available_exchanges, created_at, updated_at) \
                           VALUES (?1, 'coingecko', ?2, '[\"eth\",\"solana\",\"ada-coin\"]', '{}', '{}', '2026-01-01', '2026-01-01')",
                          (format!("a-rather-long-category-identifier-number-{n:03}"), format!("Category {n}"))).unwrap();
                ranked(&c, c.last_insert_rowid());
            }
            66
        }
        // The install's market data switched to a CoinGecko key (crypto only), its catalogue synced.
        "to_coingecko" => {
            for (key, value) in [("market_data_provider", "coingecko"), ("coingecko_api_key", "cg-walk-key")] {
                deltabadger::app_config::set(&c, cipher, key, value, chrono::Utc::now()).unwrap();
            }
            before(dir, "catalogue_synced", cipher);
            1
        }
        // D-INDEX-SYNC-FIRST: the provider's catalogue not synced yet; synced, but no row of it ranked.
        "catalogue_unsynced" => c.execute("DELETE FROM app_configs WHERE key = ?1", [deltabadger::jobs::categories::READY]).unwrap(),
        "unrank_all" => c.execute("DELETE FROM rust_index_rankings", []).unwrap(),
        // A resync asked ("syncing" toast up), ended, or a status a timed-out run left (in_progress, nothing live).
        "resync_running" | "resync_done" | "resync_stale" => {
            let status = if what == "resync_done" { "completed" } else { "in_progress" };
            deltabadger::app_config::set(&c, cipher, "setup_sync_status", status, chrono::Utc::now()).unwrap();
            if what == "resync_running" { deltabadger::jobs::setup_sync::request(&c, chrono::Utc::now()).unwrap(); }
            if what == "resync_stale" { c.execute("DELETE FROM app_configs WHERE key = ?1", [deltabadger::jobs::setup_sync::REQUEST]).unwrap(); }
            1
        }
        // D-INDEX-SYNC-FIRST: the provider's catalogue as its first sync leaves it: every row ranked, the catalogue ready.
        "catalogue_synced" => {
            let Some(fingerprint) = deltabadger::engine::provider::fingerprint(&c).unwrap() else { return };
            let ids: Vec<i64> = c.prepare("SELECT id FROM indices").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
            for id in &ids { ranked(&c, *id); }
            deltabadger::app_config::set_plain(&c, deltabadger::jobs::categories::READY, &fingerprint, chrono::Utc::now()).unwrap();
            ids.len()
        }
        "big_indices" => {
            for external in ["big-a", "big-b"] {
                let mut coins: Vec<String> = ["eth", "solana", "ada-coin"].iter().map(|c| c.to_string()).collect();
                coins.extend((0..597).map(|n| format!("{external}-{n}")));
                c.execute("INSERT INTO indices (external_id, source, name, top_coins, top_coins_by_exchange, available_exchanges, created_at, updated_at) \
                           VALUES (?1, 'deltabadger', ?1, ?2, '{}', '{}', '2026-01-01', '2026-01-01')", (external, json!(coins).to_string())).unwrap();
                let id = c.last_insert_rowid();
                ranked(&c, id);
            }
            2
        }
        // Bot 1's price status line within its 20 s, as the engine's info pass stores it (2.x: bot.price_limit_info_from_cache).
        "warm_price_info" | "warm_price_info_met" => {
            let info = json!({ "price_limit": { "buying": { "base": "BTC", "quote": "USD", "price": "64310.75", "condition_met": what == "warm_price_info_met",
                                                           "expires_us": chrono::DateTime::parse_from_rfc3339(scenario(dir)["at"].as_str().unwrap()).unwrap().timestamp_micros() + 20_000_000 } } });
            c.execute("UPDATE bots SET transient_data = json_set(transient_data, '$.rust_condition_info', json(?1)) WHERE id = 1", [info.to_string()]).unwrap()
        }
        // A21: the release AppUpdate::CheckJob last stored, as this build stores it (jobs::app_update::KEY), fetched now.
        "app_update_available" | "app_update_current" => {
            let version = if what == "app_update_available" { "99.0.0" } else { "0.0.1" };
            let at = chrono::DateTime::parse_from_rfc3339(scenario(dir)["at"].as_str().unwrap()).unwrap().with_timezone(&chrono::Utc);
            let release = deltabadger::jobs::app_update::Release { version: version.into(), url: format!("{}/tag/v{version}", deltabadger::jobs::app_update::RELEASES_URL) };
            deltabadger::jobs::app_update::store(&c, &release, at).unwrap();
            1
        }
        other => panic!("unknown step.before {other}"),
    };
}

fn scenario(dir: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(dir.join("scenario.json")).unwrap()).unwrap()
}

/// Runs one scenario's steps against this crate; returns what 2.x's expected.json holds.
/// The account mailer of a scenario: what each step sent (the recorded `mails`), as 2.x's test deliveries.
#[derive(Default)]
/// The scenario's mail server: every message delivered, or (a step's A20 `smtp_failure`, the reply the recording harness raises in 2.x) refused as
/// the live mailer reports a refusal: the stage and the reply's codes (smtp::Failure's Display), nothing delivered.
struct TestMail(std::sync::Mutex<Vec<deltabadger::mail::Message>>, std::sync::Mutex<Option<String>>);
impl deltabadger::web::settings::mail::Mailer for TestMail{
    fn deliver(&self,message:deltabadger::mail::Message,_settings:Option<deltabadger::mail::smtp::Settings>,now:chrono::DateTime<chrono::Utc>)->deltabadger::web::settings::mail::Delivery{
        if let Some(reply) = self.1.lock().unwrap().clone() {
            let codes = reply.split(' ').take(2).collect::<Vec<_>>().join(" ");
            return Box::pin(async move { Err(deltabadger::web::WebError::Config(format!("delivery failed (auth: {codes})"))) });
        }
        message.encode(now,"fixture@deltabadger").expect("real message encodes");
        self.0.lock().unwrap().push(message);
        Box::pin(async move{Ok(())})
    }
}

/// D-NO-USER-NAME: 2.x's page without its name: Settings' name row, the sign-up form's name field (with its error).
fn without_name_fields(body: &str) -> String {
    static PATTERNS: std::sync::OnceLock<[regex::Regex; 2]> = std::sync::OnceLock::new();
    let [row, field] = PATTERNS.get_or_init(|| [
        regex::Regex::new(r#"(?s)<turbo-frame class="sitem" id="update_name_form">.*?</turbo-frame>\n?"#).unwrap(),
        regex::Regex::new(r#"(?s)\n *<div class="form__row form__row--input">\s*<input [^>]*id="user_name"[^>]*>.*?for="user_name">.*?</label>\s*</div>\n"#).unwrap(),
    ]);
    field.replace_all(&row.replace_all(body, ""), "\n").into_owned()
}

/// D-NO-USER-NAME: user rows without their `name`.
fn without_user_name(rows: Option<&mut Value>) {
    for row in rows.and_then(Value::as_array_mut).into_iter().flatten() { row.as_object_mut().map(|r| r.shift_remove("name")); }
}

/// The recorded `account_rows`: the step's SQL (the same text 2.x ran), the password hash read as the candidate it
/// verifies.
fn account_rows(dir: &Path, sql: &str) -> Value {
    let c = rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
    let mut statement = c.prepare(sql).unwrap();
    let names: Vec<String> = statement.column_names().iter().map(|s| s.to_string()).collect();
    let rows = statement.query_map([], |row| {
        let mut object = serde_json::Map::new();
        for (index, name) in names.iter().enumerate() {
            let value = match row.get_ref(index)? {
                rusqlite::types::ValueRef::Null => Value::Null,
                rusqlite::types::ValueRef::Integer(n) => json!(n),
                rusqlite::types::ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
                other => panic!("account_rows: unexpected {other:?} in {name}"),
            };
            object.insert(name.clone(), value);
        }
        Ok(object)
    }).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    Value::Array(rows.into_iter().map(|mut row| {
        let hash = row["encrypted_password"].as_str().unwrap_or_default().to_string();
        row["encrypted_password"] = json!(["Correct-horse-9", "Another-horse-7"].into_iter().find(|candidate| bcrypt::verify(candidate, &hash).unwrap_or(false)).unwrap_or("other"));
        Value::Object(row)
    }).collect())
}

/// The token of a reset or confirmation link in a mail.
fn mailed_token(html: &str) -> Option<String> {
    ["reset_password_token=", "confirmation_token="].iter().find_map(|key| {
        let start = html.find(key)? + key.len();
        Some(html[start..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').collect())
    })
}

async fn run(dir: &Path) -> Value {
    let scenario = scenario(dir);
    assert_eq!(scenario["page_parity_scratch"], true, "{} is not a page-parity scratch copy", dir.display());
    let mut now: chrono::DateTime<chrono::Utc> = scenario["at"].as_str().unwrap().parse().unwrap();
    let clock = TestClock::at(scenario["at"].as_str().unwrap());
    let key_server=wiremock::MockServer::start().await;
    // #710 slice 9 (D-ALPACA-IDENTITY-READ): every key names one account, so each recorded replacement stays in place.
    wiremock::Mock::given(wiremock::matchers::method("GET")).and(wiremock::matchers::path_regex("/v2/account$")).respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({"id":ALPACA_ACCOUNT,"status":"ACTIVE","cash":"0"}))).with_priority(10).mount(&key_server).await;
    wiremock::Mock::given(wiremock::matchers::method("GET")).and(wiremock::matchers::path_regex("/v2/positions$")).respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!([]))).mount(&key_server).await;
    wiremock::Mock::given(wiremock::matchers::header("APCA-API-KEY-ID","incorrect-key")).respond_with(wiremock::ResponseTemplate::new(401)).with_priority(1).mount(&key_server).await;
    wiremock::Mock::given(wiremock::matchers::header("APCA-API-KEY-ID","failure-key")).respond_with(wiremock::ResponseTemplate::new(503).set_body_json(json!({"message":"unavailable"}))).with_priority(1).mount(&key_server).await;
    wiremock::Mock::given(wiremock::matchers::path_regex("/v2/positions$")).and(wiremock::matchers::header("APCA-API-KEY-ID","positions-bad")).respond_with(wiremock::ResponseTemplate::new(401).set_body_json(json!({"message":"unauthorized"}))).with_priority(1).mount(&key_server).await;
    for (key,body) in [("r9-no-cash",json!({"status":"ACTIVE"})),("r9-null-cash",json!({"status":"ACTIVE","cash":null}))]{
        wiremock::Mock::given(wiremock::matchers::path_regex("/v2/account$")).and(wiremock::matchers::header("APCA-API-KEY-ID",key)).respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body)).with_priority(1).mount(&key_server).await;
    }
    wiremock::Mock::given(wiremock::matchers::path_regex("/v2/positions$")).and(wiremock::matchers::header("APCA-API-KEY-ID","r9-unnamed-position")).respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!([{"asset_class":"us_equity","qty":"2"}]))).with_priority(1).mount(&key_server).await;
    mount_key_checks(&key_server).await;
    let scenario_name = dir.file_name().unwrap().to_string_lossy().to_string();
    if IDENTITY_POSTS.iter().any(|(name, _, _)| *name == scenario_name) { mount_identity_reads(&key_server).await; }
    mount_account_reads(&key_server).await;
    mount_ibkr(&key_server).await;
    mount_rule_reads(&key_server).await;
    mount_coingecko(&key_server).await;
    mount_launchpad(&key_server).await;
    let mail = std::sync::Arc::new(TestMail::default());
    let mut mailed: Option<String> = None;
    // 2.x recorded every scenario with mail delivered (the test adapter): here, mail can be sent (D-NO-MAIL-SAYS-SO answers
    // otherwise, tests/accounts.rs). TestMail stands in for the server.
    let app = web::app_in(dir, scenario["secret_key_base"].as_str().unwrap(), None, &launchpad_env(&scenario, &key_server.uri()), clock.clone()).with_settings_mailer(mail.clone()).unwrap().with_mail_set_up(true).unwrap().with_settings_key_boundary(venue_hosts(&key_server.uri()),deltabadger::web::settings::keys::logger()).unwrap()
        .with_venue_key_urls(&format!("{}/api.kraken.com", key_server.uri()), &format!("{}/api.binance.com", key_server.uri()), &format!("{}/api.kucoin.com", key_server.uri())).unwrap()
        .with_venue_key_url(deltabadger::venue::gemini::GEMINI, &format!("{}/api.gemini.com", key_server.uri())).unwrap()
        .with_venue_key_url(deltabadger::venue::ibkr::IBKR, &format!("{}/api.ibkr.com", key_server.uri())).unwrap()
        .with_venue_key_url(deltabadger::web::settings::market_data::COINGECKO, &key_server.uri()).unwrap();
    let wake = std::sync::Arc::new(tokio::sync::Notify::new());
    app.attach_engine(wake.clone());
    app.attach_jobs(Default::default()).unwrap();
    let mut observer = None;
    let mut browsers: BTreeMap<String, Browser> = BTreeMap::new();
    // D-DESKTOP-LAUNCHER-SIGN-IN (desktop_divergence): signed in as the launcher signs the window in.
    if desktop_scenario(&scenario) {
        let mut main = Browser::default();
        let answer = main.send_body(&app, "POST", "/desktop/ticket", None, Csrf::None, &[(deltabadger::web::desktop::LAUNCHER_HEADER, DESKTOP_LAUNCHER)]).await;
        let ticket = serde_json::from_str::<Value>(&answer.body).unwrap()["ticket"].as_str().unwrap().to_string();
        main.get(&app, &format!("/desktop/sign_in?ticket={ticket}")).await;
        browsers.insert("main".into(), main);
    }
    let mut responses = vec![];
    let mut pages_seen: Vec<String> = vec![];
    let mut etags: BTreeMap<String, String> = BTreeMap::new();
    if scenario["catalogue_synced"] == true { before(dir, "catalogue_synced", &app.cipher); }
    for (index, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
        progress(format!("  step {index}: {} {}", step["method"].as_str().unwrap_or("GET"), step["path"].as_str().unwrap_or("?")), true);
        now += chrono::Duration::seconds(step["advance"].as_i64().unwrap_or(0));
        clock.set(now);
        *mail.1.lock().unwrap() = step["smtp_failure"].as_str().map(str::to_string);
        if let Some(what) = step["before"].as_str() { before(dir, what, &app.cipher); }
        let browser = browsers.entry(step["client"].as_str().unwrap_or("main").to_string()).or_default();
        let request_path=if step["confirmation_token_from_user"]==true{
            let c=rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
            let token:String=c.query_row("SELECT confirmation_token FROM users ORDER BY id LIMIT 1",[],|row|row.get(0)).unwrap();
            let token:String=form_urlencoded::byte_serialize(token.as_bytes()).collect();
            step["path"].as_str().unwrap().replace("__R2_TOKEN__",&token)
        }else{step["path"].as_str().unwrap().to_string()};
        // The recording harness: __MAILED_TOKEN__ is the token of the last link mailed.
        let with_mailed = |text: &str| if text.contains("__MAILED_TOKEN__") { text.replace("__MAILED_TOKEN__", mailed.as_deref().expect("no mailed token to use")) } else { text.to_string() };
        let request_path = with_mailed(&request_path);
        // This crate's own walks: the path a form on the last page posts to (its action, query included), by CSS selector.
        // `path_from_step`: the page that step answered (this scenario's numbering, sign-in included), else the last page.
        let request_path = match step["path_from"].as_str() {
            Some(selector) => {
                let page = match step["path_from_step"].as_u64() { Some(at) => pages_seen[at as usize].clone(), None => browser.page.clone().unwrap_or_default() };
                scraper::Html::parse_document(&page).select(&scraper::Selector::parse(selector).unwrap()).next()
                    .and_then(|form| form.value().attr("action").map(str::to_string)).unwrap_or_else(|| panic!("no form {selector} on that page"))
            }
            None => request_path,
        };
        let form_values: Option<Vec<(String, String)>> = step["form"].as_object().map(|f| f.iter().map(|(k, v)| (k.clone(), with_mailed(v.as_str().unwrap()))).collect());
        let mut form: Option<Vec<(&str, &str)>> = form_values.as_ref().map(|f| f.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect());
        let mut headers: Vec<(&str, &str)> = step["headers"].as_object().map(|h| h.iter().map(|(k, v)| (k.as_str(), v.as_str().unwrap())).collect()).unwrap_or_default();
        // The recorded `if_none_match`: 'last' is the etag of this client's last response, 'last_strong' it without W/.
        let client = step["client"].as_str().unwrap_or("main").to_string();
        let last = etags.get(&client).cloned().unwrap_or_default();
        let tag = match step["if_none_match"].as_str() { Some("last") => Some(last), Some("last_strong") => Some(last.trim_start_matches("W/").to_string()), other => other.map(str::to_string) };
        if let Some(tag) = tag.as_deref() { headers.push(("if-none-match", tag)); }
        let wanted = match step["csrf"].as_str() { Some("form") => Csrf::Form, Some("header") => Csrf::Header, Some("both") => Csrf::Both, _ => Csrf::None };
        // 2.x's last page had the form or meta tag this step takes its token from (the recording harness stops
        // otherwise). When this crate's page has not, that page already differs from 2.x's and is
        // reported as such; the step is sent without the token so the rest can still be compared.
        let page = browser.page.clone().unwrap_or_default();
        let halt_token = if request_path.ends_with("/rebalance_resolutions") {
            let doc=scraper::Html::parse_document(&page);
            doc.select(&scraper::Selector::parse("input[name=halt_token]").unwrap()).next().and_then(|e|e.value().attr("value")).map(str::to_string)
        } else {None};
        if let Some(token)=halt_token.as_deref() {form.get_or_insert_with(Vec::new).push(("halt_token",token));}
        let has_form = web::form_token(&page, step["path"].as_str().unwrap().split('?').next().unwrap()).is_some();
        let has_meta = web::meta_token(&page).is_some();
        let csrf = match wanted {
            Csrf::Form if !has_form => Csrf::None,
            Csrf::Both if !has_form => if has_meta { Csrf::Header } else { Csrf::None },
            Csrf::Both | Csrf::Header if !has_meta => Csrf::None,
            other => other,
        };
        let snapshot = step["action_snapshot"] == true;
        // An API step has no signed-in browser to watch the streams with; such a step must write nothing (below).
        let watcher = browsers.get("main").and_then(|browser| browser.cookie.as_deref()).map(str::to_owned);
        if snapshot && observer.is_none() && watcher.is_some() {
            let cookie = watcher;
            observer = Some(ActionObserver::open(&app, cookie.as_deref(), &["user_1:bot_updates", "user_1:bot_1"]).await.unwrap_or_else(|e| panic!("action observer: {e}")));
        }
        // A step that names streams records what this crate sent on them, as the recording harness records 2.x's payloads.
        let streams: Vec<&str> = step["broadcasts"].as_array().map(|s| s.iter().map(|v| v.as_str().unwrap()).collect()).unwrap_or_default();
        let mut listener = if streams.is_empty() { None } else {
            let cookie = browsers.get("main").and_then(|browser| browser.cookie.as_deref()).map(str::to_owned);
            Some(ActionObserver::open(&app, cookie.as_deref(), &streams).await.unwrap_or_else(|e| panic!("broadcast listener: {e}")))
        };
        let browser = browsers.entry(step["client"].as_str().unwrap_or("main").to_string()).or_default();
        let seen = key_server.received_requests().await.map_or(0, |requests| requests.len());
        let scenario_name = dir.file_name().unwrap().to_string_lossy().to_string();
        let alpaca_reads = alpaca_identity_reads(&scenario_name, index, step);
        let installed = alpaca_reads.as_ref().map(|_| alpaca_slot_key(dir, &app.cipher));
        if step["resync"] == true { rank_fixture(dir, &app.cipher, now); }
        let before = snapshot.then(|| action_rows(dir, &app.cipher).unwrap_or_else(|error| panic!("action rows before: {error}")));
        // D-NO-USER-NAME (no_user_name_divergences): the rows before an unrouted name write, to hold it wrote nothing.
        let name_write = dir.file_name().is_some_and(|n| n.to_string_lossy().starts_with("settings_write_name_")) && step["settings_snapshot"] == true;
        let rows_before_name_write = name_write.then(|| settings_snapshot::rows(dir, &app.cipher));
        let woken = app.job_wakers().map_or(0, |jobs| jobs.pending().len());
        // `raw_body`: a body sent as it is, whatever the method (the recording harness hands it to 2.x unparsed).
        // `rack_input`: the body Rack reads, with the Content-Length a step may declare apart from it.
        let declared = step["content_length"].as_u64().map(|n| n.to_string());
        if let Some(length) = declared.as_deref() { headers.push(("content-length", length)); }
        let mut answer = match step["json"].as_str().or(step["raw_body"].as_str()).or(step["rack_input"].as_str()) {
            // The recorded `multipart`: the form's fields, its token as the form carries it, then each file part.
            _ if step["multipart"].is_array() => {
                let token = (csrf == Csrf::Form).then(|| web::form_token(&page, step["path"].as_str().unwrap().split('?').next().unwrap())).flatten();
                let mut fields = form.clone().unwrap_or_default();
                if let Some(token) = token.as_deref() { fields.push(("authenticity_token", token)); }
                let files: Vec<(&str, &str, &[u8])> = step["multipart"].as_array().unwrap().iter()
                    .map(|f| (f["name"].as_str().unwrap(), f["filename"].as_str().unwrap(), f["content"].as_str().unwrap().as_bytes())).collect();
                let (content_type, body) = web::multipart(&fields, &files);
                let mut headers = headers.clone();
                headers.push(("content-type", content_type.as_str()));
                let csrf = if csrf == Csrf::Form { Csrf::None } else { csrf };
                browser.send_bytes(&app, step["method"].as_str().unwrap(), &request_path, Some(body), csrf, &headers).await
            }
            Some(json) => browser.send_body(&app, step["method"].as_str().unwrap(), &request_path, Some(json.to_string()), csrf, &headers).await,
            None => browser.send(&app, step["method"].as_str().unwrap(), &request_path, form.as_deref(), csrf, &headers).await,
        };
        // D-IDX-FOLLOW-LATE: 2.x derives a switched bot's members in the request; this crate's woken engine derives them.
        if step["resync"] == true {
            let (after_request, _) = action_rows(dir, &app.cipher).unwrap();
            assert_eq!(after_request["bot_activity_logs"], before.as_ref().expect("resync step has a snapshot").0["bot_activity_logs"],
                "the follow-index request must not write activity; the engine has not resynced yet");
            let c = rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
            deltabadger::parity::resync_marked(&c, &app.cipher, now).await.unwrap_or_else(|e| panic!("resync: {e:?}"));
        }
        assert_genuine(&app, browser, &answer, now, &format!("{} step {index}", dir.file_name().unwrap().to_string_lossy()));
        follow_skipped_chooser(&app, browser, &request_path, &answer, &headers).await;
        etags.insert(client, answer.header("etag").unwrap_or_default().to_string());
        if answer.body.contains("name=\"halt_token\"") {
            let c=rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
            answer.body=common::html::without_rebalance_attestation(&answer.body,&c);
        }
        let mut response = rust_answer(&answer, step);
        if step["jobs"] == true {
            let wakes = app.job_wakers().map(|jobs| jobs.pending()).unwrap_or_default();
            response["job_classes"] = job_classes(&wakes[woken..]);
            if let Some(keys) = rust_sync_keys(&wakes[woken..]) { response["sync_keys"] = keys; }
        }
        if step["settings_snapshot"] == true { response["settings_rows"] = settings_snapshot::rows(dir,&app.cipher); }
        if let Some(rows) = rows_before_name_write { response["settings_rows_before"] = rows; }
        let delivered: Vec<deltabadger::mail::Message> = std::mem::take(&mut *mail.0.lock().unwrap());
        for message in &delivered { if let Some(token) = mailed_token(&message.html) { mailed = Some(token); } }
        if step["mails"] == true { response["mails"] = json!(delivered.iter().map(|m| json!({ "to": m.to, "subject": m.subject })).collect::<Vec<_>>()); }
        // D-NO-USER-NAME: 2.x's recorded query, without the column this build dropped.
        if let Some(sql) = step["account_rows"].as_str() { response["account_rows"] = account_rows(dir, &sql.replacen("SELECT id, name, ", "SELECT id, ", 1)); }
        if step["tax_files"] == true { response["tax_files"] = tax_files(dir); }
        let sent = key_server.received_requests().await.unwrap_or_default()[seen..].to_vec();
        let sent = without_alpaca_identity_reads(&scenario_name, index, step, alpaca_reads, installed.flatten().as_deref(), sent);
        let sent = without_listed_identity_reads(&scenario_name, index, sent);
        let mut requests = without_identity_reads(venue_transcript(&sent));
        // D-JSON-KEY-IDENTITY (#710 7a): the JSON save of an identity venue's key reads its account, and only that, before its
        // 201; the permission check stays asynchronous, as 2.x's.
        if step["method"] == "POST" && step["path"].as_str().is_some_and(|p| p.ends_with("/api/api_keys")) && answer.status == 201 {
            let identity = |r: &Value| r["method"] == "GET" && ((r["host"] == "api.kucoin.com" && r["path"] == deltabadger::identity::KUCOIN_PATH)
                                                             || (r["host"] == "api.binance.com" && r["path"] == deltabadger::identity::BINANCE_PATH));
            if requests.len() == 1 && identity(&requests[0]) { requests.clear(); }
        }
        if !requests.is_empty() { response["venue_requests"] = json!(requests); }
        if let Some(tables) = step.get("may_mutate") { response["may_mutate"] = tables.clone(); }
        if let Some(spec) = step["raw_rows"].as_object() { response["raw_rows"] = raw_rows(dir, spec, &step["raw_clock"]); }
        // This file's own walks read the page itself (D-INDEX-IN-ASSETS), not its normalised lines.
        if step["raw"] == true { response["raw"] = json!(answer.body); }
        if let Some(keys) = step["session"].as_array().filter(|_| session_compared(step)) {
            let data = browser.cookie.as_deref().and_then(|cookie| session::open(&app.keys.session, cookie, now)).unwrap_or_default();
            response["session"] = keys.iter().filter_map(Value::as_str).map(|key| (key.to_string(), session_value(&data, key))).collect::<serde_json::Map<_, _>>().into();
        }
        // A settings save's metrics panel is computed off the request: the page hears it once it is published.
        panels_published(&app).await;
        if let Some(listener) = listener.as_mut() { response["broadcasts"] = json!(listener.drain(&app).await.unwrap_or_else(|e| panic!("broadcasts: {e}"))); }
        if let Some((rows_before, other_before)) = before {
            let (rows_after, mut other_after) = action_rows(dir, &app.cipher).unwrap_or_else(|error| panic!("action rows after: {error}"));
            // D-CANCEL-REREAD-ALWAYS (PLAN-A9 O2): an API cancel of a bot's row leaves the engine its re-read and wakes it, where
            // 2.x's DB-id path enqueues Bot::FetchAndUpdateOrderJob after a success (and its exchange path nothing).
            let mut other_before = other_before;
            let rereads = without_cancel_rereads(&mut other_after) - without_cancel_rereads(&mut other_before);
            if step["jobs"] == true && rereads > 0 && answer.status == 200 && answer.body.contains("\"id\":") {
                let mut classes: Vec<Value> = response["job_classes"].as_array().cloned().unwrap_or_default();
                classes.push(json!("Bot::FetchAndUpdateOrderJob"));
                classes.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
                response["job_classes"] = json!(classes);
            }
            let changed = rows_before != rows_after;
            let woke = tokio::time::timeout(std::time::Duration::ZERO, wake.notified()).await.is_ok();
            let broadcasts = match observer.as_mut() {
                Some(observer) => observer.drain(&app).await.unwrap_or_else(|e| panic!("action broadcasts: {e}")),
                // An API client has no browser to watch the streams with.
                None if !changed || step["client"] == "api" || step["client"] == "hook" => vec![],
                None => panic!("missing action observer: a step that writes needs a signed-in browser to watch its broadcasts"),
            };
            // A drag writes only `position`, which nothing the engine runs reads: it never wakes the engine.
            if step["path"].as_str().is_some_and(|p| p.split('?').next() == Some("/bots/reorder")) { assert!(!woke, "a reorder wakes nothing: {step}"); }
            // PLAN-A11 r2/r3: a tracker write or sync wakes the engine when it commits (a 2xx answer), whatever it changed;
            // a refusal and every read wake nothing. Their rows are account_transactions, outside ACTION_TABLES.
            else if tracker_write_step(step) { assert!(!changed, "a tracker write changed an action table: {step}"); assert_eq!(woke, (200..300).contains(&answer.status), "a tracker write wakes after its commit only: {step}"); }
            // PLAN-A12: a tax report request writes the owner's pending_report and wakes the tax_report job (job_classes), never the engine.
            else if step["path"].as_str().is_some_and(|p| p.starts_with("/api/v1/tax/")) { assert!(!woke, "a tax report request wakes no engine: {step}"); }
            else { assert_eq!(woke, changed || rereads > 0, "wake must follow an action write: {step}"); }
            // 2.x enqueues Bot::ActionJob for a bot its step scheduled; this crate's engine, just woken, schedules it
            // from the row.
            if step["jobs"] == true {
                let was_scheduled = |id: &Value| rows_before["bots"].as_array().into_iter().flatten().any(|bot| bot["id"] == *id && bot["status"] == 1);
                let mut classes: Vec<Value> = response["job_classes"].as_array().cloned().unwrap_or_default();
                // A signal bot is never scheduled: its calls are its only work (Bots::Signal#start enqueues nothing).
                let signal = |id: &Value| rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap()
                    .query_row("SELECT type = 'Bots::Signal' FROM bots WHERE id = ?1", [id.as_i64().unwrap()], |r| r.get::<_, bool>(0)).unwrap();
                classes.extend(rows_after["bots"].as_array().into_iter().flatten().filter(|bot| bot["status"] == 1 && !was_scheduled(&bot["id"]) && !signal(&bot["id"])).map(|_| json!("Bot::ActionJob")));
                // A delayed first start: 2.x also enqueues Bot::BroadcastAfterScheduledActionJob, whose bars this crate sends at once.
                let delayed = |bot: &Value| bot["started_at"].as_str().and_then(|t| deltabadger::codec::parse_time(t).ok()).is_some_and(|t| t > now);
                classes.extend(rows_after["bots"].as_array().into_iter().flatten().filter(|bot| bot["status"] == 1 && !was_scheduled(&bot["id"]) && !signal(&bot["id"]) && delayed(bot)).map(|_| json!("Bot::BroadcastAfterScheduledActionJob")));
                // 2.x enqueues Bot::ResyncIndexCompositionJob where this crate leaves the engine its resync marker (new, or bumped).
                let marker = |rows: &Value, id: &Value| rows["bots"].as_array().into_iter().flatten().find(|bot| bot["id"] == *id).map(|bot| bot["transient_data"]["rust_index_resync"].clone());
                classes.extend(rows_after["bots"].as_array().into_iter().flatten()
                    .filter(|bot| bot["transient_data"]["rust_index_resync"].is_object() && marker(&rows_before, &bot["id"]) != Some(bot["transient_data"]["rust_index_resync"].clone()))
                    .map(|_| json!("Bot::ResyncIndexCompositionJob")));
                classes.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
                response["job_classes"] = json!(classes);
            }
            if !changed {
                assert!(broadcasts.is_empty(), "unchanged action woke engine or broadcast: {step}");
            }
            // 2.x enqueues Bot::SignalJob where this crate's hook leaves the engine its call (transient_data.rust_signal_calls).
            let (mut rows_before, mut rows_after) = (rows_before, rows_after);
            let calls = without_signal_calls(&mut rows_before);
            let after = without_signal_calls(&mut rows_after);
            if step["jobs"] == true && after.iter().any(|call| !calls.contains(call)) {
                let mut classes: Vec<Value> = response["job_classes"].as_array().cloned().unwrap_or_default();
                classes.extend(after.iter().filter(|call| !calls.contains(call)).map(|_| json!("Bot::SignalJob")));
                classes.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
                response["job_classes"] = json!(classes);
            }
            if step["jobs"] == true { if let Some(asked) = rust_tax_jobs(&other_before, &other_after) { response["tax_jobs"] = asked; } }
            response["action_snapshot"] = json!(true);
            response["rows_before"] = rows_before;
            response["rows_after"] = rows_after;
            response["other_rows_before"] = without_identity_record(other_before);
            response["other_rows_after"] = without_identity_record(other_after);
        }
        responses.push(response);
        pages_seen.push(browsers.get(step["client"].as_str().unwrap_or("main")).and_then(|b| b.page.clone()).unwrap_or_default());
    }
    drop(app);
    common::drop_mock_server(key_server).await;
    let mut bots = rows(dir, "bots", &BOT_COLUMNS);
    for bot in bots.as_array_mut().into_iter().flatten() {
        let Some(mut data) = bot["transient_data"].as_str().and_then(|t| serde_json::from_str::<Value>(t).ok()) else { continue };
        // 2.x enqueues a job where this crate leaves the engine its Rust-only request (a hook's call, a status line's wish).
        let taken = ["rust_signal_calls", deltabadger::engine::conditions::INFO_WANTED_KEY, deltabadger::engine::conditions::INFO_KEY].iter().filter(|key| data.as_object_mut().and_then(|d| d.shift_remove(**key)).is_some()).count();
        if taken > 0 { bot["transient_data"] = json!(data.to_string()); }
    }
    json!({ "responses": responses, "users": users(dir), "bots": bots })
}

/// Named divergence D-ACCOUNT-ID-READ (plan AF §3): a KuCoin or Binance key the check judged correct is read once more, for
/// the account it belongs to. Only that read is left out of this crate's transcript, and only right after that venue's
/// own key check; every other request is compared.
/// The one Alpaca account every key of the page scenarios reads (`run`'s key server).
const ALPACA_ACCOUNT: &str = "904837e3-3b76-47ec-b432-046db621571b";
/// Whose account read an Alpaca key save sends (D-ALPACA-IDENTITY-READ): the posted key's, or the installed key's of the
/// slot it replaces (read first because nothing had read it: #710 7a's Reconnect rule).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Read { Posted, Installed }
use Read::{Installed, Posted};
/// D-ALPACA-IDENTITY-READ (#710 slice 9): every recorded step that posts Alpaca credentials (tests/recorded/ grepped for
/// `api_key[key]` on an Alpaca exchange, form, JSON, bot sheet and wizard alike), with the account reads (GET /v2/account
/// on the paper host) it must send, in order. A form save's posted read is 2.x's own validation request, in its recording;
/// the JSON save's reads and every installed-key read are this build's own, taken out of the transcript only here.
const ALPACA_POSTS: &[(&str, usize, &[Read])] = &[
    ("settings_r2_json_key_create", 3, &[Posted, Installed]), ("settings_key_legacy_create", 3, &[Posted, Installed]),
    ("settings_key_legacy_replace", 3, &[Posted, Installed]), ("settings_key_legacy_revalidate", 3, &[Posted]),
    ("settings_key_save_read_only", 3, &[Posted, Installed]), ("settings_key_save_trading", 3, &[Posted, Installed]),
    ("settings_bot_key_save_placeholder", 3, &[Posted, Installed]),
    ("settings_sync_warning_bg", 3, &[Posted, Installed]), ("settings_sync_warning_cs", 3, &[Posted, Installed]), ("settings_sync_warning_da", 3, &[Posted, Installed]),
    ("settings_sync_warning_de", 3, &[Posted, Installed]), ("settings_sync_warning_el", 3, &[Posted, Installed]), ("settings_sync_warning_en", 3, &[Posted, Installed]),
    ("settings_sync_warning_es", 3, &[Posted, Installed]), ("settings_sync_warning_fr", 3, &[Posted, Installed]), ("settings_sync_warning_it", 3, &[Posted, Installed]),
    ("settings_sync_warning_nl", 3, &[Posted, Installed]), ("settings_sync_warning_pl", 3, &[Posted, Installed]), ("settings_sync_warning_pt", 3, &[Posted, Installed]),
    ("settings_sync_warning_ru", 3, &[Posted, Installed]), ("settings_sync_warning_sk", 3, &[Posted, Installed]), ("settings_sync_warning_sv", 3, &[Posted, Installed]),
    ("settings_key_csrf_read_only", 3, &[]), ("settings_key_csrf_trading", 3, &[]), ("settings_key_signed_out_save", 1, &[]),
    ("settings_key_incorrect", 3, &[Posted]), ("settings_key_failure", 3, &[Posted]), ("settings_key_positions_incorrect", 3, &[Posted]),
    ("settings_key_r9-no-cash", 3, &[Posted]), ("settings_key_r9-null-cash", 3, &[Posted]), ("settings_key_r9-unnamed-position", 3, &[Posted]),
    ("settings_bot_key_save_incorrect", 3, &[Posted]), ("settings_bot_key_save_failure", 3, &[Posted]),
    ("wizard_create_alpaca", 6, &[Posted]), ("wizard_create_alpaca", 7, &[Posted]),
    // wizard_index_alpaca_key and wizard_index_top_alpaca post Alpaca keys too, but are retired from replay
    // (RETIRED_INDEX_WIZARD): wizard_index_top_alpaca's key post is walked by index_in_wizard_both_orders_create_the_bots_v2_created,
    // whose step names its reads (`alpaca_reads`); wizard_index_alpaca_key runs nowhere.
];
/// The account reads step `step` of `scenario` must send: its own `alpaca_reads` (a walk's), else its ALPACA_POSTS entry.
fn alpaca_identity_reads(scenario: &str, index: usize, step: &Value) -> Option<Vec<Read>> {
    if let Some(reads) = step["alpaca_reads"].as_array() {
        return Some(reads.iter().map(|r| match r.as_str() { Some("posted") => Posted, Some("installed") => Installed, other => panic!("alpaca_reads: {other:?}") }).collect());
    }
    ALPACA_POSTS.iter().find(|(name, n, _)| *name == scenario && *n == index).map(|(_, _, reads)| reads.to_vec())
}
/// The decrypted key of the Alpaca trading slot (its tracker key too, D-ALPACA-ONE-KEY) before a step.
fn alpaca_slot_key(dir: &Path, cipher: &deltabadger::crypto::Cipher) -> Option<String> {
    let c = rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
    let key: Option<String> = rusqlite::OptionalExtension::optional(c.query_row("SELECT k.key FROM api_keys k JOIN exchanges e ON e.id = k.exchange_id \
        WHERE e.type = 'Exchanges::Alpaca' AND k.key_type = 0 ORDER BY k.id LIMIT 1", [], |r| r.get(0))).unwrap();
    key.map(|k| cipher.decrypt(&k).unwrap())
}
/// D-ALPACA-IDENTITY-READ: the step's account reads are exactly `reads` (present, once each, in order, each with its key's
/// header, on the paper host), and none but the listed steps posts Alpaca credentials. This build's own reads (a JSON
/// save's, an installed key's) are then taken out; 2.x's validation request stays and is compared with its recording.
fn without_alpaca_identity_reads(scenario: &str, index: usize, step: &Value, reads: Option<Vec<Read>>, installed: Option<&str>, sent: Vec<wiremock::Request>) -> Vec<wiremock::Request> {
    let account = |r: &wiremock::Request| r.method.as_str() == "GET" && r.url.path().ends_with("alpaca.markets/v2/account");
    let key = |r: &wiremock::Request| r.headers.get("APCA-API-KEY-ID").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    let posted = step["form"]["api_key[key]"].as_str().map(str::to_string)
        .or_else(|| step["json"].as_str().and_then(|j| serde_json::from_str::<Value>(j).ok()).and_then(|j| j["api_key"]["key"].as_str().map(str::to_string)));
    let Some(reads) = reads else {
        assert!(!posted.as_ref().is_some_and(|p| sent.iter().any(|r| account(r) && &key(r) == p)), "{scenario} step {index} posts Alpaca credentials: list it in ALPACA_POSTS");
        return sent;
    };
    let want: Vec<String> = reads.iter().map(|r| match r { Posted => posted.clone(), Installed => installed.map(str::to_string) }
        .unwrap_or_else(|| panic!("{scenario} step {index}: no {r:?} key"))).collect();
    let got: Vec<String> = sent.iter().filter(|r| account(r)).map(|r| { assert!(r.url.path().starts_with("/paper-api.alpaca.markets/"), "{scenario} step {index}: {}", r.url); key(r) }).collect();
    assert_eq!(got, want, "D-ALPACA-IDENTITY-READ: {scenario} step {index}'s account reads ({reads:?})");
    // This build's own reads, by position in the step's full request list: the JSON save sends nothing but them; a form save
    // sends 2.x's validation requests first, then the installed key's read, last (nothing between, nothing after).
    let json = step["path"].as_str().is_some_and(|p| p.ends_with("/api/api_keys"));
    let mut n = 0;
    let own: Vec<bool> = sent.iter().map(|r| {
        if !account(r) { return false; }
        let own = json || reads[n] == Installed;
        n += 1;
        own
    }).collect();
    let first_own = own.iter().position(|o| *o).unwrap_or(own.len());
    assert!(own[first_own..].iter().all(|o| *o), "D-ALPACA-IDENTITY-READ: {scenario} step {index}: this build's reads come after every recorded request: {:?}",
            sent.iter().map(|r| format!("{} {}", r.url.path(), key(r))).collect::<Vec<_>>());
    sent.into_iter().zip(own).filter(|(_, own)| !own).map(|(r, _)| r).collect()
}

/// D-ACCOUNT-ID-READ (#710 slice 9, Bybit review r1 #2): the recorded replacements of an unread KuCoin or Binance key. A key
/// whose own account read fails never takes an account an unread key of it would decide, so these scenarios' keys answer
/// their account reads, all with one account per venue: the posted key is read, then the installed key it replaces (rule
/// Q1), and the replacement stays in place as 2.x made it. Each listed step sends exactly these reads, in this order (the
/// keys their headers name); no other step of these scenarios sends one.
const IDENTITY_POSTS: &[(&str, usize, &[&str])] = &[
    ("settings_venue_key_kucoin_legacy_replace", 3, &["kucoin-correct", "kucoin-key"]),
    ("settings_venue_key_binance_legacy_replace", 3, &["binance-correct", "binance-key"]),
    ("settings_venue_key_kucoin_replace", 4, &["kucoin-correct", "kucoin-key"]),
    ("settings_venue_key_binance_replace", 4, &["binance-correct", "binance-key"]),
    ("wizard_key_revalidate_on_get", 10, &["binance-correct", "binance-key"]),
];
/// The account reads of `IDENTITY_POSTS`' keys: one KuCoin account, one Binance account.
async fn mount_identity_reads(server: &wiremock::MockServer) {
    use wiremock::{matchers, Mock, ResponseTemplate};
    for key in ["kucoin-key", "kucoin-correct"] {
        Mock::given(matchers::method("GET")).and(matchers::path(format!("/api.kucoin.com{}", deltabadger::identity::KUCOIN_PATH))).and(matchers::header("KC-API-KEY", key))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"code": "200000", "data": {"uid": 165111215, "permission": "General,Spot"}}))).mount(server).await;
    }
    for key in ["binance-key", "binance-correct"] {
        Mock::given(matchers::method("GET")).and(matchers::path(format!("/api.binance.com{}", deltabadger::identity::BINANCE_PATH))).and(matchers::header("X-MBX-APIKEY", key))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"uid": 354937868, "balances": []}))).mount(server).await;
    }
}
/// `IDENTITY_POSTS`: a listed scenario's step sends exactly its listed account reads, in order, after every recorded request
/// of the step (the permission check); they are this build's own, taken out of the transcript. Any other scenario is left as it is.
fn without_listed_identity_reads(scenario: &str, index: usize, sent: Vec<wiremock::Request>) -> Vec<wiremock::Request> {
    if !IDENTITY_POSTS.iter().any(|(name, _, _)| *name == scenario) { return sent; }
    let read = |r: &wiremock::Request| r.method.as_str() == "GET"
        && [format!("/api.kucoin.com{}", deltabadger::identity::KUCOIN_PATH), format!("/api.binance.com{}", deltabadger::identity::BINANCE_PATH)].contains(&r.url.path().to_string());
    let key = |r: &wiremock::Request| ["KC-API-KEY", "X-MBX-APIKEY"].iter().find_map(|h| r.headers.get(*h)).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    let want: Vec<String> = IDENTITY_POSTS.iter().find(|(name, n, _)| *name == scenario && *n == index).map_or(vec![], |(_, _, keys)| keys.iter().map(|k| k.to_string()).collect());
    let got: Vec<String> = sent.iter().filter(|r| read(r)).map(key).collect();
    assert_eq!(got, want, "D-ACCOUNT-ID-READ: {scenario} step {index}'s account reads");
    // After the permission check: every other request the step sends comes before the first read.
    if let (Some(first), Some(last)) = (sent.iter().position(read), sent.iter().rposition(|r| !read(r))) {
        assert!(last < first, "D-ACCOUNT-ID-READ: {scenario} step {index} reads the accounts before {}", sent[last].url.path());
    }
    sent.into_iter().filter(|r| !read(r)).collect()
}

fn without_identity_reads(requests: Vec<Value>) -> Vec<Value> {
    let identity = |r: &Value| r["method"] == "GET" && ((r["host"] == "api.kucoin.com" && r["path"] == deltabadger::identity::KUCOIN_PATH)
                                                     || (r["host"] == "api.binance.com" && r["path"] == deltabadger::identity::BINANCE_PATH));
    let check = |r: &Value| (r["host"] == "api.kucoin.com" && ["/api/v1/orders/000000000000000000000000", "/api/v1/accounts"].contains(&r["path"].as_str().unwrap_or_default()))
                            || (r["host"] == "api.binance.com" && r["path"] == "/sapi/v1/account/apiRestrictions");
    // D-KUCOIN-HF-MODE: a KuCoin key is read for its account mode right after the check (UTA r1.9: whatever its verdict).
    let mode = |r: &Value| r["method"] == "GET" && r["host"] == "api.kucoin.com"
                           && [deltabadger::venue::kucoin_account::MODE, deltabadger::venue::kucoin_account::OPENED].contains(&r["path"].as_str().unwrap_or_default());
    let mut kept: Vec<Value> = vec![];
    for r in requests {
        if (identity(&r) || mode(&r)) && kept.last().is_some_and(|last| check(last) && last["host"] == r["host"]) { continue; }
        kept.push(r);
    }
    kept
}

/// Takes the cancels' re-read hand-offs (`rust_cancel_reread:`) out of app_configs, and counts them.
fn without_cancel_rereads(rows: &mut Value) -> usize {
    let Some(Value::Array(configs)) = rows.get_mut("app_configs") else { return 0 };
    let before = configs.len();
    configs.retain(|row| !row["key"].as_str().is_some_and(|k| k.starts_with(deltabadger::web::bot::cancel::REREAD)));
    before - configs.len()
}

/// What the account identity records (plan AF §2) is Rust's own state, as its tables are: its key's app_configs row is
/// left out of this crate's rows too, so an import or key check that records an identity is no forbidden write.
/// A setting a step wrote is encrypted afresh on each side: the `app_configs` rows of the action snapshots are compared as
/// AppConfig reads them (a plain value as itself), never as ciphertext.
fn settings_as_read(scenario: &Value, v2: &mut Value, rust: &mut Value) {
    let env = scenario["env"].as_object().cloned().unwrap_or_default();
    let keys = deltabadger::crypto::EncryptionKeys::resolve(&|name: &str| env.get(name).and_then(Value::as_str).map(str::to_string), scenario["secret_key_base"].as_str().unwrap())
        .expect("the scenario's encryption keys");
    let cipher = deltabadger::crypto::Cipher::new(&keys);
    for side in [v2, rust] {
        for answer in side["responses"].as_array_mut().into_iter().flatten() {
            for phase in ["other_rows_before", "other_rows_after"] {
                let rows = answer.get_mut(phase).and_then(|rows| rows.get_mut("app_configs")).and_then(Value::as_array_mut);
                for row in rows.into_iter().flatten() {
                    if let Some(text) = row["value"].as_str().map(str::to_string) { row["value"] = json!(cipher.decrypt(&text).unwrap_or(text)); }
                }
            }
        }
    }
}

fn without_identity_record(mut rows: Value) -> Value {
    if let Some(tables) = rows.as_object_mut() {
        for table in deltabadger::identity::TABLES { tables.remove(table); }
        // #710: when a key's credential was replaced (identity::credential_changed_key) is the identity record's too.
        if let Some(Value::Array(configs)) = tables.get_mut("app_configs") {
            configs.retain(|row| row["key"] != deltabadger::identity::KEY_CONFIG && !row["key"].as_str().is_some_and(|k| k.starts_with("rust_key_credential_changed:")));
        }
    }
    rows
}

#[test]
fn only_the_identity_read_after_a_correct_check_and_the_identity_record_are_left_out() {
    let r = |host: &str, method: &str, path: &str| json!({"method": method, "host": host, "path": path, "params": []});
    let kucoin = [r("api.kucoin.com", "DELETE", "/api/v1/orders/000000000000000000000000"), r("api.kucoin.com", "GET", "/api/v1/user/api-key")];
    assert_eq!(without_identity_reads(kucoin.to_vec()), kucoin[..1]);
    let moded = [kucoin[0].clone(), r("api.kucoin.com", "GET", deltabadger::venue::kucoin_account::MODE), r("api.kucoin.com", "GET", deltabadger::venue::kucoin_account::OPENED), kucoin[1].clone()];
    assert_eq!(without_identity_reads(moded.to_vec()), kucoin[..1], "the mode reads after a correct check");
    let binance = [r("api.binance.com", "GET", "/sapi/v1/account/apiRestrictions"), r("api.binance.com", "GET", "/api/v3/account")];
    assert_eq!(without_identity_reads(binance.to_vec()), binance[..1]);
    let alone = vec![r("api.kucoin.com", "GET", "/api/v1/user/api-key"), r("api.binance.com", "GET", "/api/v3/account"), kucoin[0].clone(), binance[1].clone()];
    assert_eq!(without_identity_reads(alone.clone()), alone, "an identity read anywhere else is still compared");
    let rows = json!({"app_configs": [{"id": 1, "key": deltabadger::identity::KEY_CONFIG}, {"id": 2, "key": "other"}], "exchange_accounts": [], "users": []});
    assert_eq!(without_identity_record(rows), json!({"app_configs": [{"id": 2, "key": "other"}], "users": []}));
}

/// Named divergence D-LOW-FUNDS-STATUS: a buying bot whose synced balances are low says "Low funds" before its countdown
/// (after "Market closed", joined by " · "), and that countdown loses `text-success`. Only those two are taken out of this
/// crate's page, and only together; every other line is compared. Returns how many were taken.
fn without_low_funds(body: &mut Value) -> usize {
    const LOCALES: [&str; 15] = ["en", "de", "fr", "it", "es", "pt", "nl", "pl", "ru", "bg", "el", "sv", "da", "cs", "sk"];
    let lows: Vec<String> = LOCALES.iter().map(|l| deltabadger::web::i18n::text(l, "bot.status.low_funds", &[])).collect();
    let Value::Array(lines) = body else { return 0 };
    let (mut taken, mut i) = (0, 1);
    while i < lines.len() {
        let line = lines[i].as_str().unwrap_or_default().to_string();
        let (indent, text) = line.split_at(line.len() - line.trim_start().len());
        let kept = lows.iter().find_map(|low| if text == format!("{low:?}") { Some(None) } else { text.strip_suffix(&format!(" · {low}\"")).map(|rest| Some(format!("{indent}{rest}\""))) });
        let div = lines[i - 1].as_str().unwrap_or_default();
        match kept {
            Some(kept) if div.contains("data-controller=\"countdown\"") && div.contains("class=\"bot-control__status__text \"") => {
                lines[i - 1] = json!(div.replace("class=\"bot-control__status__text \"", "class=\"bot-control__status__text text-success\""));
                match kept { Some(rest) => lines[i] = json!(rest), None => { lines.remove(i); } }
                taken += 1;
            }
            _ => {}
        }
        i += 1;
    }
    taken
}

/// Named divergence D-HIDDEN-BALANCES-STOPPED-INPUTS: with Hide balances on, 2.x posts a money input as a hidden field
/// whatever the bot's status; this build hides it only while the bot runs, so a stopped bot's amount stays editable. A
/// number input of this crate's page is taken back to 2.x's hidden twin only where 2.x's input of that name in the same place
/// (the k-th of its name) is exactly that twin (same indent, id, name and value). Returns how many were taken.
fn without_stopped_money_inputs(v2: &Value, ours: &mut Value) -> usize {
    let (Value::Array(theirs), Value::Array(lines)) = (v2, ours) else { return 0 };
    let attr = |line: &str, name: &str| line.split_once(&format!(" {name}=\"")).and_then(|(_, rest)| rest.split_once('"')).map(|(v, _)| v.to_string());
    let input = |line: &str| if line.trim_start().starts_with("<input ") { attr(line, "name") } else { None };
    // The k-th input of a name in this crate's page is paired with the k-th of that name in 2.x's.
    let mut twins: std::collections::HashMap<String, Vec<&str>> = std::collections::HashMap::new();
    for line in theirs.iter().filter_map(Value::as_str) { if let Some(name) = input(line) { twins.entry(name).or_default().push(line); } }
    let (mut seen, mut taken) = (std::collections::HashMap::<String, usize>::new(), 0);
    for line in lines.iter_mut() {
        let Some(text) = line.as_str() else { continue };
        let Some(name) = input(text) else { continue };
        let k = seen.entry(name.clone()).or_default();
        let theirs = twins.get(&name).and_then(|lines| lines.get(*k)).copied();
        *k += 1;
        if !text.contains(" type=\"number\"") { continue; }
        let Some(id) = attr(text, "id") else { continue };
        let indent = &text[..text.len() - text.trim_start().len()];
        let value = attr(text, "value").map(|v| format!(" value=\"{v}\"")).unwrap_or_default();
        let twin = format!("{indent}<input id=\"{id}\" name=\"{name}\" type=\"hidden\"{value}>");
        if theirs == Some(twin.as_str()) { *line = json!(twin); taken += 1; }
    }
    taken
}

#[test]
fn only_a_stopped_bots_money_input_is_taken_back_to_its_hidden_twin() {
    let hidden = "  <input id=\"a\" name=\"b[quote_amount]\" type=\"hidden\" value=\"50\">";
    let shown = "  <input class=\"numeric-input\" id=\"a\" name=\"b[quote_amount]\" size=\"2\" type=\"number\" value=\"50\">";
    let mut ours = json!([shown]);
    assert_eq!((without_stopped_money_inputs(&json!([hidden]), &mut ours), &ours), (1, &json!([hidden])));
    // Another value, or 2.x showing the input too, is still compared.
    for theirs in [hidden.replace("50", "60"), shown.to_string()] {
        let mut ours = json!([shown]);
        assert_eq!(without_stopped_money_inputs(&json!([theirs]), &mut ours), 0);
        assert_eq!(ours, json!([shown]));
    }
    // Inputs pair by their place among those of the same name.
    let mut ours = json!([shown, shown]);
    assert_eq!((without_stopped_money_inputs(&json!([shown, hidden]), &mut ours), &ours), (1, &json!([shown, hidden])));
}

#[test]
fn only_the_low_funds_prefix_and_its_colour_are_left_out() {
    let div = |class: &str| format!("    <div class=\"{class}\" data-controller=\"countdown\">");
    let v2 = json!([div("bot-control__status__text text-success"), "      <div style=\"display: inline-block; min-width: 9em;\">"]);
    let mut ours = json!([div("bot-control__status__text "), "      \"Low funds\"", "      <div style=\"display: inline-block; min-width: 9em;\">"]);
    assert_eq!((without_low_funds(&mut ours), &ours), (1, &v2));
    let closed = |text: &str| json!([div("bot-control__status__text text-success"), format!("      \"{text}\""), "      <div>"]);
    let mut ours = closed("Market closed · Wenig Guthaben");
    ours[0] = json!(div("bot-control__status__text "));
    assert_eq!((without_low_funds(&mut ours), &ours), (1, &closed("Market closed")));
    // The text alone (a retrying bar keeps no colour) or the colour alone is still compared.
    for mut alone in [json!([div("bot-control__status__text "), "      \"Next try\""]), json!([div("bot-control__status__text text-success"), "      \"Low funds\""])] {
        let before = alone.clone();
        assert_eq!((without_low_funds(&mut alone), &alone), (0, &before));
    }
}

/// Named divergence D-SPLIT-BOT-MENU: a splittable bot's menu has a Split item (the split modal for that bot), which 2.x's
/// menu does not. Only that item, with the whitespace before it, is taken out of this crate's page; returns how many.
/// D-LIST-TICKER-SMALL: every scrollable asset list (the search rows, the picked assets, the index rows and tiles) draws its
/// tickers small; 2.x's never carry `ticker--small` (no recording has it), so the class alone comes off ours.
fn without_small_tickers(body: &mut Value) -> usize {
    let Value::Array(lines) = body else { return 0 };
    let mut taken = 0;
    for line in lines.iter_mut() {
        let Some(text) = line.as_str().filter(|t| t.contains(" ticker--small")) else { continue };
        taken += 1;
        *line = json!(text.replace(" ticker--small", ""));
    }
    taken
}

fn without_split_item(body: &mut Value) -> usize {
    let Value::Array(lines) = body else { return 0 };
    let (mut taken, mut i) = (0, 0);
    while i < lines.len() {
        let line = lines[i].as_str().unwrap_or_default();
        let split = line.trim_start().starts_with("<a ") && attr(line, "class").as_deref() == Some("dropdown__item") && attr(line, "data-turbo-frame").as_deref() == Some("modal")
            && attr(line, "href").is_some_and(|href| href.split_once("/bots/split/new?ids%5B%5D=").is_some_and(|(locale, id)| locale.len() <= 3 && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())));
        if !split { i += 1; continue; }
        let end = subtree_end(lines, i);
        let start = if i > 0 && is_space(&lines[i - 1]) { i - 1 } else { i };
        lines.drain(start..end);
        taken += 1;
        i = start;
    }
    taken
}

/// Named divergence D-LIQUIDATION-ONE-LINE: a basket or index bot's page has a `<tbody id="orders_selling_<bot>">` before the
/// feed (its "Selling …" rows) and a hidden `#selling_state_<bot>` the Sell links read; 2.x has neither. Only those two
/// subtrees, with the whitespace before each, are taken out of this crate's page; returns how many.
fn without_selling_targets(body: &mut Value) -> usize {
    let Value::Array(lines) = body else { return 0 };
    let (mut taken, mut i) = (0, 0);
    while i < lines.len() {
        let line = lines[i].as_str().unwrap_or_default().trim_start();
        let id = attr(line, "id").unwrap_or_default();
        let target = (line.starts_with("<tbody ") && id.strip_prefix("orders_selling_").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())))
            || (line.starts_with("<div ") && id.strip_prefix("selling_state_").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())));
        if !target { i += 1; continue; }
        let end = subtree_end(lines, i);
        let start = if i > 0 && is_space(&lines[i - 1]) { i - 1 } else { i };
        lines.drain(start..end);
        taken += 1;
        i = start;
    }
    taken
}

#[test]
fn only_the_selling_targets_are_left_out() {
    let v2 = json!(["    <tbody id=\"orders_list\">", "    </tbody>"]);
    let mut ours = json!(["    \" \"", "    <tbody id=\"orders_selling_7\">", "    </tbody>", "    <tbody id=\"orders_list\">", "    </tbody>"]);
    assert_eq!((without_selling_targets(&mut ours), &ours), (1, &v2));
    let v2 = json!(["  <div class=\"columns\">", "  </div>"]);
    let mut ours = json!(["  <div class=\"columns\">", "    \" \"", "    <div data-assets=\"[]\" data-blocked=\"false\" hidden=\"\" id=\"selling_state_7\">", "    </div>", "  </div>"]);
    assert_eq!((without_selling_targets(&mut ours), &ours), (1, &v2));
    // The attributes go in the shared normalizer, so every 2.x comparison drops them.
    assert_eq!(html::normalize(r#"<div class="columns" data-controller="bot--selling"><a class="rbutton" data-bot--selling-target="sell" data-asset="3" href="/x">Sell</a><i data-asset="4"></i></div>"#),
               html::normalize(r#"<div class="columns"><a class="rbutton" href="/x">Sell</a><i data-asset="4"></i></div>"#));
    for other in [r#"    <tbody id="orders_list">"#, r#"    <div id="selling_state_x">"#, r#"    <tr id="orders_selling_7">"#] {
        let mut kept = json!([other, "    </tbody>"]);
        let before = kept.clone();
        assert_eq!((without_selling_targets(&mut kept), &kept), (0, &before), "{other}");
    }
}

/// Named divergence D-JOBS-SETTINGS-LINK (A25): the admin's Settings has a Jobs row last in its Instance section, a link to
/// this build's /jobs page; 2.x links nowhere to its dashboard. Only that row, with the whitespace before it, is taken out
/// of this crate's page; returns how many.
fn without_jobs_row(body: &mut Value) -> usize {
    let Value::Array(lines) = body else { return 0 };
    let (mut taken, mut i) = (0, 0);
    while i < lines.len() {
        let line = lines[i].as_str().unwrap_or_default();
        let jobs = line.trim_start().starts_with("<div ") && attr(line, "id").as_deref() == Some("jobs") && attr(line, "class").as_deref() == Some("sitem");
        if !jobs { i += 1; continue; }
        let end = subtree_end(lines, i);
        let start = if i > 0 && is_space(&lines[i - 1]) { i - 1 } else { i };
        lines.drain(start..end);
        taken += 1;
        i = start;
    }
    taken
}

/// Named divergence D-ALERT-SETTINGS-ROW (#878): the account page has a "Bot alert emails" section, its heading and its
/// three switch frames (`email_alert_*`); 2.x has none. Each frame and the heading right before the first, with the
/// whitespace before each, are taken out of this crate's page; returns how many sections.
fn without_email_alerts(body: &mut Value) -> usize {
    let Value::Array(lines) = body else { return 0 };
    let (mut taken, mut i) = (0, 0);
    let frame = |l: &Value| l.as_str().is_some_and(|l| l.trim_start().starts_with("<turbo-frame ") && attr(l, "id").is_some_and(|id| id.starts_with("email_alert_")));
    while i < lines.len() {
        if !frame(&lines[i]) { i += 1; continue; }
        let mut start = if i > 0 && is_space(&lines[i - 1]) { i - 1 } else { i };
        // The heading closes just before the first frame: from its `<h3 class="sheet__heading">` to its `</h3>`.
        if let Some(h3) = (0..start).rev().find(|&j| lines[j].as_str().is_some_and(|l| l.trim_start().starts_with("<h3 ") && attr(l, "class").as_deref() == Some("sheet__heading"))) {
            if subtree_end(lines, h3) == start { start = if h3 > 0 && is_space(&lines[h3 - 1]) { h3 - 1 } else { h3 }; taken += 1; }
        }
        let mut end = subtree_end(lines, i);
        while end < lines.len() && (frame(&lines[end]) || (is_space(&lines[end]) && lines.get(end + 1).is_some_and(frame))) {
            end = if is_space(&lines[end]) { end + 1 } else { subtree_end(lines, end) };
        }
        lines.drain(start..end);
        i = start;
    }
    taken
}

/// Named divergence D-MARKET-DATA-NO-SWITCH: the Market Data widget has no on/off switch (market data is on once a provider
/// is connected), so its frame's contents are this build's own, pinned in tests/settings.rs; the frame itself, and every
/// other line of the page, is still compared. Applied to both sides; returns how many frames were emptied.
fn without_market_data_contents(body: &mut Value) -> usize {
    let Value::Array(lines) = body else { return 0 };
    let (mut taken, mut i) = (0, 0);
    while i < lines.len() {
        let line = lines[i].as_str().unwrap_or_default();
        if !(line.trim_start().starts_with("<turbo-frame ") && attr(line, "id").as_deref() == Some("market_data_settings")) { i += 1; continue; }
        let end = subtree_end(lines, i);
        if end > i + 2 { lines.drain(i + 1..end - 1); }
        taken += 1;
        i += 2;
    }
    taken
}

/// Named divergence D-LOCALE-SELECT-SHOWS-PAGE: the language select marks the page's language (a `/de` page reads Deutsch),
/// where 2.x marked the saved one, so picking the saved language from a prefixed page was a no-op. Which option is selected
/// is this build's own, pinned in tests/settings.rs; the options themselves are still compared. Applied to both sides;
/// returns how many selects were read.
fn without_locale_selection(body: &mut Value) -> usize {
    let Value::Array(lines) = body else { return 0 };
    let mut taken = 0;
    for i in 0..lines.len() {
        let line = lines[i].as_str().unwrap_or_default();
        if !(line.trim_start().starts_with("<select ") && attr(line, "id").as_deref() == Some("user_locale")) { continue; }
        let end = subtree_end(lines, i);
        for option in &mut lines[i + 1..end] {
            if let Some(text) = option.as_str() { *option = json!(text.replace(" selected=\"selected\"", "")); }
        }
        taken += 1;
    }
    taken
}

#[test]
fn only_which_language_is_selected_is_left_out() {
    let mut page = json!(["  <select id=\"user_locale\" name=\"user[locale]\">", "    <option selected=\"selected\" value=\"en\">", "    </option>", "  </select>", "  <select id=\"user_time_zone\">", "    <option selected=\"selected\" value=\"UTC\">", "    </option>", "  </select>"]);
    assert_eq!(without_locale_selection(&mut page), 1);
    assert_eq!(page, json!(["  <select id=\"user_locale\" name=\"user[locale]\">", "    <option value=\"en\">", "    </option>", "  </select>", "  <select id=\"user_time_zone\">", "    <option selected=\"selected\" value=\"UTC\">", "    </option>", "  </select>"]));
}

#[test]
fn only_the_market_data_frames_contents_are_left_out() {
    let mut page = json!(["    <div>", "      <turbo-frame id=\"market_data_settings\">", "        <form class=\"sswitch\">", "        </form>", "      </turbo-frame>", "      <div id=\"other\">", "      </div>", "    </div>"]);
    assert_eq!(without_market_data_contents(&mut page), 1);
    assert_eq!(page, json!(["    <div>", "      <turbo-frame id=\"market_data_settings\">", "      </turbo-frame>", "      <div id=\"other\">", "      </div>", "    </div>"]));
    let mut other = json!(["      <turbo-frame id=\"api_keys\">", "        <div>", "        </div>", "      </turbo-frame>"]);
    let before = other.clone();
    assert_eq!((without_market_data_contents(&mut other), &other), (0, &before));
}

#[test]
fn only_the_email_alert_section_is_left_out() {
    let frame = |a: &str| [format!("  <turbo-frame class=\"sitem\" id=\"email_alert_{a}\">"), "    \"Low funds\"".into(), "  </turbo-frame>".into()];
    let mut ours = vec![json!("  </turbo-frame>"), json!("  \" \""), json!("  <h3 class=\"sheet__heading\">"), json!("    \"Bot alert emails\""), json!("  </h3>")];
    for a in ["low_funds", "bot_errors", "bot_stopped"] { ours.push(json!("  \" \"")); ours.extend(frame(a).map(Value::from)); }
    ours.extend([json!("  \" \""), json!("  <h3 class=\"sheet__heading\">"), json!("    \"Instance\""), json!("  </h3>")]);
    let mut ours = Value::Array(ours);
    let v2 = json!(["  </turbo-frame>", "  \" \"", "  <h3 class=\"sheet__heading\">", "    \"Instance\"", "  </h3>"]);
    assert_eq!((without_email_alerts(&mut ours), &ours), (1, &v2));
    // Another frame, and a heading not followed by an alert frame, are still compared.
    let mut other = json!(["  <h3 class=\"sheet__heading\">", "    \"Bots\"", "  </h3>", "  <turbo-frame class=\"sitem\" id=\"advanced_bots\">", "  </turbo-frame>"]);
    let before = other.clone();
    assert_eq!((without_email_alerts(&mut other), &other), (0, &before));
}

#[test]
fn only_the_settings_jobs_row_is_left_out() {
    let v2 = json!(["      </turbo-frame>", "      \" \"", "    </div>"]);
    let mut ours = json!(["      </turbo-frame>", "      \" \"", "      <div class=\"sitem\" id=\"jobs\">", "        \" \"", "        <div class=\"srow\">", "          \"Jobs\"",
                          "        </div>", "      </div>", "      \" \"", "    </div>"]);
    assert_eq!((without_jobs_row(&mut ours), &ours), (1, &v2));
    // Another sitem, or a jobs id on anything but an sitem, is still compared.
    for other in [r#"      <div class="sitem" id="app_update">"#, r#"      <div class="srow" id="jobs">"#] {
        let mut ours = json!(["      \" \"", other, "      </div>"]);
        let before = ours.clone();
        assert_eq!((without_jobs_row(&mut ours), &ours), (0, &before), "{other}");
    }
}

/// D-SHEET-EVERYWHERE: every wizard is the sheet, so no template, source or script draws the old full-page dialog, its
/// progress bar or its sentence.
#[test]
fn no_template_or_source_draws_the_old_wizard_dialog() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut walk = vec![root.join("templates"), root.join("src"), root.join("web/javascript"), root.join("web/stylesheets")];
    while let Some(dir) = walk.pop() {
        for entry in std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()) {
            if entry.is_dir() { walk.push(entry); continue; }
            let Ok(text) = std::fs::read_to_string(&entry) else { continue };
            for old in ["dialogview", "process-progress", "conversational--bot-setup", "&--bot-setup", "full_page.html", "wizard/_progress.html"] {
                assert!(!text.contains(old), "{} names {old}", entry.display());
            }
        }
    }
}

/// This build's own tools: D-SPLIT-API's split_bots (under Control), D-V2-UNRECORDED-API's answer_unrecorded_order
/// (under Trade) and D-IMPORT-API's import_transactions_csv (under Control).
const OWN_TOOLS: [&str; 3] = ["split_bots", "answer_unrecorded_order", "import_transactions_csv"];

/// D-IMPORT-API: the manual's edits for the tracker import, each exactly as this build has it and as 2.x's reads.
const IMPORT_MANUAL: [(&str, &str); 6] = [
    ("; the tracker import also takes `multipart/form-data` for a fresh upload)", ")"),
    ("`idempotency_key_required`, `ambiguous_request`, `malformed` (an upload that cannot be read) |", "`idempotency_key_required` |"),
    ("`withdrawal_key_missing`, `account_inactive` |", "`withdrawal_key_missing` |"),
    ("`invalid_answer`, the tracker import's `no_file`, `malformed`, `unreadable`, `unknown_timezone`, `no_account_for_format`, `refused`, and", "`invalid_answer`, and"),
    ("\n| 503 | `busy` — every import slot is taken: retry after the seconds its Retry-After header names |", ""),
    ("\n| POST | `/tracker/import` | `import_transactions_csv` | The web's import. A fresh upload is `multipart/form-data`: one `file` part, optional `format` (`deltabadger`, `binance` or `kucoin`; read from the file's header when left out, and a file whose header names none is `422 unreadable`) and `filename` (the same as the part's); a Binance export's file name states its time zone. The answer is what was written (`imported`, `duplicates`, `skipped`, `destinations_written`), or a question (`upload`, `kind`, `lines`, `choices`, each with its `choice` handle, `kind`, `label` and `destinations`). Answer it with JSON `{upload, choice}`, or `{upload, cancel: true}`. Parameters come from the body only; any other member, or one given twice, is `400 ambiguous_request` |", ""),
];

/// IMPORT_MANUAL undone on this build's manual: each edit must be there once, exactly (the endpoint row whole).
/// D-API-INGREDIENTS (PLAN index-as-ingredient slice 7): the manual's index-ingredient edits, each (ours, 2.x's).
const INGREDIENTS_MANUAL: [(&str, &str); 5] = [
    (r#"`invalid_basket`, `invalid_indexes`, `use_create_index_bot`, `index_not_offered`, `invalid_index`, "#,
     r#"`invalid_basket`, "#),
    (r#"members not named keep their weight, and a basket whose weights do not sum to 100 saves but cannot start. A basket's indexes: `add_index`, `remove_index`, `change_index` (`{from, to}`) or `ungroup_index` (an index id, or `*` for every one), one per call, and `index_groups` (see "Index ingredients" below) |"#,
     r#"members not named keep their weight, and a basket whose weights do not sum to 100 saves but cannot start |"#),
    (r#"Optional `?status=` filter; a basket holding an index also lists its `ingredients` and `members`, as `/bots/:id` does |"#,
     r#"Optional `?status=` filter |"#),
    (r#"`weighting: market_cap`, and optional `indexes` beside the assets or instead of them — index ids from `/indices`, as `["top-coins"]`, `[{id, allocation}]` or `"top-coins:50"`, weighted together with the assets (one index alone is 422 `use_create_index_bot`); or `base_asset` and `second_base_asset"#,
     r#"`weighting: market_cap`; or `base_asset` and `second_base_asset"#),
    (r#"### Index ingredients

A basket bot can hold indexes beside its assets (ids from `GET /indices`). `POST /bots` takes them as `indexes`, and
`PATCH /bots/:id` adds, removes, changes and ungroups them with the bot page's own choices and refusals. Each index has
its own settings in `index_groups`, by index id: `weight` (percent, as `allocations`), `num_coins` (how many of its assets
to hold) and `allocation_flattening` (0 = market cap, 1 = equal), e.g. `{"index_groups": {"top-coins": {"weight": 40}}}`.
Only the fields you pass change. `ungroup_index` is the page's Custom allocation: the index becomes its current members as
plain assets, at their current shares. A bot shown as an index bot that is still stored as one (it converts at its next
start) takes none of these. Reads of a basket holding an index add `ingredients` (its assets, then its indexes, each index
with `id`, `name`, `allocation`, `num_coins`, `hold_all`, `allocation_flattening` and the `members` it currently
contributes) and `members` (every asset it trades now, with `asset_id`, `ticker_id` and `allocation`); shares are in
percent.

### Several accounts on one exchange
"#,
     r#"### Several accounts on one exchange
"#),
];
fn without_ingredients_manual(text: &str) -> Result<String, String> {
    let mut out = text.to_string();
    for (ours, theirs) in INGREDIENTS_MANUAL {
        let at = out.find(ours).ok_or_else(|| format!("D-API-INGREDIENTS: the manual no longer has {ours:?}"))?;
        if out[at + 1..].contains(ours) { return Err(format!("D-API-INGREDIENTS: the manual has {ours:?} twice")); }
        out.replace_range(at..at + ours.len(), theirs);
    }
    Ok(out)
}

#[test]
fn the_ingredients_manual_edits_are_undone_exactly() {
    let manual = deltabadger::web::settings::api::MANUAL;
    let v2 = without_ingredients_manual(manual).unwrap();
    assert!(!v2.contains("index_groups") && !v2.contains("use_create_index_bot") && !v2.contains("### Index ingredients"), "every edit undone");
    assert!(without_ingredients_manual(&v2).is_err(), "an edit that is gone is an error");
}

/// D-KNOWN-PRICE-READ-ONLY: the manual's edits for the price a row already has, each (ours, 2.x's).
const KNOWN_PRICE_MANUAL: [(&str, &str); 2] = [
    ("`venue_valued`, `price_pending`, `price_known`, `price_unresolved`, ", "`venue_valued`, `price_pending`, "),
    (" never waits. Only a missing price can be typed: a row the tracker already prices (cash, a fee's trades, the cash of the trade it belongs to, our daily close) refuses one with `price_known`, and a price typed there before stays until cleared. While the tracker cannot read the account's history, which coin a row is cannot be told and a price is refused with `price_unresolved` |", " never waits |"),
];
fn without_known_price_manual(text: &str) -> Result<String, String> {
    let mut out = text.to_string();
    for (ours, theirs) in KNOWN_PRICE_MANUAL {
        let at = out.find(ours).ok_or_else(|| format!("D-KNOWN-PRICE-READ-ONLY: the manual no longer has {ours:?}"))?;
        if out[at + 1..].contains(ours) { return Err(format!("D-KNOWN-PRICE-READ-ONLY: the manual has {ours:?} twice")); }
        out.replace_range(at..at + ours.len(), theirs);
    }
    Ok(out)
}

fn without_import_manual(text: &str) -> Result<String, String> {
    let mut out = text.to_string();
    for (ours, theirs) in IMPORT_MANUAL {
        let at = out.find(ours).ok_or_else(|| format!("D-IMPORT-API: the manual no longer has {ours:?}"))?;
        if out[at + 1..].contains(ours) { return Err(format!("D-IMPORT-API: the manual has {ours:?} twice")); }
        out.replace_range(at..at + ours.len(), theirs);
    }
    Ok(out)
}

#[test]
fn the_import_manual_edits_are_undone_exactly() {
    let manual = deltabadger::web::settings::api::MANUAL;
    let v2 = without_import_manual(manual).unwrap();
    assert!(!v2.contains("import_transactions_csv") && !v2.contains("account_inactive") && !v2.contains("| 503 |"), "every edit undone");
    assert_eq!(v2.lines().count(), manual.lines().count() - 2, "the endpoint row and the 503 row");
    assert!(without_import_manual(&v2).is_err(), "an edit that is gone is an error");
    // Branch review r1 #11: the endpoint row is pinned whole: one that lost its instructions is no allowance.
    let cut = manual.replace("Answer it with JSON `{upload, choice}`, or `{upload, cancel: true}`. ", "");
    assert!(cut != manual && without_import_manual(&cut).is_err(), "a cut endpoint row");
}

/// Named divergences D-SPLIT-API and D-V2-UNRECORDED-API in Settings: each OWN_TOOLS switch is taken out of this
/// crate's page with the whitespace before it, and its entry out of the rows a write stored (the owner's switches, a
/// client's grant). Returns how many switches were taken.
fn without_split_tool(answer: &mut Value) -> usize {
    let mut taken = 0;
    if let Some(Value::Array(lines)) = answer.get_mut("body") {
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i].as_str().unwrap_or_default();
            if !(line.trim_start().starts_with("<div ") && attr(line, "data-tool").is_some_and(|t| OWN_TOOLS.contains(&t.as_str()))) { i += 1; continue; }
            let end = subtree_end(lines, i);
            let start = if i > 0 && is_space(&lines[i - 1]) { i - 1 } else { i };
            lines.drain(start..end);
            taken += 1;
            i = start;
        }
    }
    for row in answer.get_mut("settings_rows").and_then(|rows| rows.get_mut("users")).and_then(Value::as_array_mut).into_iter().flatten() {
        for column in ["mcp_settings", "rest_settings"] {
            if let Some(tools) = row.get_mut(column).and_then(|v| v.get_mut("tool_permissions")).and_then(Value::as_object_mut) { for own in OWN_TOOLS { tools.shift_remove(own); } }
        }
    }
    for row in answer.get_mut("settings_rows").and_then(|rows| rows.get_mut("connected_clients")).and_then(Value::as_array_mut).into_iter().flatten() {
        for column in ["mcp_tools", "rest_tools"] {
            if let Some(tools) = row.get_mut(column).and_then(Value::as_array_mut) { tools.retain(|tool| !OWN_TOOLS.iter().any(|own| tool == own)); }
        }
    }
    taken
}

#[test]
fn only_the_split_tool_switch_and_its_stored_entry_are_left_out() {
    let row = |tool: &str| vec![json!("      \" \""), json!(format!("      <div class=\"srow srow--tool\" data-surface=\"mcp\" data-tool=\"{tool}\">")), json!("        \"x\""), json!("      </div>")];
    let v2: Vec<Value> = [row("unarchive_bot"), row("sync_tracker")].concat();
    let ours_body: Vec<Value> = [row("unarchive_bot"), row("split_bots"), row("sync_tracker"), row("answer_unrecorded_order")].concat();
    let mut ours = json!({ "body": ours_body,
        "settings_rows": { "users": [{ "mcp_settings": { "tool_permissions": { "delete_bot": true, "split_bots": true, "answer_unrecorded_order": false } }, "rest_settings": null }],
                           "connected_clients": [{ "mcp_tools": ["delete_bot", "split_bots", "answer_unrecorded_order"], "rest_tools": null }] } });
    assert_eq!(without_split_tool(&mut ours), 2);
    assert_eq!(ours, json!({ "body": v2, "settings_rows": { "users": [{ "mcp_settings": { "tool_permissions": { "delete_bot": true } }, "rest_settings": null }],
                                                              "connected_clients": [{ "mcp_tools": ["delete_bot"], "rest_tools": null }] } }));
}

#[test]
fn only_the_menus_split_item_is_left_out() {
    let item = |href: &str| json!(["      <a class=\"dropdown__item\" data-turbo-frame=\"modal\" href=\"/bots/7/edit\">", "        \"Rename\"", "      </a>", "      \" \"",
        format!("      <a class=\"dropdown__item\" data-turbo-frame=\"modal\" href=\"{href}\">"), "        \"Split\"", "      </a>", "      \" \"",
        "      <a class=\"dropdown__item\" data-turbo-frame=\"modal\" href=\"/bots/7/archive/edit\">", "        \"Archive\"", "      </a>"]);
    let v2 = json!(["      <a class=\"dropdown__item\" data-turbo-frame=\"modal\" href=\"/bots/7/edit\">", "        \"Rename\"", "      </a>", "      \" \"",
        "      <a class=\"dropdown__item\" data-turbo-frame=\"modal\" href=\"/bots/7/archive/edit\">", "        \"Archive\"", "      </a>"]);
    for href in ["/bots/split/new?ids%5B%5D=7", "/de/bots/split/new?ids%5B%5D=7"] {
        let mut ours = item(href);
        assert_eq!((without_split_item(&mut ours), &ours), (1, &v2), "{href}");
    }
    // Any other link, a split of several bots or one outside the menu, is still compared.
    for href in ["/bots/split/new?ids%5B%5D=7&ids%5B%5D=8", "/bots/split/new", "/bots/7/split/new?ids%5B%5D=7"] {
        let mut ours = item(href);
        let before = ours.clone();
        assert_eq!((without_split_item(&mut ours), &ours), (0, &before), "{href}");
    }
}

/// Named divergences D-PENDING-MARKET-HIDDEN and D-PENDING-MARKET-SETTING: a market order the venue has not finished
/// (unknown or open) is no row of this crate's log until it is final, and a scheduled or retrying bot holding one says
/// "Setting orders…" where 2.x shows its schedule. The grid seeds such rows (the recorded `history`, `engine_legs`,
/// `beyond_buys`, and the signal scenarios). Returns the pending market orders' ids, their bots', and the bots whose waiting rows
/// (Transaction.waiting) are all pending market orders, read from the seeded database.
fn pending_market(dir: &Path) -> (Vec<i64>, Vec<i64>, Vec<i64>) {
    let c = rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
    let sql = format!("SELECT id, bot_id FROM transactions WHERE {} ORDER BY id", deltabadger::web::bot::orders::PENDING_MARKET);
    let rows: Vec<(i64, i64)> = c.prepare(&sql).and_then(|mut s| s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()).unwrap_or_default();
    let mut bots: Vec<i64> = rows.iter().map(|(_, bot)| *bot).collect();
    bots.dedup();
    let sql = format!("SELECT bot_id FROM transactions WHERE status = 0 AND external_status IN (0, 1) GROUP BY bot_id HAVING MIN({}) = 1 ORDER BY bot_id", deltabadger::web::bot::orders::PENDING_MARKET);
    let waiting: Vec<i64> = c.prepare(&sql).and_then(|mut s| s.query_map([], |r| r.get(0))?.collect()).unwrap_or_default();
    (rows.into_iter().map(|(id, _)| id).collect(), bots, waiting)
}

/// Named divergences D-BROKERS-AS-VENUES and D-STOCKS-NO-GATE (plan IBKR B1): a stock broker is a venue like any other, with
/// our catalogue. This crate draws none of 2.x's broker-only surfaces: on Connect the "Stocks" heading, the IBKR row
/// (settings/widgets/_ibkr) and the Alpaca catalog form (settings/widgets/_stocks, `stocks_settings`); on the wizard's first
/// steps the stock activation notice (bots/wizard/_stock_activation_notice: an `assets-syncing` div holding only the
/// activation link or the "ask your admin" line); on the empty bots page that line's paragraph. Each goes from 2.x's page
/// with the whitespace before it, matched by its exact element and text in any locale; everything else is compared.
/// Returns how many elements were taken.
fn without_broker_gate(v2: &mut Value) -> usize {
    const LOCALES: [&str; 15] = ["en", "de", "fr", "it", "es", "pt", "nl", "pl", "ru", "bg", "el", "sv", "da", "cs", "sk"];
    let Value::Array(lines) = v2 else { return 0 };
    let texts: Vec<String> = LOCALES.iter().flat_map(|l| ["bot.setup.stocks_ask_admin", "bot.setup.stocks_activate_cta"].map(|key| deltabadger::web::i18n::text(l, key, &[])))
        .map(|text| format!("{text:?}").trim_matches('"').to_string()).collect();
    fn open<'a>(line: &'a Value, tag: &str) -> Option<&'a str> { line.as_str().map(str::trim_start).filter(|l| l.starts_with(&format!("<{tag} ")) || *l == format!("<{tag}>")) }
    // A text line is the node's collapsed text, quoted: the notice's own spaces around it aside.
    let says = |line: &Value| line.as_str().and_then(|l| l.trim().strip_prefix('"')?.strip_suffix('"')).is_some_and(|l| texts.iter().any(|t| l.trim() == t));
    let broker_row = |lines: &[Value], at: usize| open(&lines[at], "turbo-frame").is_some_and(|l| l.contains(" id=\"stocks_settings\""))
        || open(&lines[at], "div").is_some_and(|l| l.contains(" id=\"ibkr_settings\""));
    let (mut taken, mut i) = (0, 0);
    while i < lines.len() {
        let end = subtree_end(lines, i);
        let next = if lines.get(end).is_some_and(is_space) { end + 1 } else { end };
        let gone = broker_row(lines, i)
            // The heading goes with the rows under it, and only then.
            || open(&lines[i], "h3").is_some_and(|l| l == "<h3 class=\"sheet__heading sheet__heading--first\">") && next < lines.len() && broker_row(lines, next)
            || open(&lines[i], "div").is_some_and(|l| l == "<div class=\"assets-syncing\">") && match lines[i + 1..end - 1].iter().filter(|l| !is_space(l)).collect::<Vec<_>>()[..] {
                [text] => says(text),
                [link, text, _] => open(link, "a").is_some_and(|a| a.contains("/settings/connect\"")) && says(text),
                _ => false,
            }
            || open(&lines[i], "p").is_some_and(|l| l == "<p>") && end - i == 3 && says(&lines[i + 1]);
        if !gone { i += 1; continue; }
        let start = if i > 0 && is_space(&lines[i - 1]) { i - 1 } else { i };
        lines.drain(start..end);
        taken += 1;
        i = start;
    }
    taken
}

/// The value of attribute `name` on a normalized element line.
fn attr(line: &str, name: &str) -> Option<String> {
    line.split_once(&format!(" {name}=\"")).and_then(|(_, rest)| rest.split_once('"')).map(|(value, _)| value.to_string())
}

/// D-MOVE-TO-LABEL (3.0): the bot's exchange menu heads the exchanges it can move to with "Move to". 2.x's menu takes the
/// label before its first move button, in the page's locale.
fn with_move_to_label(v2: &mut Value) {
    let Value::Array(lines) = v2 else { return };
    let Some(at) = lines.iter().position(|l| l.as_str().map(str::trim_start).is_some_and(|l| l.starts_with("<button class=\"dropdown__item") && (l.contains("[exchange_id]\"") || l.contains("[account_id]\"")))) else { return };
    // A frame's answer has no `<html lang>`; its links carry the locale's prefix instead.
    let locale = lines.iter().find_map(|l| l.as_str()?.split("<html lang=\"").nth(1)?.split('"').next().map(str::to_string))
        .or_else(|| deltabadger::web::locale::LOCALES.iter().find(|l| lines.iter().any(|line| line.as_str().is_some_and(|line| line.contains(&format!("=\"/{l}/"))))).map(|l| l.to_string()))
        .unwrap_or_else(|| "en".into());
    let open = lines[at].as_str().unwrap_or_default();
    let indent = &open[..open.len() - open.trim_start().len()];
    let text = deltabadger::web::i18n::text(&locale, "bot.exchange_menu.move_to", &[]);
    let label = [format!("{indent}<p class=\"dropdown__item dropdown__item--label\">"), format!("{indent}  {text:?}"), format!("{indent}</p>"), format!("{indent}\" \"")];
    lines.splice(at..at, label.into_iter().map(Value::from));
}

fn is_space(line: &Value) -> bool { line.as_str().is_some_and(|l| l.trim() == "\" \"") }

/// D-PENDING-MARKET-HIDDEN on 2.x's order filters (one normalized subtree): the same
/// filters as BotHelper#order_filter_tabs and #default_order_filter draw them without the "waiting" tab — the option goes,
/// a default of "waiting" moves to the first tab still offered ("successful" when none is), and the control goes when
/// fewer than two named tabs remain. (A default of "waiting" means neither "all" nor "successful" was offered, so at most
/// "other" remains and the control always goes: no chip is left to move.) None when 2.x offered no "waiting" tab.
fn without_waiting_tab(v2: &[Value]) -> Option<Vec<Value>> {
    let mut lines = v2.to_vec();
    let default = attr(lines.first()?.as_str()?, "data-order-filter-default")?;
    let option = |l: &Value| l.as_str().filter(|l| l.trim_start().starts_with("<button ") && l.contains(" data-segmented-target=\"option\"")).and_then(|l| attr(l, "data-value"));
    let waiting = lines.iter().position(|l| option(l).as_deref() == Some("waiting"));
    if waiting.is_none() && default != "waiting" { return None; }
    if let Some(at) = waiting {
        let end = subtree_end(&lines, at);
        let start = if at > 0 && is_space(&lines[at - 1]) { at - 1 } else { at };
        lines.drain(start..end);
    }
    let offered: Vec<String> = lines.iter().filter_map(option).collect();
    if default == "waiting" {
        let moved = offered.first().map_or("successful", String::as_str);
        let head = lines[0].as_str()?.replace(" data-order-filter-default=\"waiting\"", &format!(" data-order-filter-default=\"{moved}\""));
        lines[0] = json!(head);
    }
    if offered.iter().filter(|value| *value != "all").count() < 2 {
        if let Some(at) = lines.iter().position(|l| l.as_str().is_some_and(|l| l.trim_start().starts_with("<div ") && attr(l, "class").is_some_and(|c| c.split(' ').any(|c| c == "segmented")))) {
            let end = subtree_end(&lines, at);
            // The whitespace on either side of the control is one text node once it has gone.
            let start = if at > 0 && is_space(&lines[at - 1]) && lines.get(end).is_some_and(is_space) { at - 1 } else { at };
            lines.drain(start..end);
        }
    }
    Some(lines)
}

/// The line after the subtree that opens at `lines[at]` (html::normalize closes an element at its own indent).
fn subtree_end(lines: &[Value], at: usize) -> usize {
    let open = lines[at].as_str().unwrap_or_default();
    let indent = &open[..open.len() - open.trim_start().len()];
    let name = open.trim_start().trim_start_matches('<').split([' ', '>']).next().unwrap_or_default();
    let close = format!("{indent}</{name}>");
    lines[at..].iter().position(|l| l.as_str() == Some(close.as_str())).map_or(lines.len(), |end| at + end + 1)
}

/// D-COND-FORMS-INDEX (strip): an index bot's rule forms (its price rule and spending cap), which 2.x's index bot does not
/// have, taken out of a normalized page with the whitespace before each; returns them, in page order. The rest of the page is
/// 2.x's; what was taken is held to the basket twin's forms (an_index_bots_rule_forms_are_its_basket_twins).
fn index_rules(body: &mut Value) -> Vec<Vec<Value>> {
    let Value::Array(lines) = body else { return vec![] };
    let (mut taken, mut i) = (vec![], 0);
    while i < lines.len() {
        let form = lines[i].as_str().is_some_and(|l| l.trim_start().starts_with("<form "));
        let end = if form { subtree_end(lines, i) } else { i + 1 };
        let rule = form && lines[i..end].iter().any(|l| l.as_str().is_some_and(|l| ["price_limited", "price_drop_limited", "moving_average_limited", "indicator_limited", "quote_amount_limited"].iter().any(|k| l.contains(&format!("name=\"bots_dca_index[{k}]\"")))));
        if !rule { i += 1; continue; }
        let start = if i > 0 && is_space(&lines[i - 1]) { i - 1 } else { i };
        taken.push(lines.drain(start..end).filter(|l| !is_space(l)).collect());
        i = start;
    }
    taken
}

/// D-COND-FORMS-SIGNAL (strip): a signal bot's rule forms (settings::signal_rules), which 2.x's signal bot does not have:
/// every `#signal-conditions` block taken out of a normalized page with the whitespace before it. Returns the first block's
/// forms in page order (the headings left out), None when the page has none. The rest of the page is 2.x's; what was
/// taken is held to the basket twins' forms (a_signal_bots_rule_forms_are_its_basket_twins).
fn signal_rules(body: &mut Value) -> Option<Vec<Vec<Value>>> {
    let Value::Array(lines) = body else { return None };
    let mut first = None;
    while let Some(at) = lines.iter().position(|l| l.as_str().is_some_and(|l| { let l = l.trim_start(); l.starts_with("<div ") && l.contains(" id=\"signal-conditions\"") })) {
        let end = subtree_end(lines, at);
        let start = if at > 0 && is_space(&lines[at - 1]) { at - 1 } else { at };
        let block: Vec<Value> = lines.drain(start..end).collect();
        if first.is_some() { continue; }
        let (mut forms, mut i) = (vec![], 0);
        while i < block.len() {
            if !block[i].as_str().is_some_and(|l| l.trim_start().starts_with("<form ")) { i += 1; continue; }
            let end = subtree_end(&block, i);
            forms.push(block[i..end].iter().filter(|l| !is_space(l)).cloned().collect());
            i = end;
        }
        first = Some(forms);
    }
    first
}

/// D-COND-FORMS-INDEX (twin): an index bot's rule forms are its basket twin's (the same members, the same rules, as 2.x
/// draws them) with the index bot's parameter key, and without the flip, which an index bot has no direction for
/// (conditions::support). The subject select offers the members, and a former member it still watches by its name; with
/// no rule on, it shows the default subject (D-IDX-SUBJECT-DEFAULT). The rest of each page is 2.x's (the grid compares it).
#[tokio::test(flavor = "current_thread")]
async fn an_index_bots_rule_forms_are_its_basket_twins() {
    let (_recording, rust_root, dirs) = recorded_grid("twin_index_,twin_basket_");
    // PAGES may select another part of the grid; the unfiltered gate always includes these scenarios.
    if !dirs.iter().any(|dir| dir.file_name().is_some_and(|n| n == "twin_index_member")) { return; }
    let last = |v: &Value| v["responses"].as_array().unwrap().last().unwrap()["body"].clone();
    let rust_forms = |name: &'static str| { let root = rust_root.path().join(name); async move { let mut body = last(&run(&root).await); index_rules(&mut body) } };
    let v2_body = |name: &str| {
        let dir = dirs.iter().find(|dir| dir.file_name().is_some_and(|n| n == name)).unwrap();
        let recorded: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("expected.json")).unwrap()).unwrap();
        let steps = scenario(dir)["steps"].clone();
        v2_answer(recorded["responses"].as_array().unwrap().last().unwrap(), steps.as_array().unwrap().last().unwrap())["body"].clone()
    };
    // The twin's price rule and cap forms, keyed for an index bot, its flip option gone.
    let mut twin: Vec<Vec<Value>> = vec![];
    let Value::Array(lines) = v2_body("twin_basket_member") else { panic!("the twin page is HTML") };
    let mut i = 0;
    while i < lines.len() {
        let form = lines[i].as_str().is_some_and(|l| l.trim_start().starts_with("<form "));
        let end = if form { subtree_end(&lines, i) } else { i + 1 };
        if form && lines[i..end].iter().any(|l| l.as_str().is_some_and(|l| ["price_limited", "price_drop_limited", "moving_average_limited", "indicator_limited", "quote_amount_limited"].iter().any(|k| l.contains(&format!("[{k}]\""))))) {
            let mut block: Vec<Value> = vec![];
            let mut j = i;
            while j < end {
                let line = lines[j].as_str().unwrap_or_default();
                if line.trim_start().starts_with("<option") && line.contains("value=\"flip\"") { j = subtree_end(&lines, j); continue; }
                if !is_space(&lines[j]) { block.push(json!(line.replace("bots_dca_multi_asset", "bots_dca_index"))); }
                j += 1;
            }
            twin.push(block);
        }
        i = end;
    }
    assert_eq!(twin.len(), 5, "the twin draws four trigger rules and a spending cap");
    assert!(twin[0].iter().any(|l| l.as_str().is_some_and(|l| l.contains("value=\"restrict\""))), "the twin's mode select is kept");
    let member = rust_forms("twin_index_member").await;
    assert_eq!(member, twin, "an index bot watching a member draws its basket twin's forms");
    // A former member is offered by name, selected; the rest of the price form and the cap are the twin's.
    let departed = rust_forms("twin_index_departed").await;
    assert_eq!(departed.len(), 5);
    assert_eq!(departed[4], twin[4], "the cap form");
    let text = departed[0].iter().map(|l| l.as_str().unwrap_or_default().to_string()).collect::<Vec<_>>().join("\n");
    assert!(text.contains("SOL (not in the index)"), "{text}");
    assert_eq!(departed[0].iter().filter(|l| l.as_str().is_some_and(|l| l.trim_start().starts_with("<option") && l.contains("selected"))).count(), 3, "one selected option in each of the three selects: {text}");
    // No rule on: the forms are drawn switched off, the default subject (BTC, the largest member) preselected, no flip.
    let off = rust_forms("twin_index_off").await;
    assert_eq!(off.len(), 5);
    let text = off[0].iter().map(|l| l.as_str().unwrap_or_default().to_string()).collect::<Vec<_>>().join("\n");
    assert!(!text.contains("value=\"flip\"") && text.contains("rule--inactive"), "{text}");
    let selected: Vec<&str> = off[0].iter().filter_map(|l| l.as_str()).filter(|l| l.trim_start().starts_with("<option") && l.contains("selected")).collect();
    let btc = rust_root.path().join("twin_index_off").join("production.sqlite3");
    let btc: i64 = rusqlite::Connection::open(btc).unwrap().query_row("SELECT t.id FROM tickers t JOIN assets a ON a.id = t.base_asset_id JOIN assets q ON q.id = t.quote_asset_id JOIN exchanges e ON e.id = t.exchange_id \
                                                                       WHERE a.symbol = 'BTC' AND q.symbol = 'EUR' AND e.name = 'Kraken'", [], |r| r.get(0)).unwrap();
    assert!(selected.iter().any(|l| l.contains(&format!("value=\"{btc}\""))), "{selected:?}");
}

/// D-COND-FORMS-SIGNAL (twin): a signal bot's rule forms are its one-asset basket twins' on the same pair (as 2.x draws
/// them): the buy side's price rule and the cap of the buying twin, the sell side's price rule of the selling twin, with the
/// signal bot's parameter key and without the flip (a signal bot has no direction to flip). The sell side's status line is
/// its own (D-INFO-SIDE: `settings-sell-price-limit-info`, the request naming the side). The rest of the page is 2.x's.
#[tokio::test(flavor = "current_thread")]
async fn a_signal_bots_rule_forms_are_its_basket_twins() {
    let (_recording, rust_root, dirs) = recorded_grid("twin_signal_");
    if !dirs.iter().any(|dir| dir.file_name().is_some_and(|n| n == "twin_signal_rules")) { return; }
    let last = |v: &Value| v["responses"].as_array().unwrap().last().unwrap()["body"].clone();
    let v2_body = |name: &str| {
        let dir = dirs.iter().find(|dir| dir.file_name().is_some_and(|n| n == name)).unwrap();
        let recorded: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("expected.json")).unwrap()).unwrap();
        let steps = scenario(dir)["steps"].clone();
        v2_answer(recorded["responses"].as_array().unwrap().last().unwrap(), steps.as_array().unwrap().last().unwrap())["body"].clone()
    };
    // The twins' forms of `switches`, keyed for a signal bot, the flip option gone.
    let twin = |name: &str, switches: &[&str]| -> Vec<Vec<Value>> {
        let Value::Array(lines) = v2_body(name) else { panic!("the twin page is HTML") };
        let (mut out, mut i) = (vec![], 0);
        while i < lines.len() {
            let form = lines[i].as_str().is_some_and(|l| l.trim_start().starts_with("<form "));
            let end = if form { subtree_end(&lines, i) } else { i + 1 };
            if form && lines[i..end].iter().any(|l| l.as_str().is_some_and(|l| switches.iter().any(|s| l.contains(&format!("[{s}]\""))))) {
                let mut block = vec![];
                let mut j = i;
                while j < end {
                    let line = lines[j].as_str().unwrap_or_default();
                    if line.trim_start().starts_with("<option") && line.contains("value=\"flip\"") { j = subtree_end(&lines, j); continue; }
                    if !is_space(&lines[j]) { block.push(json!(line.replace("bots_dca_multi_asset", "bots_signal"))); }
                    j += 1;
                }
                out.push(block);
            }
            i = end;
        }
        out
    };
    let mut expected = twin("twin_signal_basket_buy", &["price_limited", "price_drop_limited", "moving_average_limited", "indicator_limited", "quote_amount_limited"]);
    assert_eq!(expected.len(), 5, "the buying twin draws four trigger rules and a spending cap");
    let sell = twin("twin_signal_basket_sell", &["sell_price_limited", "sell_price_drop_limited", "sell_moving_average_limited", "sell_indicator_limited"]);
    assert_eq!(sell.len(), 4, "the selling twin draws four trigger rules");
    expected.extend(sell.into_iter().map(|form| form.into_iter().map(|l| json!(l.as_str().unwrap_or_default()
        .replace("id=\"settings-price-limit-info\"", "id=\"settings-sell-price-limit-info\"")
        .replace("id=\"settings-price-drop-limit-info\"", "id=\"settings-sell-price-drop-limit-info\"")
        .replace("id=\"settings-moving-average-limit-info\"", "id=\"settings-sell-moving-average-limit-info\"")
        .replace("id=\"settings-indicator-limit-info\"", "id=\"settings-sell-indicator-limit-info\"")
        .replace(r#"{\"bot_id\":1}"#, r#"{\"bot_id\":1,\"side\":\"selling\"}"#))).collect()));
    let mut body = last(&run(&rust_root.path().join("twin_signal_rules")).await);
    // Compared line by line, without the indent: the forms sit one level deeper here, inside their block.
    let trimmed = |forms: Vec<Vec<Value>>| -> Vec<Vec<String>> { forms.into_iter().map(|f| f.iter().map(|l| l.as_str().unwrap_or_default().trim().to_string()).collect()).collect() };
    let expected = trimmed(expected);
    let forms = trimmed(signal_rules(&mut body).expect("the signal page draws its rule forms"));
    assert_eq!(forms, expected, "a signal bot's rule forms are its basket twins'");
    let text = forms.concat().join("\n");
    assert!(!text.contains("value=\"flip\"") && !text.contains("_in_ticker_id"), "no flip, no subject: {text}");
}

/// The `id` of a `<tr>` line.
fn row_id(line: &Value) -> Option<String> {
    let line = line.as_str()?.trim_start();
    if !line.starts_with("<tr ") { return None; }
    line.split_once(" id=\"").and_then(|(_, rest)| rest.split_once('"')).map(|(id, _)| id.to_string())
}

/// Removes the row subtrees `remove` accepts, each with the whitespace text before it; returns the ids removed.
fn remove_rows(lines: &mut Vec<Value>, remove: &mut dyn FnMut(&str) -> bool) -> Vec<String> {
    let (mut removed, mut i) = (vec![], 0);
    while i < lines.len() {
        match row_id(&lines[i]) {
            Some(id) if remove(&id) => {
                let end = subtree_end(lines, i);
                let start = if i > 0 && lines[i - 1].as_str().is_some_and(|l| l.trim() == "\" \"") { i - 1 } else { i };
                lines.drain(start..end);
                removed.push(id);
                i = start;
            }
            _ => i += 1,
        }
    }
    removed
}

/// D-PENDING-MARKET-HIDDEN and D-PENDING-MARKET-SETTING, on one pair of normalized bodies: 2.x's rows of the pending
/// market orders `txs` go; where that left a feed page short, the rows this crate read on into in their place go too (as
/// many items as 2.x lost, only rows 2.x's page lacks), and both pages' next-page cursors are masked; the order filters
/// of a bot in `waiting_bots` (its waiting rows all pending market orders) are compared with 2.x's drawn without the
/// "waiting" tab (without_waiting_tab), byte for byte; a status bar of
/// a bot in `bots` that says "Setting orders…" here and not in 2.x is compared as 2.x drew it. Everything else is
/// compared. Returns how many rows and bars were taken.
fn without_pending_market(v2: &mut Value, rust: &mut Value, txs: &[i64], bots: &[i64], waiting_bots: &[i64]) -> usize {
    const LOCALES: [&str; 15] = ["en", "de", "fr", "it", "es", "pt", "nl", "pl", "ru", "bg", "el", "sv", "da", "cs", "sk"];
    let (Value::Array(theirs), Value::Array(ours)) = (v2, rust) else { return 0 };
    let ids: Vec<String> = txs.iter().flat_map(|id| [format!("transaction_{id}"), format!("timeline_transaction_{id}")]).collect();
    let removed = remove_rows(theirs, &mut |id| ids.iter().any(|t| t == id));
    let mut lost: Vec<String> = removed.iter().map(|id| id.trim_start_matches("timeline_").to_string()).collect();
    lost.dedup();
    let mut taken = lost.len();
    if !lost.is_empty() {
        let present: Vec<String> = theirs.iter().filter_map(row_id).collect();
        let item = |id: &str| id.trim_start_matches("timeline_").to_string();
        let (mut extra, budget) = (Vec::<String>::new(), lost.len());
        let spilled = remove_rows(ours, &mut |id| {
            let key = item(id);
            if present.iter().any(|p| p == id) || !(key.starts_with("transaction_") || key.starts_with("bot_activity_log_")) { return false; }
            if !extra.contains(&key) { if extra.len() == budget { return false; } extra.push(key); }
            true
        });
        taken += spilled.len();
        for lines in [&mut *theirs, &mut *ours] {
            for line in lines.iter_mut() {
                let Some(text) = line.as_str().filter(|l| l.trim_start().starts_with("<turbo-frame id=\"orders_pagination\" src=")) else { continue };
                if let Some((head, _)) = text.split_once(" src=\"") { *line = json!(format!("{head} src=\"[cursor]\">")); }
            }
        }
    }
    // The filter tabs: a "Scheduled" tab whose only rows are pending market orders is not offered here.
    let filters = |lines: &[Value]| lines.iter().enumerate().filter_map(|(i, l)| {
        let l = l.as_str()?;
        let bot = attr(l, "id")?.strip_prefix("order_filters_")?.rsplit('_').next()?.parse::<i64>().ok()?;
        (l.trim_start().starts_with("<div ") && waiting_bots.contains(&bot)).then_some(i)
    }).collect::<Vec<_>>();
    // From the last, so earlier positions stay put.
    for (r, o) in filters(theirs).into_iter().zip(filters(ours)).rev() {
        let (r_end, o_end) = (subtree_end(theirs, r), subtree_end(ours, o));
        if theirs[r..r_end] == ours[o..o_end] { continue; }
        if let Some(drawn) = without_waiting_tab(&theirs[r..r_end]).filter(|drawn| drawn[..] == ours[o..o_end]) {
            theirs.splice(r..r_end, drawn);
            taken += 1;
        }
    }
    let setting: Vec<String> = LOCALES.iter().map(|l| deltabadger::web::i18n::text(l, "bot.status.setting_orders", &[])).collect();
    for bot in bots {
        for kind in ["bots_dca_multi_asset", "bots_dca_index", "bots_signal"] {
            let open = format!(" id=\"status_bar_{kind}_{bot}\"");
            let starts = |lines: &[Value]| lines.iter().enumerate().filter(|(_, l)| l.as_str().is_some_and(|l| l.trim_start().starts_with("<div ") && l.contains(&open))).map(|(i, _)| i).collect::<Vec<_>>();
            let says = |lines: &[Value]| lines.iter().any(|l| l.as_str().is_some_and(|l| setting.iter().any(|s| l.contains(s.as_str()))));
            // From the last, so earlier positions stay put.
            for (r, o) in starts(theirs).into_iter().zip(starts(ours)).rev() {
                let (r_end, o_end) = (subtree_end(theirs, r), subtree_end(ours, o));
                if says(&ours[o..o_end]) && !says(&theirs[r..r_end]) {
                    let drawn: Vec<Value> = theirs[r..r_end].to_vec();
                    ours.splice(o..o_end, drawn);
                    taken += 1;
                }
            }
        }
    }
    taken
}

#[test]
fn only_pending_market_rows_their_spill_and_the_setting_bar_are_left_out() {
    let tr = |id: &str, text: &str| vec![json!(format!("    <tr id=\"{id}\">")), json!(format!("      \"{text}\"")), json!("    </tr>")];
    let page = |rows: Vec<Vec<Value>>, cursor: &str| {
        let mut lines = vec![json!("  <tbody id=\"orders_list\">")];
        for row in rows { lines.push(json!("    \" \"")); lines.extend(row); }
        lines.push(json!("    \" \""));
        lines.push(json!("  </tbody>"));
        lines.push(json!(format!("  <turbo-frame id=\"orders_pagination\" src=\"/bots/1.turbo_stream?before={cursor}\">")));
        lines.push(json!("  </turbo-frame>"));
        json!(lines)
    };
    // 2.x: the pending order 9 (both rows) on top, then 8 and 7, then the frame after 7; this crate: 8, 7 and 6.
    let mut v2 = page(vec![tr("timeline_transaction_9", "Open order to buy"), tr("transaction_9", "50"), tr("timeline_transaction_8", "Bought"), tr("bot_activity_log_7", "x")], "a");
    let mut rust = page(vec![tr("timeline_transaction_8", "Bought"), tr("bot_activity_log_7", "x"), tr("timeline_transaction_6", "Bought"), tr("transaction_6", "1")], "b");
    assert_eq!(without_pending_market(&mut v2, &mut rust, &[9], &[], &[]), 1 + 2);
    assert_eq!(v2, rust);
    // A row this crate shows that 2.x's page lacks is still compared when 2.x lost nothing; so is a limit order's row.
    let (mut v2, mut rust) = (page(vec![tr("transaction_5", "Open order to buy")], "a"), page(vec![], "a"));
    assert_eq!(without_pending_market(&mut v2, &mut rust, &[9], &[], &[]), 0);
    assert_ne!(v2, rust);
    // The bar: taken only for a listed bot that says "Setting orders…" here and not in 2.x.
    let bar = |text: &str| json!(["  <div class=\"bot-control__status\" id=\"status_bar_bots_dca_multi_asset_1\">", format!("    \" {text} \""), "  </div>"]);
    let (mut v2, mut rust) = (bar("Next order in"), bar("Setting orders…"));
    assert_eq!(without_pending_market(&mut v2, &mut rust, &[], &[2], &[]), 0, "not a listed bot");
    assert_eq!(without_pending_market(&mut v2, &mut rust, &[], &[1], &[]), 1);
    assert_eq!(v2, rust);
    let (mut v2, mut rust) = (bar("Next order in"), bar("Paused"));
    assert_eq!(without_pending_market(&mut v2, &mut rust, &[], &[1], &[]), 0, "any other difference is compared");
}

#[test]
fn only_the_waiting_tab_of_pending_market_orders_and_its_knock_on_are_left_out() {
    // 2.x's order filters partial as normalized: the default, then shared/segmented with the offered tabs, the first on.
    let filters = |default: &str, offered: &[&str]| {
        let mut lines = vec![json!(format!("  <div class=\"filters\" data-order-filter-default=\"{default}\" id=\"order_filters_bots_dca_multi_asset_1\">")), json!("    \" \"")];
        if !offered.is_empty() {
            lines.push(json!("    <div aria-label=\"All\" class=\"segmented segmented--fluid\" role=\"radiogroup\">"));
            for value in offered {
                let on = *value == default;
                lines.push(json!("      \" \""));
                lines.push(json!(format!("      <button aria-checked=\"{on}\" class=\"segmented__option{}\" data-segmented-target=\"option\" data-value=\"{value}\" role=\"radio\" tabindex=\"{}\" type=\"button\">", if on { " is-on" } else { "" }, if on { 0 } else { -1 })));
                lines.push(json!(format!("        \"{value}\"")));
                lines.push(json!("      </button>"));
            }
            lines.push(json!("      \" \""));
            lines.push(json!("    </div>"));
            lines.push(json!("    \" \""));
        }
        lines.push(json!("  </div>"));
        json!(lines)
    };
    let compare = |v2: Value, rust: Value, waiting_bots: &[i64]| {
        let (mut v2, mut rust) = (v2, rust);
        let taken = without_pending_market(&mut v2, &mut rust, &[9], &[1], waiting_bots);
        (taken, v2 == rust)
    };
    // Its waiting rows all pending market orders: the tab goes, the rest stays.
    assert_eq!(compare(filters("all", &["all", "successful", "waiting", "other"]), filters("all", &["all", "successful", "other"]), &[1]), (1, true));
    // A resting limit order waits too (the bot is not in waiting_bots): the tab is compared.
    assert_eq!(compare(filters("all", &["all", "successful", "waiting", "other"]), filters("all", &["all", "successful", "other"]), &[]), (0, false));
    // Two tabs: one named tab remains, so the control goes.
    assert_eq!(compare(filters("all", &["all", "successful", "waiting"]), filters("all", &[]), &[1]), (1, true));
    assert_eq!(compare(filters("all", &["all", "successful", "waiting"]), filters("all", &["all", "successful"]), &[1]), (0, false), "a control kept is a difference");
    // A default of "waiting" (balances hidden) moves to the next tab offered, or to "successful" when there is none.
    assert_eq!(compare(filters("waiting", &["waiting", "other"]), filters("other", &[]), &[1]), (1, true));
    assert_eq!(compare(filters("waiting", &["waiting", "other"]), filters("waiting", &[]), &[1]), (0, false), "the default must move");
    assert_eq!(compare(filters("waiting", &[]), filters("successful", &[]), &[1]), (1, true));
    // Any other tab, default or chip difference is still reported.
    assert_eq!(compare(filters("all", &["all", "successful", "waiting", "other"]), filters("all", &["all", "successful"]), &[1]), (0, false));
    assert_eq!(compare(filters("all", &["all", "successful", "waiting", "other"]), filters("successful", &["all", "successful", "other"]), &[1]), (0, false));
    assert_eq!(compare(filters("all", &["all", "successful", "other"]), filters("all", &["all", "other"]), &[1]), (0, false), "no waiting tab: compared");
}


/// Named divergence (as actions_*_label): 2.x writes a bot's label into its label stream as HTML; this crate writes it
/// as text. Where 2.x's label stream holds markup, this crate's must be one escaped text node; the rest is compared.
fn escaped_label(v2: &mut Value, rust: &Value) -> Result<(), String> {
    let Some(raw) = v2["body"].as_array() else { return Ok(()) };
    // The first stream (its opening line, its closing line), when it is the label's.
    let label = |lines: &[Value]| -> Option<(usize, usize)> {
        let start = lines.iter().position(|v| v.as_str().is_some_and(|s| s.trim().starts_with("<turbo-stream")))?;
        lines[start].as_str()?.contains("target=\"label_").then_some(())?;
        Some((start, start + lines[start..].iter().position(|v| v.as_str().is_some_and(|s| s.trim() == "</turbo-stream>"))?))
    };
    let Some((v2_start, v2_end)) = label(raw) else { return Ok(()) };
    // Markup inside 2.x's label: anything between its <template> and </template> that is a tag.
    if !raw[v2_start + 2..v2_end - 1].iter().any(|v| v.as_str().is_some_and(|s| s.trim().starts_with('<'))) { return Ok(()); }
    let ours = rust["body"].as_array().ok_or("Rust HTML")?;
    let (start, end) = label(ours).ok_or("this crate's answer has no label stream first")?;
    if end - start != 4 || !ours[start + 2].as_str().is_some_and(|text| text.trim().starts_with('"') && text.contains("<b>")) {
        return Err(format!("this crate's label is not the submitted text as one text node: {:?}", &ours[start..=end]));
    }
    let mut lines = raw.clone();
    lines.splice(v2_start..=v2_end, ours[start..=end].iter().cloned());
    v2["body"] = json!(lines);
    Ok(())
}

/// A rule a step created holds a token of its own on each side (BotSignal#generate_token: SecureRandom.urlsafe_base64(32)):
/// each new token must be 43 URL-safe base64 characters, and then reads as [random] in the rows and the pages.
fn without_new_tokens(run: &mut Value) -> Result<(), String> {
    let mut tokens = std::collections::BTreeSet::new();
    for response in run["responses"].as_array().into_iter().flatten() {
        for row in response["other_rows_after"]["bot_signals"].as_array().into_iter().flatten() {
            let Some(token) = row["token"].as_str() else { continue };
            if token.len() < 20 { continue; } // a grid's own (act-a, page-…)
            if token.len() != 43 || !token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') { return Err(format!("a rule's token is not urlsafe_base64(32): {token}")); }
            tokens.insert(token.to_string());
        }
    }
    fn mask(value: &mut Value, tokens: &std::collections::BTreeSet<String>) {
        match value {
            Value::String(text) => for token in tokens { if text.contains(token.as_str()) { *text = text.replace(token.as_str(), "[random]"); } },
            Value::Array(items) => for item in items { mask(item, tokens); },
            Value::Object(fields) => for item in fields.values_mut() { mask(item, tokens); },
            _ => {}
        }
    }
    mask(run, &tokens);
    Ok(())
}

/// The calls this crate's hook left the engine (`rust_signal_calls`), taken out of an action snapshot's bot rows: 2.x
/// keeps them as Bot::SignalJob rows in its queue database instead.
fn without_signal_calls(rows: &mut Value) -> Vec<Value> {
    let mut calls = vec![];
    for bot in rows["bots"].as_array_mut().into_iter().flatten() {
        if let Some(Value::Array(taken)) = bot["transient_data"].as_object_mut().and_then(|t| t.shift_remove("rust_signal_calls")) { calls.extend(taken); }
    }
    calls
}

/// The recorded wizard's key checks, answered by the key a step sends: Kraken's GetApiKeyInfo (`API-Key`) and Binance's
/// apiRestrictions (`X-MBX-APIKEY`).
/// IBKR's side of an activation on the connect page, as the recording harness stubs it: the recorded mint and brokerage session of
/// ibkr_key_verdicts.json's one_account case (under its fixed DH random), then the accounts the access token names, or a
/// brokerage session that fails.
/// The recorded `coingecko_stubs`: the paid API's plan ping refuses every key, the demo API answers CG_COINS, or 401
/// for CG_BAD.
async fn mount_coingecko(server: &wiremock::MockServer) {
    use wiremock::{matchers, Mock, ResponseTemplate};
    Mock::given(matchers::method("GET")).and(matchers::path("/pro-api.coingecko.com/api/v3/ping"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({"error": "invalid"}))).mount(server).await;
    let coins: Vec<Value> = ["btc", "eth", "solana", "ada-coin", "avax-coin", "dot-coin", "link-coin"].iter().enumerate().map(|(rank, id)| {
        let symbol = id.split('-').next().unwrap();
        json!({"id": id, "symbol": symbol, "name": symbol.to_uppercase(), "image": "", "current_price": 10 - rank, "market_cap": (7 - rank) * 1_000_000_000,
               "market_cap_rank": rank + 1, "circulating_supply": 1_000_000})
    }).collect();
    Mock::given(matchers::method("GET")).and(matchers::path("/api.coingecko.com/api/v3/coins/markets")).and(matchers::header("x-cg-demo-api-key", "CG-bad-key"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({"status": {"error_code": 10002}}))).with_priority(1).mount(server).await;
    Mock::given(matchers::method("GET")).and(matchers::path("/api.coingecko.com/api/v3/coins/markets"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!(coins))).mount(server).await;
}

/// The recorded `a18_stubs`: the launchpad's claim by code (the recorder's at LAUNCHPAD_URL's default host). Its live
/// Alpaca read is 2.x's only (D-STOCKS-RETIRED).
async fn mount_launchpad(server: &wiremock::MockServer) {
    use wiremock::{matchers, Mock, ResponseTemplate};
    let market = json!({"url": "http://data-api.invalid", "token": "platform-token"});
    for (code, status, body) in [
        ("dbc_ok", 200, json!({"identity": {"name": "Owner", "email": "owner@example.com"}, "market_data": market,
                               "proxies": {"Binance": "http://proxy.invalid:8080", "kraken": "http://proxy.invalid:8081"}})),
        ("dbc_no_proxies", 200, json!({"identity": {}, "market_data": market})),
        ("dbc_bad", 401, json!({"error": "invalid"})),
    ] {
        Mock::given(matchers::method("POST")).and(matchers::path("/deltabadger.com/api/claim")).and(matchers::body_json(json!({"code": code})))
            .respond_with(ResponseTemplate::new(status).set_body_json(body)).mount(server).await;
    }
}

/// The scenario's environment, with the launchpad on the key server unless the scenario names its own.
fn launchpad_env(scenario: &Value, server: &str) -> serde_json::Map<String, Value> {
    let mut env = scenario["env"].as_object().cloned().unwrap_or_default();
    env.entry("LAUNCHPAD_URL").or_insert_with(|| json!(format!("{server}/deltabadger.com")));
    if desktop_scenario(scenario) { env.insert("DELTABADGER_DESKTOP_LAUNCHER".into(), json!(DESKTOP_LAUNCHER)); }
    env
}

/// The launcher secret a desktop scenario's app runs with (PLAN-B6-3 §1).
const DESKTOP_LAUNCHER: &str = "pages-desktop-launcher-secret";

fn desktop_scenario(scenario: &Value) -> bool { scenario["env"]["DELTABADGER_PLATFORM"] == "desktop" }

/// Named divergences D-DESKTOP-LAUNCHER-SIGN-IN, D-DESKTOP-NO-ACCOUNT-PAGES and D-DESKTOP-DEVISE-MODULE (PLAN-B6-3, PLAN-B7):
/// a desktop scenario's browser is signed in with a launcher ticket, not the password 2.x's first two steps send; the
/// desktop's sign-in page, its Settings rows and its script tag are its own. What these scenarios pin, the update row
/// (`#app_update`), is compared with 2.x's on every later step, with the status, the users and the bots.
fn desktop_divergence(name: &str, scenario: &Value, v2: &Value, rust: &Value) -> Option<Result<(), String>> {
    if !desktop_scenario(scenario) { return None; }
    // A body is its normalized lines (`html::normalize`): the row is the element's opening line to its closing one.
    let row = |body: &Value| -> Value {
        let lines: Vec<&str> = body.as_array().map(|l| l.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        let Some(start) = lines.iter().position(|l| l.contains("id=\"app_update\"")) else { return json!("") };
        let indent = lines[start].len() - lines[start].trim_start().len();
        let end = lines[start + 1..].iter().position(|l| l.len() - l.trim_start().len() == indent).map_or(lines.len(), |i| start + 1 + i);
        json!(lines[start..=end.min(lines.len() - 1)])
    };
    let rows = |v: &Value| -> Vec<Value> {
        v["responses"].as_array().unwrap().iter().skip(2).map(|answer| json!({ "status": answer["status"], "body": row(&answer["body"]) })).collect()
    };
    let (mut theirs, ours) = (rows(v2), rows(rust));
    // PLAN-B7 §5.2: the desktop's row says what its own updater does (tauri.js keeps it current); 2.x's says the 2.x line.
    let b7 = format!("\"{}\"", deltabadger::web::i18n::text("en", "desktop_update.about", &[]));
    for answer in &mut theirs {
        if let Some(lines) = answer["body"].as_array_mut() {
            for line in lines.iter_mut().filter(|l| l.as_str().is_some_and(|l| l.trim() == "\"Deltabadger checks for updates each time it starts.\"")) {
                let indent = line.as_str().unwrap().len() - line.as_str().unwrap().trim_start().len();
                *line = json!(format!("{}{b7}", " ".repeat(indent)));
            }
            // PLAN-B7 r4.5: the button's three state texts ride on the banner (every page), not on the button.
            for line in lines.iter_mut() {
                let Some(text) = line.as_str().filter(|l| l.contains("data-desktop-update=\"true\"")) else { continue };
                let mut text = text.to_string();
                for attribute in ["data-desktop-update-checking", "data-desktop-update-failed", "data-desktop-update-up-to-date"] {
                    if let Some(at) = text.find(&format!(" {attribute}=\"")) {
                        let end = at + attribute.len() + 3 + text[at + attribute.len() + 3..].find('"').unwrap() + 1;
                        text.replace_range(at..end, "");
                    }
                }
                *line = json!(text);
            }
        }
    }
    if let Some(at) = theirs.iter().position(|answer| answer["body"] == "") {
        let body = v2["responses"][at + 2]["body"].to_string();
        return Some(Err(format!("2.x's step {} has no #app_update row: review this divergence: {}", at + 2, &body[..body.len().min(400)])));
    }
    let whole = |v: &Value, responses: Vec<Value>| json!({ "responses": responses, "users": v["users"], "bots": v["bots"] });
    Some(difference(name, &whole(v2, theirs), &whole(rust, ours)).map_or(Ok(()), Err))
}

async fn mount_ibkr(server: &wiremock::MockServer) {
    use wiremock::{matchers, Mock, ResponseTemplate};
    let verdicts: Value = serde_json::from_str(&std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ibkr_key_verdicts.json")).unwrap()).unwrap();
    deltabadger::venue::ibkr::fix_dh_random(Some(verdicts["ibkr"]["dh_random"].as_str().unwrap().into()));
    let one = verdicts["ibkr"]["cases"].as_array().unwrap().iter().find(|c| c["case"] == "one_account").unwrap()["responses"].clone();
    let answer = |a: &Value| ResponseTemplate::new(a["status"].as_u64().unwrap() as u16).set_body_raw(a["body"].as_str().unwrap().as_bytes().to_vec(), "application/json");
    let token = |t: &str| matchers::header_regex("authorization", &format!("oauth_token=\"{t}\""));
    Mock::given(matchers::method("POST")).and(matchers::path(format!("/api.ibkr.com{}", deltabadger::venue::ibkr::LST_PATH))).respond_with(answer(&one[0])).mount(server).await;
    Mock::given(matchers::method("POST")).and(matchers::path(format!("/api.ibkr.com{}", deltabadger::venue::ibkr::SSODH_INIT_PATH))).and(token("tok-failure"))
        .respond_with(ResponseTemplate::new(500).set_body_raw(Vec::new(), "text/plain")).with_priority(1).mount(server).await;
    Mock::given(matchers::method("POST")).and(matchers::path(format!("/api.ibkr.com{}", deltabadger::venue::ibkr::SSODH_INIT_PATH))).respond_with(answer(&one[1])).mount(server).await;
    for (t, body) in [("tok-pending", json!({"accounts": []})), ("tok-correct", json!({"accounts": ["U1234567"], "selectedAccount": "U1234567"}))] {
        Mock::given(matchers::method("GET")).and(matchers::path(format!("/api.ibkr.com{}", deltabadger::venue::ibkr::ACCOUNTS_PATH))).and(token(t))
            .respond_with(ResponseTemplate::new(200).set_body_json(body)).mount(server).await;
    }
}

async fn mount_key_checks(server: &wiremock::MockServer) {
    use wiremock::{matchers, Mock, ResponseTemplate};
    let required = json!(["query-funds", "query-open-trades", "query-closed-trades", "modify-trades", "close-trades", "query-ledger"]);
    let permission = json!(["query-funds", "query-open-trades", "query-closed-trades", "modify-trades", "close-trades", "withdraw-funds"]);
    for (key, body) in [("kraken-key", json!({"error": [], "result": {"permissions": required}})), ("kraken-correct", json!({"error": [], "result": {"permissions": required}})),
                        ("kraken-incorrect", json!({"error": ["EAPI:Invalid key"]})), ("kraken-permission", json!({"error": [], "result": {"permissions": permission}})),
                        ("kraken-failure", json!({"error": ["EService:Unavailable"]}))] {
        Mock::given(matchers::method("POST")).and(matchers::path("/api.kraken.com/0/private/GetApiKeyInfo")).and(matchers::header("API-Key", key))
            .respond_with(ResponseTemplate::new(200).set_body_json(body)).mount(server).await;
    }
    let flags = |restricted: bool| json!({"ipRestrict": restricted, "enableFixApiTrade": false, "enableFixReadOnly": false, "enableFutures": false,
        "enableInternalTransfer": false, "enableMargin": false, "enablePortfolioMarginTrading": false, "enableReading": true, "enableSpotAndMarginTrading": true,
        "enableVanillaOptions": false, "enableWithdrawals": false, "permitsUniversalTransfer": false});
    for (key, status, body) in [("binance-key", 200, Some(flags(false))), ("binance-correct", 200, Some(flags(true))), ("binance-unrestricted", 200, Some(flags(false))),
                                ("binance-incorrect", 401, Some(json!({"code": -2015, "msg": "Invalid API-key, IP, or permissions for action."}))), ("binance-failure", 500, None)] {
        let answer = body.map_or_else(|| ResponseTemplate::new(status), |body| ResponseTemplate::new(status).set_body_json(body));
        Mock::given(matchers::method("GET")).and(matchers::path("/api.binance.com/sapi/v1/account/apiRestrictions")).and(matchers::header("X-MBX-APIKEY", key))
            .respond_with(answer).mount(server).await;
    }
    // 3.0 plan A4: an open order's cancel on Alpaca, by order id, on either host (the recording harness's stubs).
    for (id, status, body) in [("cancel-ok", 204, None), ("cancel-refused", 422, Some(json!({"code": 42210000, "message": "order is not cancelable"}))),
                               ("cancel-key", 401, Some(json!({"message": "unauthorized"})))] {
        let answer = body.map_or_else(|| ResponseTemplate::new(status), |body| ResponseTemplate::new(status).set_body_json(body));
        Mock::given(matchers::method("DELETE")).and(matchers::path_regex(format!("^/(paper-)?api\\.alpaca\\.markets/v2/orders/{id}$"))).respond_with(answer).mount(server).await;
    }
    // KuCoin's trading probe (Exchanges::Kucoin#get_api_key_validity): the zero order id's cancel, answered by the key.
    for (key, status, body) in [("kucoin-key", 200, json!({"code": "200000", "data": {"cancelledOrderIds": []}})),
                                ("kucoin-correct", 200, json!({"code": "200000", "data": {"cancelledOrderIds": []}})),
                                ("kucoin-incorrect", 401, json!({"code": "400003", "msg": "KC-API-KEY not exists"})),
                                ("kucoin-failure", 429, json!({"code": "429000", "msg": "Too Many Requests"}))] {
        Mock::given(matchers::method("DELETE")).and(matchers::path("/api.kucoin.com/api/v1/orders/000000000000000000000000")).and(matchers::header("KC-API-KEY", key))
            .respond_with(ResponseTemplate::new(status).set_body_json(body)).mount(server).await;
    }
    // D-KUCOIN-HF-MODE: the keys a check judges correct hold classic (low-frequency) accounts. UTA r1.9: a key the check
    // does not judge correct is read for its mode too, and an incorrect or throttled key's read is refused the same way.
    for (key, status, body) in [("kucoin-incorrect", 401, json!({"code": "400003", "msg": "KC-API-KEY not exists"})), ("kucoin-failure", 429, json!({"code": "429000", "msg": "Too Many Requests"}))] {
        Mock::given(matchers::method("GET")).and(matchers::path(format!("/api.kucoin.com{}", deltabadger::venue::kucoin_account::MODE))).and(matchers::header("KC-API-KEY", key))
            .respond_with(ResponseTemplate::new(status).set_body_json(body)).mount(server).await;
    }
    for key in ["kucoin-key", "kucoin-correct"] {
        Mock::given(matchers::method("GET")).and(matchers::path(format!("/api.kucoin.com{}", deltabadger::venue::kucoin_account::MODE))).and(matchers::header("KC-API-KEY", key))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"code": "200000", "data": {"selfAccountMode": "CLASSIC"}}))).mount(server).await;
        Mock::given(matchers::method("GET")).and(matchers::path(format!("/api.kucoin.com{}", deltabadger::venue::kucoin_account::OPENED))).and(matchers::header("KC-API-KEY", key))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"code": "200000", "data": false}))).mount(server).await;
    }
    // A reading key's check (Exchange#get_read_api_key_validity): its trade accounts.
    for (key, status, body) in [("kucoin-key", 200, json!({"code": "200000", "data": []})), ("kucoin-correct", 200, json!({"code": "200000", "data": []})),
                                ("kucoin-incorrect", 401, json!({"code": "400003", "msg": "KC-API-KEY not exists"})),
                                ("kucoin-failure", 429, json!({"code": "429000", "msg": "Too Many Requests"}))] {
        Mock::given(matchers::method("GET")).and(matchers::path("/api.kucoin.com/api/v1/accounts")).and(matchers::header("KC-API-KEY", key))
            .respond_with(ResponseTemplate::new(status).set_body_json(body)).mount(server).await;
    }
}

/// The recorded API account reads, answered by the Alpaca key a scenario gives the owner (`alpaca_key`): no open orders
/// by default, and PKRICH's account, positions and open orders. (failure-key's 503 is mounted above, on every path.)
async fn mount_account_reads(server: &wiremock::MockServer) {
    use wiremock::{matchers, Mock, ResponseTemplate};
    Mock::given(matchers::method("GET")).and(matchers::path_regex("/v2/orders$")).respond_with(ResponseTemplate::new(200).set_body_json(json!([]))).with_priority(10).mount(server).await;
    let order = |id: &str, symbol: &str, class: &str, side: &str, kind: &str, status: &str, qty: Value, filled: &str, price: Value, limit: Value, notional: Value| json!({
        "id": id, "symbol": symbol, "asset_class": class, "side": side, "type": kind, "status": status, "qty": qty, "filled_qty": filled,
        "filled_avg_price": price, "limit_price": limit, "notional": notional});
    // The recording harness's HELD_ACCOUNT, HELD_POSITIONS and OPEN_ORDERS.
    let answers = [("/v2/account$", json!({"status": "ACTIVE", "cash": "1234.5", "buying_power": "2000"})),
                   ("/v2/positions$", json!([{"symbol": "QQQM", "asset_class": "us_equity", "qty": "2.5", "qty_available": "2"}])),
                   ("/v2/orders$", json!([order("venue-1", "QQQM", "us_equity", "buy", "limit", "new", json!("1.5"), "0", Value::Null, json!("401.5"), Value::Null),
                                          order("venue-2", "IBIT", "us_equity", "sell", "market", "partially_filled", json!("3"), "1", json!("55.25"), Value::Null, Value::Null),
                                          order("order-1-QQQM-2026-09-10T11:00:00Z", "QQQM", "us_equity", "buy", "limit", "new", json!("0.12247"), "0", Value::Null, json!("408.25"), Value::Null),
                                          order("venue-3", "BTC/USD", "crypto", "buy", "market", "new", Value::Null, "0", Value::Null, Value::Null, json!("10"))]))];
    for (path, body) in answers {
        Mock::given(matchers::method("GET")).and(matchers::path_regex(path)).and(matchers::header("APCA-API-KEY-ID", "PKRICH"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body)).with_priority(1).mount(server).await;
    }
}

/// The venue hosts this crate calls, each a path prefix on the one wiremock server: the server sees the requests in the
/// order they were made, and the first path segment names the host 2.x's WebMock saw.
fn venue_hosts(uri: &str) -> deltabadger::venue::alpaca::Hosts {
    let at = |host: &str| format!("{uri}/{host}");
    deltabadger::venue::alpaca::Hosts { paper: at("paper-api.alpaca.markets"), live: at("api.alpaca.markets"), data: at("data.alpaca.markets") }
}

/// What reached the venue server, as the recorded `venue_request` writes 2.x's requests: method, host, path, and the
/// query and form params sorted, without a signature, timestamp or nonce; any other body as its text.
fn venue_transcript(requests: &[wiremock::Request]) -> Vec<Value> {
    const UNSIGNED: [&str; 3] = ["signature", "timestamp", "nonce"];
    requests.iter().map(|request| {
        let (host, path) = request.url.path().trim_start_matches('/').split_once('/').map_or(("", request.url.path()), |(host, rest)| (host, rest));
        let form = request.headers.get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|v| v.starts_with("application/x-www-form-urlencoded"));
        let mut params: Vec<(String, String)> = request.url.query_pairs().into_owned().collect();
        if form { params.extend(form_urlencoded::parse(&request.body).into_owned()); }
        params.retain(|(name, _)| !UNSIGNED.contains(&name.as_str()));
        params.sort();
        let mut entry = json!({ "method": request.method.as_str(), "host": host, "path": format!("/{path}"), "params": params });
        if !form && !request.body.is_empty() { entry["body"] = json!(String::from_utf8_lossy(&request.body)); }
        entry
    }).collect()
}

/// The recorded `raw_rows`: the named tables' rows as stored, JSON columns as their text, "[clock]" in the `raw_clock` columns.
fn raw_rows(dir: &Path, spec: &serde_json::Map<String, Value>, clock: &Value) -> Value {
    let c = rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
    let clock: Vec<&str> = clock.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    spec.iter().map(|(table, columns)| {
        let columns: Vec<&str> = columns.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let mut rows = read_rows(&c, table, &columns, false).unwrap_or_else(|error| panic!("raw rows of {table}: {error}"));
        for row in rows.as_array_mut().into_iter().flatten().filter_map(Value::as_object_mut) {
            for (name, value) in row.iter_mut() {
                if clock.contains(&format!("{table}.{name}").as_str()) && !value.is_null() { *value = json!("[clock]"); }
            }
        }
        (table.clone(), rows)
    }).collect::<serde_json::Map<_, _>>().into()
}

/// A 2.x session key as this crate's session holds it, in the JSON 2.x's cookie serializer gives it.
fn session_value(data: &session::SessionData, key: &str) -> Value {
    match key {
        "tracker_connect" => data.tracker_connect.map_or(Value::Null, |id| json!({ "exchange_id": id })),
        "bot_config" => data.bot_config.clone().unwrap_or(Value::Null),
        "withdrawal_rule_config" => data.withdrawal_rule_config.clone().unwrap_or(Value::Null),
        other => panic!("session key {other} has no counterpart in this crate's session"),
    }
}

/// An answer's row snapshots without Rust's own tables: 2.x's installs never hold them (2.x's schema has none), so they
/// are left out of 2.x against Rust. What Rust writes to them is checked on Rust's side alone (forbidden writes).
fn without_rust_tables(answer: &Value) -> Value {
    let rust_owned = deltabadger::store::REGISTRY.owned_tables();
    let mut answer = answer.clone();
    for key in ["rows_before", "rows_after", "other_rows_before", "other_rows_after"] {
        if let Some(rows) = answer.get_mut(key).and_then(Value::as_object_mut) { rows.retain(|table, _| !rust_owned.contains(&table.as_str())); }
    }
    answer
}

/// D-INDEX-TOP-N + D-IDX-FOLLOW-LATE: this one unbounded follow resync seats four of ten
/// requested stocks and records one shortage notice. The request itself logs nothing (asserted
/// before run() invokes the engine). Validate the entire row and the next page's now-nonempty
/// activity feed, then compare every other effect.
fn index_shortfall_difference(name: &str, scenario: &Value, v2: &Value, rust: &mut Value) -> Result<(), String> {
    if name != "follow_index_create_unbounded" { return Ok(()); }
    let steps = scenario["steps"].as_array().ok_or("missing steps")?;
    let resyncs: Vec<_> = steps.iter().enumerate().filter(|(_, step)| step["resync"] == true).collect();
    let [(index, step)] = resyncs.as_slice() else { return Err("expected exactly one follow resync".into()) };
    let index = *index;
    if step["method"] != "POST" || step["path"] != "/bots/1/index" { return Err("unexpected resync request".into()); }
    let at = scenario["at"].as_str().ok_or("missing clock")?.parse::<chrono::DateTime<chrono::Utc>>().map_err(|e| e.to_string())?
        + chrono::Duration::seconds(steps[..=index].iter().map(|s| s["advance"].as_i64().unwrap_or(0)).sum());
    let expected = json!([{"id":1,"bot_id":1,"created_at":deltabadger::codec::format_time(at),"event":"index_composition_shortfall",
        "level":1,"message":"Index composition: 4 of 10 requested assets are tradable on Alpaca in USD.","details":{"available":4,"requested":10}}]);
    for key in ["rows_before", "rows_after"] {
        if v2["responses"][index][key]["bot_activity_logs"] != json!([]) { return Err("2.x follow activity changed".into()); }
    }
    if rust["responses"][index]["rows_before"]["bot_activity_logs"] != json!([])
        || rust["responses"][index]["rows_after"]["bot_activity_logs"] != expected {
        return Err(format!("D-INDEX-TOP-N: expected only the resync shortage notice: {}", rust["responses"][index]));
    }
    if steps.get(index + 1).is_none_or(|s| s["method"] != "GET" || s["path"] != "/bots/1") {
        return Err("expected the bot page after the resync".into());
    }
    // With an activity row, the feed no longer needs its empty placeholder. Pin the exact
    // element (including its whitespace nodes) and require the rest of this page to match.
    let body = v2["responses"][index + 1]["body"].as_array().ok_or("missing bot page")?;
    let placeholder = ["<tr id=\"orders_list_placeholder\">", "\" \"", "<td class=\"text-center text-inactive\" colspan=\"5\" style=\"padding-bottom: 2rem;\">", "\". . .\"", "</td>", "\" \"", "</tr>", "\" \""];
    let positions: Vec<_> = body.iter().enumerate().filter(|(_, line)| line.as_str().is_some_and(|s| s.trim() == placeholder[0])).map(|(i, _)| i).collect();
    let [start] = positions.as_slice() else { return Err("expected one empty-feed placeholder in 2.x".into()) };
    if body.get(*start..*start + placeholder.len()).is_none_or(|lines| !lines.iter().zip(placeholder).all(|(line, expected)| line.as_str().is_some_and(|s| s.trim() == expected))) {
        return Err(format!("2.x empty-feed placeholder changed: {:?}", body.get(*start..*start + placeholder.len())));
    }
    let mut without_placeholder = body.clone();
    without_placeholder.drain(*start..*start + placeholder.len());
    if rust["responses"][index + 1]["body"] != json!(without_placeholder) {
        let lines = |value: &Value| value.as_array().into_iter().flatten().map(|line| line.as_str().unwrap_or_default().to_string()).collect::<Vec<_>>();
        return Err(format!("the resynced bot page differs beyond its empty-feed placeholder: {}",
            html::first_difference(&lines(&json!(without_placeholder)), &lines(&rust["responses"][index + 1]["body"])).unwrap_or_default()));
    }
    rust["responses"][index + 1]["body"] = json!(body);
    rust["responses"][index]["rows_after"]["bot_activity_logs"] = json!([]);
    Ok(())
}

/// D-6C-6/8: the request itself is durable engine work, instead of a 2.x TTL-only spinner token.
/// Assert that one field's complete shape before comparing every remaining row and the flash unchanged.
fn liquidation_request_difference(name:&str,scenario:&Value,v2:&mut Value,rust:&mut Value)->Result<(),String> {
    if !matches!(name,"liquidation_started"|"liquidation_wash_question") {return Ok(())}
    // D-6C-3: exactly the request's clock pre-check moves to the engine.
    let sent=&v2["responses"].as_array().unwrap().last().unwrap()["venue_requests"];
    if *sent!=json!([{"method":"GET","host":"paper-api.alpaca.markets","path":"/v2/clock","params":[]}]) || rust["responses"].as_array().unwrap().last().unwrap().get("venue_requests").is_some() {
        return Err(format!("unexpected request-side market reads: {sent}"));
    }
    v2["responses"].as_array_mut().unwrap().last_mut().unwrap().as_object_mut().unwrap().shift_remove("venue_requests");
    let at=chrono::DateTime::parse_from_rfc3339(scenario["at"].as_str().unwrap()).unwrap().timestamp();
    for (value,is_rust) in [(v2,false),(rust,true)] {
        let bot=&mut value["bots"][0];
        let mut transient:Value=serde_json::from_str(bot["transient_data"].as_str().ok_or("missing transient data")?).map_err(|e|e.to_string())?;
        let marker=transient.as_object_mut().ok_or("invalid transient data")?.shift_remove("liquidation_selling_since").ok_or("request was not persisted")?;
        if marker["at"]!=at {return Err(format!("wrong request time: {marker}"))}
        let token=marker["id"].as_str().ok_or("missing request token")?;
        if is_rust {
            if uuid::Uuid::parse_str(token).is_err() || marker.as_object().unwrap().len()!=3 || marker["holdings"]!=json!([["NVDA",4]]) {return Err(format!("invalid durable request: {marker}"))}
        }else if token.len()!=12 || !token.bytes().all(|b|b.is_ascii_hexdigit()) || marker.as_object().unwrap().len()!=2 {return Err(format!("2.x marker changed: {marker}"))}
        bot["transient_data"]=json!(transient.to_string());
    }
    Ok(())
}

/// Slice 6c-5's redeploy answers. D-6C-3: the Yes's market pre-check moves to the engine (2.x reads the clock in the request).
/// D-6C-6/8: a Yes is a durable request in the bot's transient data rather than a queued job, and a second Yes before the
/// engine took the first is refused (`bot.redeploy.in_flight`, 422) where 2.x queues it again. Each is asserted on its own
/// element, then the rest is compared unchanged.
fn redeploy_request_difference(name:&str,scenario:&Value,v2:&mut Value,rust:&mut Value)->Result<(),String> {
    if !["redeploy_started","redeploy_double_yes"].contains(&name) {return Ok(())}
    let clock=json!([{"method":"GET","host":"paper-api.alpaca.markets","path":"/v2/clock","params":[]}]);
    for (theirs,ours) in v2["responses"].as_array_mut().unwrap().iter_mut().zip(rust["responses"].as_array_mut().unwrap().iter_mut()).skip(3) {
        if theirs.get("venue_requests").is_some_and(|sent|*sent!=clock) || ours.get("venue_requests").is_some() {return Err(format!("unexpected request-side market reads: {}",theirs["venue_requests"]))}
        theirs.as_object_mut().unwrap().shift_remove("venue_requests");
    }
    if name=="redeploy_double_yes" {
        let (theirs,ours)=(v2["responses"].as_array_mut().unwrap().last_mut().unwrap(),rust["responses"].as_array_mut().unwrap().last_mut().unwrap());
        // Bodies are compared as normalized lines.
        let text=|answer:&Value|answer["body"].as_array().map(|lines|lines.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n")).unwrap_or_default();
        let body=text(ours);
        if ours["status"]!=422 || !body.contains("A redeploy is still working. Try again once it settles.") || body.contains("redeploy-prompt-actions") {
            return Err(format!("the second Yes was not refused: {} {body}",ours["status"]));
        }
        if theirs["status"]!=200 || !text(theirs).contains("redeploy-prompt-actions") {return Err("2.x no longer queues a second Yes".into())}
        *ours=theirs.clone();
    }
    let at=chrono::DateTime::parse_from_rfc3339(scenario["at"].as_str().unwrap()).unwrap().timestamp();
    let bot=&mut rust["bots"][0];
    let mut transient:Value=serde_json::from_str(bot["transient_data"].as_str().ok_or("missing transient data")?).map_err(|e|e.to_string())?;
    let request=transient.as_object_mut().ok_or("invalid transient data")?.shift_remove("rust_redeploy_request").ok_or("request was not persisted")?;
    if request["at"]!=at || request.as_object().unwrap().len()!=2 || uuid::Uuid::parse_str(request["id"].as_str().unwrap_or_default()).is_err() {return Err(format!("invalid durable request: {request}"))}
    bot["transient_data"]=json!(transient.to_string());
    Ok(())
}

/// D-A6-STALE: the retained generation prevents an identical later halt from accepting an old form.
fn rebalance_resolution_difference(name:&str,rust:&mut Value)->Result<(),String> {
    if !name.starts_with("rebalance_resolution_") {return Ok(())}
    let bot=&mut rust["bots"][0];
    let mut transient:Value=serde_json::from_str(bot["transient_data"].as_str().ok_or("missing transient")?).map_err(|e|e.to_string())?;
    let generation=transient.as_object_mut().ok_or("invalid transient")?.shift_remove("rust_rebalance_resolution").ok_or("resolution was not committed")?;
    uuid::Uuid::parse_str(generation.as_str().ok_or("invalid resolution generation")?).map_err(|e|e.to_string())?;
    bot["transient_data"]=json!(transient.to_string());
    Ok(())
}

fn difference(name: &str, v2: &Value, rust: &Value) -> Option<String> {
    let theirs = v2["responses"].as_array()?;
    let ours = rust["responses"].as_array()?;
    for (index, (a, b)) in theirs.iter().zip(ours).enumerate() {
        if a["action_snapshot"] == true || b["action_snapshot"] == true || (name.starts_with("actions_") && index + 1 == theirs.len()) {
            if let Some(message) = action_snapshot_difference(&format!("{name} step {index} (2.x {}, Rust {})", a["status"], b["status"]), a, b) { return Some(message); }
        }
    }
    if v2["users"] != rust["users"] {
        return Some(format!("{name}: users rows differ\n  2.x: {}\n  rust:  {}", v2["users"], rust["users"]));
    }
    if !name.starts_with("actions_") && v2["bots"] != rust["bots"] {
        return Some(format!("{name}: bots rows differ\n  2.x: {}\n  rust:  {}", v2["bots"], rust["bots"]));
    }
    let (ours, theirs) = (rust["responses"].as_array().unwrap(), v2["responses"].as_array().unwrap());
    if ours.len() != theirs.len() {
        return Some(format!("{name}: 2.x recorded {} responses, this crate gave {}", theirs.len(), ours.len()));
    }
    // The action snapshots were compared above (action_snapshot_difference); the rest of each answer is compared whole.
    for (index, (a, b)) in theirs.iter().zip(ours).enumerate() {
        let (a, b) = (&without_rust_tables(a), &without_rust_tables(b));
        if a == b { continue; }
        if a.get("settings_rows") != b.get("settings_rows") { return Some(format!("{name} step {index}: settings rows differ\n  2.x: {}\n  rust: {}",a["settings_rows"],b["settings_rows"])); }
        for key in ["venue_requests", "raw_rows", "session", "job_classes", "tax_jobs", "tax_files", "mails", "account_rows"] {
            if a.get(key) != b.get(key) { return Some(format!("{name} step {index}: {key} differ\n  2.x: {}\n  rust:  {}", a[key], b[key])); }
        }
        if a.get("broadcasts") != b.get("broadcasts") { return Some(format!("{name} step {index}: broadcasts differ\n  2.x: {}\n  rust:  {}",a["broadcasts"],b["broadcasts"])); }
        if a["status"] != b["status"] || a["headers"] != b["headers"] {
            return Some(format!("{name} step {index}:\n  2.x: {} {}\n  rust:  {} {}", a["status"], a["headers"], b["status"], b["headers"]));
        }
        if a.get("exception") != b.get("exception") {
            return Some(format!("{name} step {index}: recorded 2.x exception {:?}; Rust {:?}", a.get("exception"), b.get("exception")));
        }
        let lines = |body: &Value| match body {
            Value::Array(lines) => lines.iter().map(|l| l.as_str().unwrap_or_default().to_string()).collect::<Vec<_>>(),
            text => vec![text.as_str().unwrap_or_default().to_string()],
        };
        // Never an empty message: when the bodies agree, name what else differs.
        let differing = || {
            let keys: std::collections::BTreeSet<&String> = a.as_object().into_iter().chain(b.as_object()).flat_map(|o| o.keys()).collect();
            let keys: Vec<String> = keys.into_iter().filter(|k| a.get(k.as_str()) != b.get(k.as_str()))
                .map(|k| format!("{k}\n  2.x: {}\n  rust:  {}", a.get(k.as_str()).unwrap_or(&Value::Null), b.get(k.as_str()).unwrap_or(&Value::Null))).collect();
            format!("the answers differ outside the body: {}", keys.join("\n"))
        };
        return Some(format!("{name} step {index}: {}", html::first_difference(&lines(&a["body"]), &lines(&b["body"])).unwrap_or_else(differing)));
    }
    None
}

/// What a scenario states about 2.x's own answers, so that "equal" cannot mean "equally wrong":
/// a step's `expect` is the status 2.x must have answered, and `expect_users` the columns the first
/// `users` row must end with.
fn unmet_expectation(name: &str, scenario: &Value, v2: &Value) -> Option<String> {
    for (index, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
        if !step["expect"].is_null() && v2["responses"][index]["status"] != step["expect"] {
            return Some(format!("{name} step {index}: the scenario expects {}, 2.x answered {}", step["expect"], v2["responses"][index]["status"]));
        }
    }
    for (column, value) in scenario["expect_users"].as_object().into_iter().flatten() {
        if v2["users"][0][column] != *value {
            return Some(format!("{name}: the scenario expects users.{column} = {value}, 2.x left {}", v2["users"][0][column]));
        }
    }
    None
}

/// Bot::IndexSwitch slices the settings to the target class's store: the lists index_switch.rs keeps are 2.x's own, so a new
/// store accessor fails here instead of being dropped by a conversion.
#[test]
fn index_switch_stored_settings_are_v2() {
    let recording = grid_recording("login_page_en");
    let v2: Value = serde_json::from_str(&std::fs::read_to_string(recording.path.join("expected/stored_settings.json")).unwrap()).unwrap();
    use deltabadger::web::bot::index_switch::{STORED_DCA_INDEX, STORED_DCA_MULTI_ASSET};
    assert_eq!(v2, json!({"Bots::DcaMultiAsset": STORED_DCA_MULTI_ASSET, "Bots::DcaIndex": STORED_DCA_INDEX}));
}

/// Builds and records only this scope, intersected with PAGES. Each scope has its own cache key and lock;
/// CI records independently, so selection must happen before building installs or sending 2.x requests.
/// The recording keeps `expected/` (each scenario's scenario.json and expected.json) and `input/` (the installs as the grid built
/// them, before 2.x's requests).
fn grid_recording(scope: &str) -> common::Recording {
    common::recording(&format!("pages-5-{scope}"), |dir| dir.join("expected").is_dir() && dir.join("input").is_dir())
}

/// The grid's recording (grid_recording), with (rust_root, scenario dirs): this run's Rust side works on its own copy of `input/`.
fn recorded_grid(scope: &str) -> (common::Recording, tempfile::TempDir, Vec<PathBuf>) {
    let recording = grid_recording(scope);
    let rust_root = tempfile::tempdir().unwrap();
    common::copy_tree(&recording.path.join("input"), rust_root.path());
    // Rust's side starts as `serve` does: with this build's Rust migrations applied.
    for scenario in std::fs::read_dir(rust_root.path()).unwrap().map(|e| e.unwrap().path()).filter(|p| p.is_dir()) {
        // A scenario's locale copy (`de/`) is served too.
        if scenario.join("de").join("production.sqlite3").exists() {
            deltabadger::store::test_support::migrate(&rusqlite::Connection::open(scenario.join("de").join("production.sqlite3")).unwrap())
                .expect("this build's Rust migrations apply");
        }
        let c = rusqlite::Connection::open(scenario.join("production.sqlite3")).unwrap();
        deltabadger::store::test_support::migrate(&c).expect("this build's Rust migrations apply");
        // D-STRAY-FLAGS-MIGRATION turned off the rules 2.x's index bot cannot have; CE-2's twin_ index bots are ones whose owner
        // switched them on here since.
        if scenario.file_name().is_some_and(|n| n.to_string_lossy().starts_with("twin_index_")) {
            c.execute("UPDATE bots SET settings = json_set(settings, '$.price_limited', json('true'), '$.quote_amount_limited', json('true')) \
                       WHERE type = 'Bots::DcaIndex' AND json_extract(settings, '$.price_limit') = 2500", []).unwrap();
        }
        // CE-4's twin_signal_rules: a signal bot whose owner switched its rules on here since.
        if scenario.file_name().is_some_and(|n| n == "twin_signal_rules") {
            c.execute("UPDATE bots SET settings = json_set(settings, '$.price_limited', json('true'), '$.sell_price_limited', json('true'), \
                       '$.quote_amount_limited', json('true')) WHERE type = 'Bots::Signal'", []).unwrap();
        }
    }
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(recording.path.join("expected")).unwrap().map(|e| e.unwrap().path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    (recording, rust_root, dirs)
}

/// Scenarios whose LAST response this crate deliberately answers otherwise than 2.x. Everything
/// before it, and the `users` rows, are compared as in any scenario; only the last response is
/// judged on its own terms:
/// - `unrouted_*`: 2.x has no such route (404; in production its exceptions app then redirects to the
///   root). This crate answers 501 and names the request, the same answer as for any page it does not
///   serve. 2.x's 404 here is the test environment's error page, made below the controllers, so no
///   field of it is this app's: the refusal is checked against its own contract, every field of it.
/// - `not_ported_*`: a page 2.x serves (200) and this crate does not yet. 501, naming the request.
///   The status and the body are what the refusal replaces. Every header is compared with 2.x's,
///   except 2.x's `Set-Cookie`: the page 2.x rendered may have changed its session, and a refusal
///   changes nothing, so this crate must set none.
/// - `missing_*`: a record that is not this user's, looked up where 2.x lets
///   ActiveRecord::RecordNotFound through. 2.x answers 404; in the test environment the body is its
///   debugging page, in production its exceptions app redirects to the root. This crate answers 404
///   with public/404.html and the headers of a response made below the controllers.
/// - `stricter_*`: only the `Location` may differ. 2.x sends the browser back to a referer on its
///   host whatever the scheme; this crate requires its own origin and otherwise goes to `/`.
///
/// Ruling R: these five legacy fixtures contain priced balances but no producer digest.
/// Compare the whole response after replacing only 2.x's measured tracker SVG with
/// Rust's asserted unavailable SVG. No amount, other icon, header or row is masked.
fn unknown_origin_ring(name: &str, v2: &Value, rust: &Value) -> Option<Result<(), String>> {
    if !["bot_page_ring", "bots_empty_cash_shown", "bots_empty_with_holdings", "bots_list_ring", "bots_list_ring_with_cash"].contains(&name) { return None; }
    Some((|| {
        let mut expected=v2.clone();
        let responses=expected["responses"].as_array_mut().ok_or("missing responses")?;
        let actual=rust["responses"].as_array().ok_or("missing actual responses")?;
        if responses.len()!=actual.len(){return Err("response count changed".into());}
        let mut reviewed=0;
        for (left,right) in responses.iter_mut().zip(actual) {
            let Some(lines)=left["body"].as_array_mut() else { continue; };
            let Some(ours)=right["body"].as_array() else {continue;};
            let Some(anchor)=lines.iter().position(|v|v.as_str().is_some_and(|s|s.contains("data-tile=\"tracker\""))) else {continue;};
            let start=anchor+1;
            let end=start+lines[start..].iter().position(|v|v.as_str().is_some_and(|s|s.trim()=="</svg>" )).ok_or("missing 2.x tracker svg end")?;
            let ours_anchor=ours.iter().position(|v|v.as_str().is_some_and(|s|s.contains("data-tile=\"tracker\""))).ok_or("missing Rust tracker anchor")?;
            let ours_start=ours_anchor+1;
            let ours_end=ours_start+ours[ours_start..].iter().position(|v|v.as_str().is_some_and(|s|s.trim()=="</svg>" )).ok_or("missing Rust tracker svg end")?;
            let original=lines[start..=end].iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
            let replacement=ours[ours_start..=ours_end].iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
            if !original.contains("stroke-dasharray=") || original.contains("stroke--icon") {return Err("2.x no longer presents the legacy balances as current: review R divergence".into());}
            if replacement.contains("stroke-dasharray=") || !replacement.contains("<circle class=\"stroke--icon\" cx=\"12\" cy=\"12\" fill=\"none\" r=\"9\" stroke-width=\"2\">") || replacement.matches("<circle").count()!=1 {return Err("Rust rendered a current legacy holding".into());}
            lines.splice(start..=end,ours[ours_start..=ours_end].iter().cloned());
            reviewed+=1;
        }
        if reviewed==0{return Err("R divergence exercised no tracker ring".into());}
        match difference(name,&expected,rust){Some(message)=>Err(message),None=>Ok(())}
    })())
}

/// ActiveRecord::RecordInvalid raised by a settings write (`update!` on a user the model rejects): 2.x's test
/// environment answers 422 with its debugging page, production with public/422.html, which is this crate's answer,
/// made below the controllers. 2.x's recorded rows and broadcasts are kept and compared as they are.
fn as_record_invalid(answer: &mut Value) {
    if answer["exception"]["class"] != "ActiveRecord::RecordInvalid" || answer["status"] != 422 { return; }
    let page = html::normalize(&String::from_utf8_lossy(deltabadger::web::assets::find("/422.html").expect("public/422.html is embedded").body));
    answer["body"] = json!(page);
    answer["headers"] = json!({
        "content-type": "text/html; charset=utf-8", "cache-control": "no-cache",
        "content-security-policy-report-only": masked_nonce(&deltabadger::web::headers::content_security_policy("n")).0,
    });
    answer.as_object_mut().unwrap().remove("exception");
}

/// A REST request whose JSON body 2.x cannot parse (ActionDispatch::Http::Parameters::ParseError, raised where an
/// action first reads `params`): the test environment answers 400 with its debugging page; this crate answers 400 with
/// public/400.html, made below the controllers, as it does for every request 2.x refuses before an action.
/// The run-ownership counters this crate keeps in `bots.transient_data` (run_generation, tick_generation) and 2.x
/// has no counterpart of, out of an API write's rows: as `actions_*` compares them (common::ownership_business_rows),
/// and out of the stored text, where json_set appended them.
/// A Continue (start_fresh false) is also left for the engine in `rust_continue_start` (plan 3c divergence 9, as
/// mcp_control compares it): it must name the bot as it was, scheduled now, before it is taken out.
fn without_ownership(answer: &mut Value) {
    for key in ["rows_before", "rows_after"] {
        if answer.get(key).is_some() { answer[key] = common::ownership_business_rows(answer[key].take()); }
    }
    let take = |bot: &mut Value| bot["transient_data"].as_object_mut().and_then(|t| t.shift_remove("rust_continue_start"));
    let mut earlier = vec![];
    for bot in answer["rows_before"]["bots"].as_array_mut().into_iter().flatten() { earlier.push((bot["id"].clone(), bot["status"].clone(), take(bot))); }
    for bot in answer["rows_after"]["bots"].as_array_mut().into_iter().flatten() {
        let Some(request) = take(bot) else { continue };
        let row = earlier.iter().find(|(id, ..)| *id == bot["id"]);
        // A request an earlier step left stays until the engine takes it.
        if row.is_some_and(|(.., left)| left.as_ref() == Some(&request)) { continue; }
        let was = row.map(|(_, status, _)| status.clone());
        assert_eq!(bot["status"], 1, "a continue request on a bot that is not scheduled: {request}");
        assert!(request["requested_at"].as_str().is_some_and(|t| chrono::DateTime::parse_from_rfc3339(t).is_ok()), "continue request: {request}");
        assert_eq!(request["was_stopped"], json!(was == Some(json!(2))), "continue request: {request}");
    }
    for bot in answer["raw_rows"]["bots"].as_array_mut().into_iter().flatten() { without_counters(bot); }
}

/// A bot row's stored transient_data text without the ownership counters json_set appended to it.
fn without_counters(bot: &mut Value) {
    let Some(text) = bot["transient_data"].as_str() else { return };
    let mut text = text.to_string();
    // The continue request and the resync marker, objects of scalars (checked on the parsed rows above).
    for key in ["rust_continue_start", "rust_index_resync"] {
        let Some(start) = text.find(&format!("\"{key}\":{{")) else { continue };
        let end = start + text[start..].find('}').unwrap() + 1;
        let (from, to) = if text[..start].ends_with(',') { (start - 1, end) } else if text[end..].starts_with(',') { (start, end + 1) } else { (start, end) };
        text.replace_range(from..to, "");
    }
    // A17-4 r18: the composition marker, a plain string (engine::index::COMPOSED_KEY).
    if let Some(start) = text.find("\"rust_composed_index\":\"") {
        let end = start + 23 + text[start + 23..].find('"').unwrap() + 1;
        let (from, to) = if text[..start].ends_with(',') { (start - 1, end) } else if text[end..].starts_with(',') { (start, end + 1) } else { (start, end) };
        text.replace_range(from..to, "");
    }
    for counter in ["run_generation", "tick_generation"] {
        let Some(start) = text.find(&format!("\"{counter}\":")) else { continue };
        let end = start + text[start..].find([',', '}']).unwrap();
        let (from, to) = if text[..start].ends_with(',') { (start - 1, end) } else if text[end..].starts_with(',') { (start, end + 1) } else { (start, end) };
        assert!(text[start + counter.len() + 3..end].parse::<u64>().is_ok(), "invalid ownership counter in {text}");
        text.replace_range(from..to, "");
    }
    bot["transient_data"] = json!(text);
}

/// ActionController::BadRequest raised by the router (a path parameter that is no UTF-8), below every controller: the
/// test environment's debugging page stands where production's ShowExceptions sends public/400.html, under the content
/// type alone (the headers 2.x recorded).
fn as_router_bad_request(answer: &mut Value) {
    let page = answer["body"].as_array().map(|lines| lines.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n")).unwrap_or_default();
    if answer["status"] != 400 || !page.contains("Action Controller: Exception caught") || !page.contains("ActionController::BadRequest") { return; }
    answer["body"] = json!(html::normalize(&String::from_utf8_lossy(deltabadger::web::assets::find("/400.html").expect("public/400.html is embedded").body)));
}

fn as_parse_error(answer: &mut Value) {
    if answer["exception"]["class"] != "ActionDispatch::Http::Parameters::ParseError" || answer["status"] != 400 { return; }
    let page = html::normalize(&String::from_utf8_lossy(deltabadger::web::assets::find("/400.html").expect("public/400.html is embedded").body));
    answer["body"] = json!(page);
    answer["headers"] = json!({
        "content-type": "text/html; charset=utf-8", "cache-control": "no-cache",
        "content-security-policy-report-only": masked_nonce(&deltabadger::web::headers::content_security_policy("n")).0,
    });
    answer.as_object_mut().unwrap().remove("exception");
}

/// A listed divergence of the `settings_pref_regenerate*` scenarios: the personal REST token and the personal
/// application's uid are random on either side. Each recorded step's revealed token must be the one live
/// token of its own side's rows, every token 64 hex digits, the uid and secret present; then they read as placeholders.
fn without_random_tokens(answer: &mut Value) -> Result<(), String> {
    for response in answer["responses"].as_array_mut().ok_or("no responses")? {
        let Some(rows) = response.get_mut("settings_rows") else { continue };
        let tokens = rows["oauth_access_tokens"].as_array_mut().ok_or("no oauth_access_tokens rows")?;
        let live: Vec<String> = tokens.iter().filter(|row| row["revoked_at"].is_null()).filter_map(|row| row["token"].as_str().map(str::to_string)).collect();
        for row in tokens.iter_mut() {
            let token = row["token"].as_str().unwrap_or_default();
            // Doorkeeper's generator: SecureRandom.urlsafe_base64(32).
            if token.len() != 43 || !token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') { return Err(format!("token {token:?} is not Doorkeeper's urlsafe base64")); }
            row["token"] = json!("[random]");
        }
        for row in rows["oauth_applications"].as_array_mut().ok_or("no oauth_applications rows")?.iter_mut().filter(|row| row["personal_access_token"] == json!(1)) {
            if row["uid"].as_str().is_none_or(str::is_empty) { return Err("personal application has no uid".into()); }
            row["uid"] = json!("[random]");
        }
        let [token] = live.as_slice() else { return Err(format!("{} live personal tokens", live.len())) };
        let mut shown = 0;
        for line in response["body"].as_array_mut().ok_or("the answer is not markup")? {
            let text = line.as_str().unwrap_or_default();
            shown += text.matches(token.as_str()).count();
            *line = json!(text.replace(token.as_str(), "[token]"));
        }
        if shown != 2 { return Err(format!("the live token is shown {shown} times, not twice")); }
    }
    Ok(())
}

/// D-IBKR-NOECHO: 2.x's IBKR credentials form without the values `form_with scope: :api_key` fills in from `@api_key`.
fn without_echoed_credentials(body: &mut Value) {
    let Some(lines) = body.as_array_mut() else { return };
    for line in lines.iter_mut() {
        let Some(text) = line.as_str() else { continue };
        if !(text.contains(" name=\"api_key[") && text.contains("class=\"form__input")) { continue; }
        let Some(start) = text.find(" value=\"") else { continue };
        let Some(end) = text[start + 8..].find('"').map(|end| start + 8 + end + 1) else { continue };
        *line = json!(format!("{}{}", &text[..start], &text[end..]));
    }
}

/// D-IBKR-RECONNECT: the page 2.x renders for a key without its RSA keys ("generating"), as this crate renders it: the
/// reason and the one way on, Disconnect.
fn as_reconnect(body: &mut Value) -> Result<(), String> {
    let lines = body.as_array_mut().ok_or("no body")?;
    let at = lines.iter().position(|l| l.as_str().is_some_and(|l| l.trim() == "<p aria-busy=\"true\">")).ok_or("2.x no longer renders generating")?;
    if lines.get(at + 2).and_then(Value::as_str).map(str::trim) != Some("</p>") { return Err("2.x's generating paragraph changed".into()); }
    let indent = " ".repeat(lines[at].as_str().unwrap_or_default().len() - lines[at].as_str().unwrap_or_default().trim_start().len());
    lines.splice(at..=at + 2, IBKR_RECONNECT.iter().map(|l| json!(format!("{indent}{l}"))));
    Ok(())
}
const IBKR_RECONNECT: [&str; 13] = [
    "<p class=\"text-danger\">",
    "  \"These keys were set up by an earlier version and can't be used now. Disconnect, then connect again to make new ones.\"",
    "</p>",
    "\" \"",
    "<form action=\"/settings/ibkr_connect\" class=\"button_to\" method=\"post\">",
    "  <input name=\"_method\" type=\"hidden\" value=\"delete\">",
    "  </input>",
    "  <button class=\"button button--danger\" type=\"submit\">",
    "    \"Disconnect\"",
    "  </button>",
    "  <input name=\"authenticity_token\" type=\"hidden\" value=\"[csrf]\">",
    "  </input>",
    "</form>",
];

/// D-LIQUIDATION-ONE-LINE slice 2: a Sell link for a position no longer held answers 200 with a flash run from inside the
/// modal frame, where 2.x answers a bare 404. Everything before that answer, and the rows after it, compare in full.
fn liquidation_gone_divergence(name: &str, v2: &Value, rust: &Value) -> Option<Result<(), String>> {
    if name != "liquidation_missing" { return None; }
    let responses = |v: &Value| v["responses"].as_array().unwrap().clone();
    let (mut theirs, mut ours) = (responses(v2), responses(rust));
    let (Some(v2_last), Some(rust_last)) = (theirs.pop(), ours.pop()) else { return Some(Err("no responses".into())) };
    if let Some(message) = difference(name, &json!({ "responses": theirs, "users": v2["users"], "bots": v2["bots"] }), &json!({ "responses": ours, "users": rust["users"], "bots": rust["bots"] })) {
        return Some(Err(message));
    }
    let body = match &rust_last["body"] { Value::Array(lines) => lines.iter().filter_map(Value::as_str).map(str::trim).collect::<Vec<_>>().join("\n"), other => other.as_str().unwrap_or_default().to_string() };
    Some(if v2_last["status"] != 404 || rust_last["status"] != 200 {
        Err(format!("expected 2.x 404 and this crate 200: 2.x {}, rust {}", v2_last["status"], rust_last["status"]))
    } else if !body.contains(r#"<turbo-stream action="prepend" target="flash">"#) || !body.contains("gone is no longer held.") {
        Err(format!("expected the no-longer-held flash in the modal frame: {}", &body[..body.len().min(800)]))
    } else { Ok(()) })
}

fn listed_divergence(name: &str, scenario: &Value, v2: &Value, rust: &Value) -> Option<Result<(), String>> {
    // A1 serves these historical grid names now: compare the empty rule list and
    // missing-rule delete with 2.x in full, including headers and row snapshots.
    if matches!(name, "not_ported_api_get_rules" | "not_ported_api_delete_rules_1") { return None; }
    let kind = ["unrouted_", "refused_api_", "refused_web_", "fixed_api_", "not_ported_api_", "not_ported_", "stricter_", "missing_"].into_iter().find(|prefix| name.starts_with(prefix))?;
    let responses = |v: &Value| v["responses"].as_array().unwrap().clone();
    let (mut theirs, mut ours) = (responses(v2), responses(rust));
    let (Some(v2_last), Some(rust_last)) = (theirs.pop(), ours.pop()) else { return Some(Err("no responses".into())) };
    // A refused write leaves the bots 2.x changed as they were: its last step's rows hold that (below).
    // So does a refused wizard save (a not_ported_ write whose step snapshots the rows; below, it must have written nothing).
    let v2_bots = if kind == "refused_api_" || kind == "refused_web_" || kind == "fixed_api_" || (kind == "not_ported_" && rust_last["action_snapshot"] == true) { &rust["bots"] } else { &v2["bots"] };
    if let Some(message) = difference(name, &json!({ "responses": theirs, "users": v2["users"], "bots": v2_bots }), &json!({ "responses": ours, "users": rust["users"], "bots": rust["bots"] })) {
        return Some(Err(format!("before its last response: {message}")));
    }
    let step = scenario["steps"].as_array().unwrap().last().unwrap().clone();
    let method = step["form"]["_method"].as_str().map_or_else(|| step["method"].as_str().unwrap().to_string(), str::to_uppercase);
    let named = rust_last["body"].to_string().contains(&format!("{method} {}", step["path"].as_str().unwrap()));
    let without_location = |v: &Value| { let mut v = v.clone(); v["headers"].as_object_mut().unwrap().remove("location"); v };
    Some(match kind {
        "stricter_" if without_location(&v2_last) != without_location(&rust_last) => Err(format!("more than the Location differs:\n  2.x: {v2_last}\n  rust:  {rust_last}")),
        "stricter_" if rust_last["headers"]["location"] != "/" || v2_last["headers"]["location"] == "/" => {
            Err(format!("expected 2.x to go back to the referer and this crate to `/`: 2.x {}, rust {}", v2_last["headers"]["location"], rust_last["headers"]["location"]))
        }
        "stricter_" => Ok(()),
        "not_ported_api_" => {
            // The 501 envelope behind 2.x's own authentication and tool gate (which the api_gated_ scenarios compare).
            let path = step["path"].as_str().unwrap().split('?').next().unwrap();
            let body = format!("{{\"data\":null,\"error\":{{\"code\":\"not_ported\",\"message\":\"{} {path} is not served by this build yet.\"}}}}", step["method"].as_str().unwrap());
            let mut headers = refusal_headers(false);
            headers["content-type"] = json!("application/json; charset=utf-8");
            let expected = json!({ "status": 501, "headers": headers, "body": body });
            let without_snapshot = |v: &Value| json!({ "status": v["status"], "headers": v["headers"], "body": v["body"] });
            if v2_last["status"] == 501 { Err("2.x now answers 501: drop or rename this scenario".into()) }
            else if without_snapshot(&rust_last) != expected { Err(format!("expected the not_ported envelope:\n  expected: {expected}\n  rust:     {rust_last}")) }
            else { Ok(()) }
        }
        "refused_api_" => {
            // Plan §7's second divergence: a write 2.x makes and this build's engine guard refuses, as the 409
            // `write_refused` envelope, having written nothing.
            let body: Value = serde_json::from_str(rust_last["body"].as_str().unwrap_or_default()).unwrap_or_default();
            let unchanged = rust_last["rows_before"] == rust_last["rows_after"] && rust_last["other_rows_before"] == rust_last["other_rows_after"];
            if !v2_last["status"].as_u64().is_some_and(|s| (200..300).contains(&s)) { Err(format!("2.x now refuses ({}): drop or rename this scenario", v2_last["status"])) }
            else if rust_last["status"] != 409 || body["error"]["code"] != "write_refused" || !body["error"]["message"].as_str().is_some_and(|m| m.starts_with("This app can't run that yet: ")) {
                Err(format!("expected the write_refused envelope: {rust_last}"))
            }
            else if !unchanged || rust_last["job_classes"] != json!([]) { Err("the refused write changed rows or enqueued work".into()) }
            else { Ok(()) }
        }
        "fixed_api_" => {
            // A 2.x defect fixed by name (D-API-CREATE-HYPERLIQUID-LIMIT): 2.x refuses its own create and writes nothing;
            // this build makes and starts the bot, a Hyperliquid one with the wizard's limit orders.
            let body: Value = serde_json::from_str(rust_last["body"].as_str().unwrap_or_default()).unwrap_or_default();
            let theirs: Value = serde_json::from_str(v2_last["body"].as_str().unwrap_or_default()).unwrap_or_default();
            let made = rust_last["rows_after"]["bots"].as_array().into_iter().flatten().find(|bot| bot["id"] == body["data"]["id"]).cloned().unwrap_or_default();
            if v2_last["status"] != 422 || !theirs["error"]["message"].as_str().is_some_and(|m| m.contains("Limit ordered")) { Err(format!("2.x no longer refuses with the limit-order error: drop or rename this scenario: {v2_last}")) }
            else if rust_last["status"] != 201 || made["status"] != 1 || made["settings"]["limit_ordered"] != true { Err(format!("expected the bot made and started with limit orders: {rust_last}")) }
            else { Ok(()) }
        }
        "refused_web_" => {
            // D-IDX-COINGECKO (an install with no provider: neither data-api nor a CoinGecko key; A17-4 admits a keyed
            // CoinGecko install): a web write 2.x makes and this build refuses by name, as the flash 2.x prepends for a
            // refusal (422 `engine.write_refused`), having written nothing.
            let unchanged = rust_last["rows_before"] == rust_last["rows_after"] && rust_last["other_rows_before"] == rust_last["other_rows_after"];
            if !v2_last["status"].as_u64().is_some_and(|s| (200..300).contains(&s)) { Err(format!("2.x now refuses ({}): drop or rename this scenario", v2_last["status"])) }
            else if rust_last["status"] != 422 || !rust_last["body"].to_string().contains("run that yet: ") { Err(format!("expected the write_refused flash: {rust_last}")) }
            else if !unchanged { Err("the refused write changed rows".into()) }
            else { Ok(()) }
        }
        "missing_" => {
            // A step with a snapshot (the webhook's): what it wrote and enqueued is 2.x's, key by key; then the answer alone.
            let snapshot = ["action_snapshot", "rows_before", "rows_after", "other_rows_before", "other_rows_after", "may_mutate", "raw_rows", "job_classes"];
            let rust_owned = deltabadger::store::REGISTRY.owned_tables();
            let own = |key: &str| -> Value { Value::Object(rust_last[key].as_object().into_iter().flatten().filter(|(t, _)| rust_owned.contains(&t.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect()) };
            if own("rows_before") != own("rows_after") || own("other_rows_before") != own("other_rows_after") { return Some(Err("the refusal wrote to Rust's own tables".into())); }
            let (v2_rows, rust_rows) = (without_rust_tables(&v2_last), without_rust_tables(&rust_last));
            if let Some(key) = snapshot.iter().find(|key| v2_rows.get(**key) != rust_rows.get(**key)) {
                return Some(Err(format!("the refusal's {key} differs:\n  2.x: {}\n  rust:  {}", v2_rows[*key], rust_rows[*key])));
            }
            let mut rust_last = rust_last.clone();
            for key in snapshot { rust_last.as_object_mut().unwrap().remove(key); }
            let head = step["method"] == "HEAD" || step["form"]["_method"].as_str().is_some_and(|m| m.eq_ignore_ascii_case("head"))
                || step["rack_input"].as_str().is_some_and(|b| b.eq_ignore_ascii_case("_method=head"));
            let page = if head { html::normalize("") } else { html::normalize(&String::from_utf8_lossy(deltabadger::web::assets::find("/404.html").expect("public/404.html is embedded").body)) };
            let expected = json!({ "status": 404, "body": page, "headers": {
                "content-type": "text/html; charset=utf-8", "cache-control": "no-cache",
                "content-security-policy-report-only": masked_nonce(&deltabadger::web::headers::content_security_policy("n")).0,
            } });
            if v2_last["status"] != 404 { Err(format!("2.x now answers {}: drop or rename this scenario", v2_last["status"])) }
            else if rust_last != expected { Err(format!("expected 404 with public/404.html:\n  expected: {expected}\n  rust:     {rust_last}")) }
            else { Ok(()) }
        }
        _ if v2_last["status"] != if kind == "unrouted_" { 404 } else { 200 } => Err(format!("2.x now answers {}: drop or rename this scenario", v2_last["status"])),
        _ if rust_last["status"] != 501 || !named => Err(format!("expected 501 naming `{method} {}`, got {} {}", step["path"], rust_last["status"], rust_last["body"])),
        "not_ported_" => {
            // A refused write (its step snapshots the rows) leaves every row as it was.
            if rust_last["action_snapshot"] == true && (rust_last["rows_before"] != rust_last["rows_after"] || rust_last["other_rows_before"] != rust_last["other_rows_after"]) {
                return Some(Err("the refusal wrote rows".into()));
            }
            let mut expected = v2_last["headers"].clone();
            expected.as_object_mut().unwrap().remove("set-cookie");
            // A frame request that accepts a Turbo Stream gets its refusal as one (layout::not_ported_response); 2.x's page is HTML.
            let sent = &step["headers"];
            // A signal rule's write is a Turbo form's fetch, which names no frame: its refusal is the page.
            if name.starts_with("not_ported_signal_") { expected["content-type"] = json!("text/html; charset=utf-8"); }
            if sent["Turbo-Frame"].is_string() && sent["Accept"].as_str().is_some_and(|a| a.contains("text/vnd.turbo-stream.html")) {
                expected["content-type"] = json!(deltabadger::web::turbo::CONTENT_TYPE);
            }
            if rust_last["headers"] == expected { Ok(()) } else { Err(format!("the refusal's headers are not the page's:\n  2.x: {expected}\n  rust:  {}", rust_last["headers"])) }
        }
        _ => {
            let expected = refusal_headers(SIGNED_IN_REFUSALS.contains(&name));
            if rust_last["headers"] == expected { Ok(()) } else { Err(format!("the refusal's headers:\n  expected: {expected}\n  rust:     {}", rust_last["headers"])) }
        }
    })
}

/// The `unrouted_*` scenarios whose last request is made signed in.
const SIGNED_IN_REFUSALS: [&str; 2] = ["unrouted_get_logout", "unrouted_wizard_order_get"];

/// Every compared header of this crate's 501, and no other: an HTML page with the controllers'
/// default headers and the policy, never stored when the request was signed in, and no `Location`,
/// `Set-Cookie` or `Retry-After`.
fn refusal_headers(signed_in: bool) -> Value {
    json!({
        "content-type": "text/html; charset=utf-8",
        "cache-control": if signed_in { "no-store" } else { "no-cache" },
        "x-frame-options": "SAMEORIGIN",
        "x-xss-protection": "0",
        "x-content-type-options": "nosniff",
        "x-permitted-cross-domain-policies": "none",
        "referrer-policy": "strict-origin-when-cross-origin",
        "content-security-policy-report-only": masked_nonce(&deltabadger::web::headers::content_security_policy("n")).0,
    })
}

#[tokio::test(flavor = "current_thread")]
async fn settings_metrics_panel_matches_recorded_v2_bytes() {
    let (_recording, rust_root, dirs) = recorded_grid("actions_settings_metrics_");
    for dir in dirs.iter().filter(|dir| dir.file_name().is_some_and(|n| n.to_string_lossy().starts_with("actions_settings_metrics_"))) {
        for scope in ["", "de"] {
            let source = dir.join(scope);
            let name = dir.file_name().unwrap().to_str().unwrap();
            let scenario = scenario(&source);
            let recorded: Value = serde_json::from_str(&std::fs::read_to_string(source.join("expected.json")).unwrap()).unwrap();
            assert_eq!(recorded["network"], json!([]));
            let app = web::app(&rust_root.path().join(name).join(scope), scenario["secret_key_base"].as_str().unwrap(), TestClock::at(scenario["at"].as_str().unwrap()));
            app.attach_engine(Default::default());
            app.attach_jobs(Default::default()).unwrap();
            let mut browser = Browser::default();
            for (step, v2) in scenario["steps"].as_array().unwrap().iter().zip(recorded["responses"].as_array().unwrap()) {
                let form: Option<Vec<(&str, &str)>> = step["form"].as_object().map(|form| form.iter().map(|(key, value)| (key.as_str(), value.as_str().unwrap())).collect());
                let headers: Vec<(&str, &str)> = step["headers"].as_object().map(|headers| headers.iter().map(|(key, value)| (key.as_str(), value.as_str().unwrap())).collect()).unwrap_or_default();
                let csrf = match step["csrf"].as_str() { Some("form") => Csrf::Form, Some("header") => Csrf::Header, _ => Csrf::None };
                let answer = browser.send(&app, step["method"].as_str().unwrap(), step["path"].as_str().unwrap(), form.as_deref(), csrf, &headers).await;
                assert_eq!(answer.status as u64, v2["status"].as_u64().unwrap(), "{name}/{scope}");
                let Some(sent) = v2["broadcasts"].as_array() else { continue };
                let changed = name.ends_with("_composition") || name.ends_with("_exchange");
                assert_eq!(sent.len(), usize::from(changed), "2.x callback inventory: {name}/{scope}");
                if changed {
                    let html = app.db(|c| {
                        let market = deltabadger::figures::scripted::Scripted::new(&json!({}), None);
                        let now = deltabadger::figures::at::At::from_sql("2026-09-10T12:00:30Z").unwrap();
                        deltabadger::web::figure::metrics_panel(c, 1, &market, now, "pl", "/pl")
                            .map_err(|e| deltabadger::web::WebError::Task(format!("{e:?}")))
                    }).await.unwrap();
                    assert_eq!(deltabadger::web::turbo::stream("replace", "metrics", &html), sent[0].as_str().unwrap(), "metrics bytes: {name}/{scope}");
                }
            }
        }
    }
}

/// A scenario step sent as the grid sends it (`run`), without the grid's token fallbacks.
async fn send_step(browser: &mut Browser, app: &App, step: &Value) -> Answer {
    let form: Option<Vec<(&str, &str)>> = step["form"].as_object().map(|form| form.iter().map(|(key, value)| (key.as_str(), value.as_str().unwrap())).collect());
    let headers: Vec<(&str, &str)> = step["headers"].as_object().map(|headers| headers.iter().map(|(key, value)| (key.as_str(), value.as_str().unwrap())).collect()).unwrap_or_default();
    let csrf = match step["csrf"].as_str() { Some("form") => Csrf::Form, Some("header") => Csrf::Header, _ => Csrf::None };
    browser.send(app, step["method"].as_str().unwrap(), step["path"].as_str().unwrap(), form.as_deref(), csrf, &headers).await
}

/// Waits until no settings metrics panel is still being computed off its save.
async fn panels_published(app: &App) {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while app.figure_service.panels_pending() > 0 { tokio::time::sleep(std::time::Duration::from_millis(5)).await; }
    }).await.expect("a settings metrics panel was never published");
}

/// The panel a composition save owes its page is computed off the request: the save answers while the figures' compute
/// permit is held, and no panel is published until it is free. Writes committed meanwhile (an amount, which owes no
/// panel of its own, and the owner hiding balances) are not lost: the page ends on the panel of the latest rows.
#[tokio::test(flavor = "current_thread")]
async fn settings_metrics_panel_is_computed_off_the_request_and_ends_on_the_latest_rows() {
    let (_recording, rust_root, dirs) = recorded_grid("actions_settings_metrics_composition");
    let name = "actions_settings_metrics_composition";
    let Some(dir) = dirs.iter().find(|dir| dir.file_name().is_some_and(|n| n == name)) else { return };
    let scenario = scenario(dir);
    let app = web::app(&rust_root.path().join(name), scenario["secret_key_base"].as_str().unwrap(), TestClock::at(scenario["at"].as_str().unwrap()));
    app.attach_engine(Default::default());
    app.attach_jobs(Default::default()).unwrap();
    let (save, before) = scenario["steps"].as_array().unwrap().split_last().unwrap();
    let mut browser = Browser::default();
    for step in before { send_step(&mut browser, &app, step).await; }
    let streams: Vec<&str> = save["broadcasts"].as_array().unwrap().iter().map(|s| s.as_str().unwrap()).collect();
    let mut observer = ActionObserver::open(&app, browser.cookie.as_deref(), &streams).await.unwrap();
    let panels = |sent: Vec<String>| -> Vec<String> { sent.into_iter().filter(|p| p.contains("target=\"metrics\"")).collect() };

    let permit = app.figure_service.compute().acquire_owned().await.unwrap();
    let answer = tokio::time::timeout(std::time::Duration::from_secs(10), send_step(&mut browser, &app, save)).await
        .expect("the save waited for its metrics panel's computation");
    assert_eq!(answer.status, 200);
    assert!(panels(observer.drain(&app).await.unwrap()).is_empty(), "the panel was computed on the request, under the writer's connection");
    let mut amount = save.clone();
    amount["form"] = json!({"bots_dca_multi_asset[quote_amount]": "37.25"});
    assert_eq!(send_step(&mut browser, &app, &amount).await.status, 200);
    app.db(|c| Ok(c.execute("UPDATE users SET hide_balances = 1 WHERE id = 1", [])?)).await.unwrap();
    drop(permit);
    panels_published(&app).await;
    let sent = panels(observer.drain(&app).await.unwrap());

    let render = |hidden: bool| app.db(move |c| {
        c.execute("UPDATE users SET hide_balances = ?1 WHERE id = 1", [hidden])?;
        let market = deltabadger::figures::scripted::Scripted::new(&json!({}), None);
        let now = deltabadger::figures::at::At::from_sql("2026-09-10T12:00:30Z").unwrap();
        deltabadger::web::figure::metrics_panel(c, 1, &market, now, "pl", "/pl").map_err(|e| deltabadger::web::WebError::Task(format!("{e:?}")))
    });
    let shown = render(false).await.unwrap();
    let latest = render(true).await.unwrap();
    assert_ne!(shown, latest, "hiding balances changes the panel");
    assert_eq!(sent.last().map(String::as_str), Some(deltabadger::web::turbo::stream("replace", "metrics", &latest).as_str()), "the page ends on the latest rows' panel");
}

#[tokio::test(flavor = "current_thread")]
async fn hyperliquid_limit_control_matches_recorded_v2_bytes() {
    let (_recording, rust_root, dirs) = recorded_grid("venue_bot_page_hyperliquid_limit_lock");
    let name = "venue_bot_page_hyperliquid_limit_lock";
    // PAGES may select another part of the grid; the unfiltered gate always includes this scenario.
    let Some(dir) = dirs.iter().find(|dir| dir.file_name().is_some_and(|file| file == name)) else { return };
    let scenario = scenario(dir);
    let recorded: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("expected.json")).unwrap()).unwrap();
    assert_eq!(recorded["network"], json!([]), "the page oracle must not reach the network");
    let app = web::app(&rust_root.path().join(name), scenario["secret_key_base"].as_str().unwrap(), TestClock::at(scenario["at"].as_str().unwrap()));
    app.attach_engine(std::sync::Arc::new(tokio::sync::Notify::new()));
    app.attach_jobs(Default::default()).unwrap();
    let mut browser = Browser::default();
    let mut controls = 0;
    for (step, v2) in scenario["steps"].as_array().unwrap().iter().zip(recorded["responses"].as_array().unwrap()) {
        let form: Option<Vec<(&str, &str)>> = step["form"].as_object().map(|form| form.iter().map(|(key, value)| (key.as_str(), value.as_str().unwrap())).collect());
        let headers: Vec<(&str, &str)> = step["headers"].as_object().map(|headers| headers.iter().map(|(key, value)| (key.as_str(), value.as_str().unwrap())).collect()).unwrap_or_default();
        let csrf = match step["csrf"].as_str() { Some("form") => Csrf::Form, Some("header") => Csrf::Header, Some("both") => Csrf::Both, _ => Csrf::None };
        let answer = browser.send(&app, step["method"].as_str().unwrap(), step["path"].as_str().unwrap(), form.as_deref(), csrf, &headers).await;
        if let Some(diff) = difference(name, &json!({ "responses": [v2_answer(v2, step)] }), &json!({ "responses": [rust_answer(&answer, step)] })) {
            panic!("{}: {diff}", step["path"]);
        }
        if step["path"].as_str().unwrap().contains("/bots/") {
            // Keep every byte of the control and its explanation, excluding only the form's random CSRF token.
            let control = |body: &str| body.split("<form").find(|form| form.contains("[limit_ordered]"))
                .and_then(|form| form.split_once("\n  <div class=\"toggle-group\">"))
                .and_then(|(_, control)| control.split_once("</form>"))
                .map(|(control, _)| control.to_string()).expect("the page contains its limit-order control");
            assert_eq!(control(&answer.body), control(v2["body"].as_str().unwrap()), "limit-order control: {}", step["path"]);
            controls += 1;
        }
    }
    assert_eq!(controls, 4 + 2, "four stored-flag/status combinations and two translated controls");
}

/// Counts the named broker-surface witnesses without rendering. Replay checks these against the actual pages.
fn expected_broker_pages(name: &str, scenario: &Value) -> usize {
    let steps = scenario["steps"].as_array().unwrap();
    if name == "bots_empty_not_admin" {
        return steps.iter().filter(|s| s["method"] == "GET" && s["path"] == "/bots").count();
    }
    if name == "bots_empty_first_visit" {
        return steps.iter().filter(|s| s["path"].as_str().is_some_and(|p| p.ends_with("?auto_open=true"))).count();
    }
    // A18's D-STOCKS-RETIRED witnesses: 2.x's write redraws the stocks widget.
    if STOCKS_WITNESSES.contains(&name) { return 1; }
    if ["settings_page_connect_", "settings_frame_connect_", "settings_connection_state_", "settings_pref_invalid_stored_", "redeploy_", "settings_market_data_"].iter().any(|prefix| name.starts_with(prefix)) {
        return steps.iter().filter(|s| s["method"] == "GET" && s["path"].as_str().is_some_and(|p| p.ends_with("/settings/connect"))).count();
    }
    0
}

/// D-CHOOSER-SKIPPED: New bot answers with the wizard's first step where 2.x drew the chooser. A browser follows the redirect (a
/// frame visit too), so the page it holds next, and the token the next step sends, is that step's, as it was 2.x's chooser's;
/// the step itself is not one of the scenario's answers.
async fn follow_skipped_chooser(app: &App, browser: &mut Browser, path: &str, answer: &Answer, headers: &[(&str, &str)]) {
    if answer.status != 302 || !path.split('?').next().unwrap_or_default().ends_with("/bots/new") { return }
    let Some(to) = answer.header("location").filter(|to| to.ends_with("/bots/dca_single_assets/pick_exchange/new")).map(str::to_string) else { return };
    let frame: Vec<(&str, &str)> = headers.iter().filter(|(name, _)| name.eq_ignore_ascii_case("turbo-frame")).copied().collect();
    browser.send(app, "GET", &to, None, Csrf::None, &frame).await;
}

/// D-INDEX-IN-ASSETS (PLAN-index-in-wizard): 2.x's index wizard, its CoinGecko and index steps, has no entry of its own now (the
/// index is picked on the DCA wizard's Assets step and its exchange, key and quote steps are drawn in the sheet), so these
/// recorded walks of it are no longer compared. What they proved is walked by this file's index_in_wizard_ tests on the same
/// recorded installs, the created bots compared with the ones 2.x created.
const RETIRED_INDEX_WIZARD: [&str; 17] = [
    "wizard_index_alpaca", "wizard_index_alpaca_key", "wizard_index_crypto_picker", "wizard_index_expired_session", "wizard_index_kraken_key",
    "wizard_index_kucoin_key", "wizard_index_layer1_binance", "wizard_index_locales", "wizard_index_member_count", "wizard_index_stale_step",
    "wizard_index_top_alpaca", "wizard_index_top_coingecko", "wizard_index_unconfigured", "wizard_index_unconfigured_member",
    "wizard_setup_coingecko_bad_key", "wizard_setup_coingecko_non_admin", "wizard_setup_coingecko_ok",
];

/// The owner's rule for a bot that changes exchange or account, or merges (left orders cancelled in the bot): 2.x's refusal
/// of a signal bot's exchange change while it has open orders, and of a merge whose source rests orders on another venue, is
/// no longer this build's answer. Both are walked by tests/two_accounts_names_merge.rs and tests/web_actions.rs (mod merge).
const RETIRED_OPEN_ORDERS: [&str; 2] = ["signal_action_exchange_open_orders", "merge_new_open_orders_elsewhere"];
fn retired(name: &str) -> bool { RETIRED_INDEX_WIZARD.contains(&name) || RETIRED_OPEN_ORDERS.contains(&name) }

/// 2.x's scenario inventory (the recorded `inventory`), frozen.
fn page_inventory() -> Value {
    let path = common::frozen("pages-inventory", |d| d.join("inventory.json").is_file()).join("inventory.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// This only enumerates 2.x's scenario descriptions: no installs, requests or recording cache.
#[test]
fn page_grid_selection_is_complete_and_disjoint() {
    use std::collections::BTreeSet;
    use sha2::{Digest, Sha256};
    let inventory = page_inventory();
    let all = inventory["all"].as_object().unwrap();
    let full: BTreeSet<&str> = all.keys().map(String::as_str).collect();
    let selected: BTreeSet<&str> = inventory["selected"].as_array().unwrap().iter().map(|n| n.as_str().unwrap()).collect();
    let pages = std::env::var("PAGES").unwrap_or_default();
    let prefixes: Vec<&str> = pages.trim_end_matches(',').split(',').collect();
    assert_eq!(selected, full.iter().copied().filter(|name| prefixes.iter().any(|prefix| name.starts_with(prefix))).collect());
    assert!(!selected.is_empty(), "the grid is empty: no scenario name starts with a prefix in PAGES");
    for (key, expected) in [("shards", &full), ("selected_shards", &selected)] {
        let shards = inventory[key].as_array().unwrap();
        assert_eq!(shards.len(), 5);
        let mut union = BTreeSet::new();
        for (shard, names) in shards.iter().enumerate() {
            for name in names.as_array().unwrap().iter().map(|n| n.as_str().unwrap()) {
                assert!(union.insert(name), "{key}: {name} occurs in multiple shards");
                let hash = u64::from_be_bytes(Sha256::digest(name)[..8].try_into().unwrap());
                assert_eq!(hash % 5, shard as u64, "{key}: unstable shard for {name}");
            }
        }
        assert_eq!(&union, expected, "{key}: sharding must neither drop nor add scenarios");
    }
    // These tests may skip on PAGES selections, but their witnesses must exist in the full gate.
    for name in ["twin_index_member", "twin_index_departed", "twin_index_off", "twin_basket_member",
                 "twin_signal_rules", "twin_signal_basket_buy", "twin_signal_basket_sell", "venue_bot_page_hyperliquid_limit_lock", "settings_page_account_pt"] {
        assert!(full.contains(name), "the unfiltered gate must include {name}");
    }
    let countdown_pages: usize = all.iter().filter(|(name, _)| name.starts_with("countdown_")).map(|(_, s)| s["steps"].as_array().unwrap().len() - 2).sum();
    let broker_gate_pages: usize = all.iter().map(|(name, s)| expected_broker_pages(name, s)).sum();
    let index_rule_pages = full.iter().filter(|name| name.starts_with("twin_index_")).count();
    let signal_rule_pages = full.iter().filter(|name| **name == "twin_signal_rules").count();
    let split_menu_pages = full.iter().filter(|name| **name == "twin_basket_member").count();
    assert_eq!(index_rule_pages, 1 + 1 + 1, "D-COND-FORMS-INDEX: member, departed member and switched-off rule witnesses");
    assert_eq!(signal_rule_pages, 1, "D-COND-FORMS-SIGNAL: the signal rule witness");
    assert_eq!(split_menu_pages, 1, "D-SPLIT-BOT-MENU: the basket menu witness");
    assert_eq!(full.iter().filter(|name| name.starts_with("actions")).count(), 254 + 2 + 6 + 1 + 2 + 4,
               "PAGES=actions includes two amounts typed key by key, six settings metrics cases, the wash-sale Stop, WS-4a's two saves carrying the selling warning and WS-4b's four that ask the question");
    for name in RETIRED_INDEX_WIZARD.iter().chain(&RETIRED_OPEN_ORDERS) { assert!(full.contains(name), "{name}: retired, so it must be one of 2.x's scenarios"); }
    assert_eq!(RETIRED_INDEX_WIZARD.len(), 17);
    let dirs: Vec<PathBuf> = full.iter().filter(|name| !retired(name)).map(PathBuf::from).collect();
    {
        let hook = |dir: &&PathBuf| dir.file_name().is_some_and(|n| ["hook_", "missing_hook_", "override_"].iter().any(|p| n.to_string_lossy().starts_with(p)));
        assert_eq!(dirs.iter().filter(hook).count(), 29 + 23 + 1, "the signal webhook (pages_signals.rb): twenty-nine compared whole, two of them calls accepted (plan 8d), twenty-three the router's 404 (methods, overrides, paths); and a settings update under the override header");
        assert_eq!(dirs.iter().filter(|dir| !hook(dir) && !dir.file_name().is_some_and(|n| n.to_string_lossy().starts_with("actions_") || n.to_string_lossy().starts_with("settings_"))).count(), 160 + 3 + 9 + 2 + 6 + 3 + 49 + 68 + 61 + 38 + 1 + 2 + 1 + 2 + 1 + 10 + 27 + 1 + 1 + 7 + 2 + 1 + 10 + 1 + 5 + 11 + 1 + 21 + 1 - 3 + 28 + 1 + 4 + 29 + 3 + 28 + 7 + 4 + 2 + 10 - 1 + 6 + 2 + 8 + 31 + 10 + 39 + 32 + 34 - 3 - 2 + 78 + 4 + 7 + 3 + 1 + 2 - 1 + 1 - 17 - 2, "completed read-only baseline (less the two open-order refusals RETIRED_OPEN_ORDERS retires; less D-INDEX-IN-ASSETS's seventeen retired index wizard scenarios, RETIRED_INDEX_WIZARD: the index is picked on the Assets step now, walked by this file's index_in_wizard_ tests; merge_create_repeat, a second Confirm after the merge answered, refused as missing; 3.0 A26 drops not_ported_wizard_index_confirm_settings: the legacy settings step restarts the wizard now, D-LEGACY-STALE-CREATE, pinned in tests/serve.rs; 3.0 A25's two /jobs answers kept from 2.x: signed out, and a non-admin's 404; 3.0 A22's api_create_start_at_repeated, a wall time Tallinn repeats taken at its earlier occurrence; 3.0 A20's seven tooltip_ hover cards and three broadcasts_fetch_open_orders refreshes; 3.0 A17-1's four CoinGecko wizard scenarios: the key step saved, refused and a member's, and Top coins on Kraken to its bot page; 3.0 A16's seventy-eight signup_ and password_ scenarios: signup open, closed and signed in, the reset request, link, new password with and without two-factor, the mailed flow, and the link's end on a password or email change; 3.0 A12-1's thirty-four api_tax_ scenarios on the tax report routes, in place of the download route's three gated and not_ported_ ones; 3.0 A11's thirty-five api_tracker_ scenarios on the tracker routes, less the list route's three gated and not_ported_ ones; 3.0 A8's thirty-one bot_csv_ export and import scenarios, with the market-closed weekend page and the expired start on bots that are not stopped), with D5b's two missing_ connect scenarios and the one not_ported_ (a venue no tracker key step serves), the venue pages (eight served, one refused), the selling pages (three served, in place of two refusals; the base cap's page served in place of its refusal, slice 6d-2), the venue basket pages (seven served, in place of the one refusal), the asset search on each venue, the wizard's chooser and order switch (twelve served, one unrouted GET), its asset and exchange steps (ten served), its broker, key and quote steps to a created bot (nine served), the signal tile and the IBKR key step (two not_ported_), the first empty bots page that opens it (two), the index wizard (twelve served, its Kraken, Alpaca Top Coins and Binance Layer 1 bots among them; its legacy settings step one not_ported_), the crypto index bot pages on Kraken and Binance (two), the IBKR key step reached from the nested venue frame (one not_ported_, as a stream), the KuCoin wizard (plan K O6: a basket to its bot, its key step from the nested frame, and a Top coins index bot), and the REST API's (sixty-three on the nine served reads' tokens and grants, ten on the four venue reads' lookups and venue answers, twelve on the routes it gates but does not serve, three on typed creates, nine unrouted paths, seven on parameters, one on conditional GETs and one on an install without an admin; sixty-one on the six bot writes: six per route on its tokens, grants, ids and malformed bodies, five on settings values, fourteen on lifecycle states one start the engine guard refuses, the broadcasts an open page hears (in English and in its owner's German), encoded path ids and two oversized parameters), and plan CB T6's market-cap baskets (an Alpaca page and a venue page served, in place of the one refusal), and plan 8c-1's signal bot pages (ten, pages_signals.rb signal_page_), and plan 8c-2's signal bot writes (twenty-seven: nineteen signal_action_ compared whole, three of them the starts and the settings save plan 8d admits, seven api_signal_ on BotApi's lifecycle, one of them the start 8d admits, one not_ported_signal_ wash-sale question), and the web's own lifecycle writes from a /de/ page heard in the owner's Polish, and Hyperliquid's limit-order lock on stopped and working bots with either stored flag, and plan 8e's signal wizard (six served in place of the tile's one not_ported_, one not_ported_ key step on a venue no signal bot runs on, and one not_ported_ save of a bot whose page asks the wash-sale question), and the rebalancing pages in place of their refusal (RP1: three served, one not_ported_ removed), and the selling multi-asset basket page (RP4), and the dashboard's ten reorder_ drags, and PLAN-wash-sale WS-3's five Stops on an account with the rule on or the question unanswered (two REST on a basket, one REST and two web on a signal bot), and the bot menu's Follow index and Change the index (twenty-one follow_index_, and one refused_web_ on a CoinGecko install), less plan IBKR B1's three stock-gate scenarios retired (bots_empty_stocks_active, wizard_stocks_inactive, wizard_stocks_inactive_member: D-STOCKS-NO-GATE), and the dashboard's Merge (twenty-eight merge_: fourteen on the modal, fourteen on the merge itself; and one refused_web_ merge onto a venue this build does not run), and CE-2's four twin_ pages (an index bot's rule forms against its basket twin's), and the dashboard's ten reorder_ drags, and PLAN-wash-sale WS-3's five Stops on an account with the rule on or the question unanswered (two REST on a basket, one REST and two web on a signal bot), and the bot menu's Follow index and Change the index (twenty-one follow_index_, and one refused_web_ on a CoinGecko install), less plan IBKR B1's three stock-gate scenarios retired (bots_empty_stocks_active, wizard_stocks_inactive, wizard_stocks_inactive_member: D-STOCKS-NO-GATE), and the dashboard's Merge (twenty-eight merge_: fourteen on the modal, fourteen on the merge itself; and one refused_web_ merge onto a venue this build does not run), and the dashboard's Split (twenty-seven split_: thirteen on the modal, fourteen on the split itself; and two refused_web_: a split on Interactive Brokers, and one of a basket whose liquidation rows this build does not read), and CE-4's three twin_signal_ pages (a signal bot's rule forms against its basket twins'), and slice 6c-5's four redeploy_ answers (a Yes, a refused second Yes, a No, a stale Clear), and AUDIT #6's two rebalance resolution flows, and PLAN-wash-sale WS-4a's eleven rule-on pages in place of the one not_ported_ (eight bot_wash_ on baskets: the locks, the selling warning and its acknowledgement; two missing_wash_ 404s; one signal_page_wash_rule), less the dashboard's one not_ported_ list (D-DASHBOARD-REFUSED-TILE: a refused bot is listed plain, pinned in tests/serve.rs), and PLAN-wash-sale WS-4b's seven question pages in place of the one not_ported_ (six on baskets: the modal, its answers, a missing_ 404; one Sell confirmation that asks it; the signal rule write and the signal wizard save are served under their own names), and 3.0 plan A3's two bot pages while a rebalance sells or buys, and 3.0 plan A4's eight cancel_order_ answers (a cancel, a refusal in English and German, an invalid key, an imported row, a missing and a deleted bot, signed out; one missing_ row 404), and 3.0 plan A9 O1's eight orders answers (six api_orders_ on the refusals before the venue, and slice O2's two api_orders_cancel_ sent in place of their not_ported_; O4 retires the two not_ported_api_orders_ placements past them, which only an engine answers: tests/orders_api.rs), and 3.0 plan A10's thirty-nine bot creates (api_create_*, fixed_api_create_dca_hyperliquid, refused_api_create_signal_ibkr; not_ported_api_create_bot is served now)");
        assert_eq!(dirs.iter().filter(|dir| dir.file_name().is_some_and(|n| n.to_string_lossy().starts_with("settings_"))).count(), 413 + 3 + 45 + 52 + 5 + 1 + 71 + 55 - 3 + 24 + 19 + 21 + 15 + 27, "A21's twenty-seven settings_app_update_ pages (five platform markers by five states, German, a member); A20's fifteen settings_email_ and settings_api_docs writes and downloads; complete S1 inventory, A18's twenty-one stocks and platform writes (settings_stocks_, settings_platform_), A17-1's nineteen market-data and tracker CoinGecko scenarios, D5b's connect flow (its Kraken key form served now), the preference writes, the following client's card, the switch back to the default locale, the settings dialog (two more sections, in-place confirms, the page behind a language change) and the key routes on Kraken, Binance and KuCoin (fifty-four), less plan IBKR B1's three retired Alpaca catalog states (settings_connection_state_stocks_paper, _stocks_live, _catalog: D-ALPACA-CATALOGUE)");
        assert_eq!(dirs.iter().filter(|dir| dir.file_name().is_some_and(|n| n.to_string_lossy().starts_with("actions_"))).count(), 197 + 53 + 4 + 2 + 6 + 1 + 2 + 4, "action inventory with six settings metrics cases (with the five ⇄ rotations and nine sell-settings writes, twenty-two Kraken/Binance venue actions, fifty on their baskets, plan CB T4's three saves of a crypto basket with settled rebalance history, plan CB T5's four market-cap saves, and two amounts typed key by key, and a basket's Stop with the wash-sale rule on, and WS-4a's two settings saves of a selling basket that carry the selling warning, and WS-4b's four that ask the question: two saves, the start dialog and the start)");
        assert_eq!(dirs.len(), 27 + 23 + 2 + 1 + 160 + 3 + 9 + 2 + 6 + 3 + 49 + 68 + 61 + 38 + 1 + 2 + 1 + 2 + 1 + 10 + 27 + 1 + 197 + 53 + 4 + 2 + 413 + 3 + 45 + 52 + 5 + 1 + 71 + 55 + 1 + 6 + 7 + 2 + 1 + 10 + 1 + 6 + 11 + 1 + 21 + 1 - 6 + 24 + 28 + 1 + 4 + 29 + 3 + 28 + 7 + 4 + 2 + 10 + 2 - 1 + 6 + 4 + 2 + 8 + 31 + 10 + 39 + 32 + 34 - 3 - 2 + 78 + 23 + 21 + 25 + 27 + 1 + 2 - 1 + 1 - 17 - 2, "RETIRED_OPEN_ORDERS retires two open-order refusals; D-INDEX-IN-ASSETS retires seventeen index wizard scenarios (RETIRED_INDEX_WIZARD); merge_create_repeat, a second Confirm refused as missing; 3.0 A26 drops not_ported_wizard_index_confirm_settings; 3.0 A25's jobs_requires_sign_in and missing_jobs_not_admin; 3.0 A22's api_create_start_at_repeated; 3.0 A21's twenty-seven settings_app_update_ pages; 3.0 A20's twenty-five (seven tooltip_, three broadcasts_fetch_open_orders, fifteen settings_); 3.0 A18's twenty-one settings_stocks_ and settings_platform_ scenarios; 3.0 A17-1's twenty-three CoinGecko scenarios (nineteen settings_, four wizard_); a scenario was dropped or added without this count (A12-1's thirty-four api_tax_ less the three tax download gates, and O4's two retired not_ported_api_orders_ placements; including the Hyperliquid limit-order lock and six settings metrics cases, and slice 7s's price status line, plus AUDIT #6's two rebalance resolution flows)");
        assert_eq!(countdown_pages, 4, "the pages where 2.x knows a time this build does not: the listed divergence grew or shrank");
        assert_eq!(broker_gate_pages, 30 + 3 + 10 + 3 + 5 + 9 + 6, "2.x's pages with a broker-only surface (without_broker_gate): Connect in each locale as a page and a frame, its three provider states and ten preference refusals that redraw it, the empty bots page for a member (twice) and on the first visit, the five Connect pages slice 6c-5's redeploy_ answers start from, the nine A17-1 settings_market_data_ writes start from, and A18's six stocks writes 2.x answers with the widget");
    }
    println!("{} scenarios; {} selected; shard counts {:?}; {countdown_pages} countdown and {broker_gate_pages} broker pages", full.len(), selected.len(),
             inventory["shards"].as_array().unwrap().iter().map(|s| s.as_array().unwrap().len()).collect::<Vec<_>>());
}

#[tokio::test(flavor = "current_thread")]
async fn v2_and_rust_serve_the_same_pages_shard_1() { replay_page_shard(0).await; }

#[tokio::test(flavor = "current_thread")]
async fn v2_and_rust_serve_the_same_pages_shard_2() { replay_page_shard(1).await; }

#[tokio::test(flavor = "current_thread")]
async fn v2_and_rust_serve_the_same_pages_shard_3() { replay_page_shard(2).await; }

/// The shard hang: `run` dropped its key server right after a scenario had spent the test task's coop budget.
#[test]
fn a_mock_server_dropped_with_the_coop_budget_spent_does_not_hang() {
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let server = wiremock::MockServer::start().await;
            tokio::task::yield_now().await;
            for _ in 0..128 { tokio::task::consume_budget().await; }
            common::drop_mock_server(server).await;
        });
        done.send(()).unwrap();
    });
    finished.recv_timeout(std::time::Duration::from_secs(20)).expect("dropping the mock server hung");
}

#[tokio::test(flavor = "current_thread")]
async fn v2_and_rust_serve_the_same_pages_shard_4() { replay_page_shard(3).await; }

#[tokio::test(flavor = "current_thread")]
async fn v2_and_rust_serve_the_same_pages_shard_5() { replay_page_shard(4).await; }

/// What the page grid is doing now, and since when: the watchdog's view of a shard (one per test process under nextest).
/// The scenario, the step within it, and when that began.
static PROGRESS: std::sync::Mutex<(String, String, Option<std::time::Instant>)> = std::sync::Mutex::new((String::new(), String::new(), None));

/// Says what the grid starts now, a scenario (`step` false) or one of its steps: on stderr (shown when the shard fails or
/// times out) and to the watchdog.
fn progress(what: String, step: bool) {
    eprintln!("{what}");
    let mut now = PROGRESS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if step { now.1 = what } else { *now = (what, String::new(), None) }
    now.2 = Some(std::time::Instant::now());
}

/// A replay step takes seconds and a whole shard a few minutes. One that makes no progress for `STALL` is hung: the
/// watchdog names the step and ends the process, instead of the shard holding CI to its 60-minute limit. A thread of its
/// own, because a hang can be a blocked thread, which no timer of the test's single-threaded runtime would ever wake.
/// ponytail: exits without cleanup, so the shard's temporary installs stay behind; the run fails either way.
const STALL: std::time::Duration = std::time::Duration::from_secs(180);
/// Shards replaying now: the watchdog acts only while one is (a plain `cargo test` runs other tests in the same process).
static REPLAYING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
fn start_watchdog() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        std::thread::spawn(|| loop {
            std::thread::sleep(std::time::Duration::from_secs(5));
            if REPLAYING.load(std::sync::atomic::Ordering::SeqCst) == 0 { continue }
            let stalled = {
                let (scenario, step, since) = &*PROGRESS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                since.filter(|since| since.elapsed() > STALL).map(|since| format!("{scenario} {}: no progress for {:?}", step.trim(), since.elapsed()))
            };
            if let Some(stalled) = stalled {
                eprintln!("page grid hung: {stalled}");
                eprintln!("page grid threads: {}", threads());
                // The stacks say what a spinning thread runs (CI installs gdb; its runner's sudo needs no password).
                let pid = std::process::id().to_string();
                let gdb = std::process::Command::new("sudo").args(["-n", "gdb", "-p", &pid, "-batch", "-ex", "thread apply all bt 40"]).output();
                if let Ok(out) = gdb { eprintln!("page grid stacks:\n{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)); }
                std::process::exit(101);
            }
        });
    });
}

/// This process's threads by name, state and kernel wait (Linux's /proc): a hung shard says whether its blocking pool
/// filled up (tokio's blocking threads are named `tokio-runtime-w`) or where its threads wait. Empty off Linux.
fn threads() -> String {
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else { return String::new() };
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for task in tasks.flatten().map(|task| task.path()) {
        let read = |file: &str| std::fs::read_to_string(task.join(file)).unwrap_or_default().trim().to_string();
        let stat = read("stat");
        let state = stat.rsplit_once(") ").and_then(|(_, rest)| rest.split(' ').next()).unwrap_or("?").to_string();
        *counts.entry(format!("{} {state} {}", read("comm"), read("wchan"))).or_default() += 1;
    }
    let total: usize = counts.values().sum();
    format!("{total}: {}", counts.iter().map(|(what, n)| format!("{n}× {what}")).collect::<Vec<_>>().join(", "))
}

async fn replay_page_shard(shard: usize) {
    let measured = std::time::Instant::now();
    let (_v2_root, rust_root, dirs) = recorded_grid(&format!("shard-{shard}"));
    // The frozen shard replays every scenario the inventory puts in it: none dropped, none added.
    let names: Vec<String> = dirs.iter().map(|d| d.file_name().unwrap().to_string_lossy().into_owned()).collect();
    let mut want: Vec<String> = page_inventory()["shards"][shard].as_array().unwrap().iter().map(|n| n.as_str().unwrap().to_string()).collect();
    want.sort();
    assert_eq!(names, want, "page shard {}: the frozen recording's scenarios are the inventory's", shard + 1);
    eprintln!("page shard {}: {} scenarios; recording/setup {:?}", shard + 1, dirs.len(), measured.elapsed());
    let replay = std::time::Instant::now();
    start_watchdog();
    // Counted while this shard replays, a panic's unwinding included.
    struct Replaying;
    impl Drop for Replaying { fn drop(&mut self) { REPLAYING.fetch_sub(1, std::sync::atomic::Ordering::SeqCst); } }
    REPLAYING.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let _replaying = Replaying;
    let mut failures = vec![];
    for dir in &dirs {
        let name = dir.file_name().unwrap().to_string_lossy().to_string();
        if retired(&name) { continue }
        if name.starts_with("actions_") { assert!(dir.join("de/scenario.json").is_file(), "missing German variant: {name}"); }
        if ["actions_single_amount", "actions_single_start", "actions_start_missed_false", "actions_start_missed_true"].contains(&name.as_str()) {
            for scope in ["crypto", "crypto_de"] { assert!(dir.join(scope).join("scenario.json").is_file(), "missing {scope} variant: {name}"); }
        }
        for scope in ["", "de", "crypto", "crypto_de"].into_iter().filter(|scope| scope.is_empty() || dir.join(scope).is_dir()) {
        let dir = &dir.join(scope);
        // Shown with the captured output when the shard fails or times out: the last name is the scenario it stopped in.
        let count = std::fs::read_dir("/proc/self/task").map_or(String::new(), |tasks| format!(", {} threads", tasks.count()));
        progress(format!("page shard {}: {name}/{scope} (+{:.1?}{count})", shard + 1, replay.elapsed()), false);
        let scenario = scenario(dir);
        let (mut countdown_pages, mut broker_gate_pages, mut index_rule_pages, mut signal_rule_pages, mut split_menu_pages, mut jobs_rows, mut market_data_frames, mut small_tickers, mut locale_selects, mut alert_sections) = (0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
        let mut stopped_inputs = 0;
        let recorded: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("expected.json")).unwrap()).unwrap();
        let mut answers: Vec<Value> = recorded["responses"].as_array().unwrap().iter().zip(scenario["steps"].as_array().unwrap()).map(|(answer, step)| v2_answer(answer, step)).collect();
        let v2_countdowns: Vec<Vec<String>> = if name.starts_with("countdown_") { answers.iter_mut().map(|answer| without_countdown(&mut answer["body"])).collect() } else { vec![] };
        let v2 = json!({ "responses": answers, "users": recorded["users"], "bots": recorded["bots"] });
        if let Some(message) = unmet_expectation(&format!("{name}/{scope}"), &scenario, &v2) { failures.push(message); }
        // A page that reached the network in 2.x was compared on whatever the network said: no scenario may.
        let network = recorded["network"].as_array().expect("pages.rb records the network calls a scenario made");
        if !network.is_empty() { failures.push(format!("{name}/{scope}: 2.x reached the network: {network:?}")); }
        // 2.x must leave the bots as the grid built them (the copy this crate runs on was taken before 2.x's requests).
        let built = rows(&rust_root.path().join(&name).join(scope), "bots", &BOT_COLUMNS);
        // A wizard's last step creates a bot (it declares `may_mutate`), and the rows it writes are compared step by step.
        let creates = scenario["steps"].as_array().unwrap().iter().any(|step| step["may_mutate"].as_array().is_some_and(|tables| tables.iter().any(|t| t == "bots")));
        if !name.starts_with("actions_") && !creates && recorded["bots"] != built { failures.push(format!("{name}/{scope}: 2.x changed a bot while it rendered:\n  before: {built}\n  after:  {}", recorded["bots"])); }
        let (pending_txs, pending_bots, waiting_bots) = pending_market(&rust_root.path().join(&name).join(scope));
        let mut rust = run(&rust_root.path().join(&name).join(scope)).await;
        // The listed 3.0 tracker tabs (tabs_3_0): the populated index in its scope frame, or the first-sync page.
        let mut v2 = v2;
        no_wizard_reset(&scenario, &mut v2, &mut rust);
        settings_as_read(&scenario, &mut v2, &mut rust);
        let framed: Vec<bool> = rust["responses"].as_array().unwrap().iter().map(|a| a["body"].as_array().is_some_and(|lines| lines.iter().any(|l| l.as_str().is_some_and(|l| l.contains("id=\"tracker_scope\""))))).collect();
        for (answer, framed) in v2["responses"].as_array_mut().unwrap().iter_mut().zip(framed.into_iter().chain(std::iter::repeat(false))) {
            let Some(raw) = answer.as_object_mut().unwrap().remove("tracker_raw") else { continue };
            let raw = raw.as_str().unwrap();
            let page = if framed { tabs::tracker_page(raw) } else { tabs::first_sync_page(raw) }.unwrap_or_else(|e| panic!("{name}/{scope}: {e}"));
            answer["body"] = json!(html::normalize(&page));
        }
        for answer in v2["responses"].as_array_mut().unwrap() { without_market_data_contents(&mut answer["body"]); without_locale_selection(&mut answer["body"]); }
        for answer in rust["responses"].as_array_mut().unwrap() {
            market_data_frames += without_market_data_contents(&mut answer["body"]);
            locale_selects += without_locale_selection(&mut answer["body"]);
            without_low_funds(&mut answer["body"]);
            split_menu_pages += without_split_item(&mut answer["body"]);
            small_tickers += without_small_tickers(&mut answer["body"]);
            jobs_rows += without_jobs_row(&mut answer["body"]);
            alert_sections += without_email_alerts(&mut answer["body"]);
            index_rule_pages += usize::from(!index_rules(&mut answer["body"]).is_empty());
            signal_rule_pages += usize::from(signal_rules(&mut answer["body"]).is_some());
        }
        for (answer, theirs) in rust["responses"].as_array_mut().unwrap().iter_mut().zip(v2["responses"].as_array().unwrap()) {
            stopped_inputs += without_stopped_money_inputs(&theirs["body"], &mut answer["body"]);
        }
        for (witness, count, divergence) in [("twin_index_member", index_rule_pages, "D-COND-FORMS-INDEX"),
                                             ("twin_signal_rules", signal_rule_pages, "D-COND-FORMS-SIGNAL"),
                                             ("twin_basket_member", split_menu_pages, "D-SPLIT-BOT-MENU"),
                                             ("settings_page_account_pt", jobs_rows, "D-JOBS-SETTINGS-LINK"),
                                             ("settings_page_account_pt", alert_sections, "D-ALERT-SETTINGS-ROW"),
                                             ("settings_page_connect_en", market_data_frames, "D-MARKET-DATA-NO-SWITCH"),
                                             ("settings_error_edge_blank_current_de", locale_selects, "D-LOCALE-SELECT-SHOWS-PAGE"),
                                             ("asset_search_kraken", small_tickers, "D-LIST-TICKER-SMALL"),
                                             ("venue_bot_page_hidden", stopped_inputs, "D-HIDDEN-BALANCES-STOPPED-INPUTS")] {
            if name == witness && count == 0 { failures.push(format!("{name}/{scope}: {divergence}: no rendered witness")); }
        }
        if name.starts_with("countdown_") {
            let ours: Vec<Vec<String>> = rust["responses"].as_array_mut().unwrap().iter_mut().map(|answer| without_countdown(&mut answer["body"])).collect();
            // 2.x knows a time on every page of these scenarios, and this build must not claim the same one.
            for (index, (theirs, ours)) in v2_countdowns.iter().zip(&ours).enumerate().skip(2) {
                let end = |values: &Vec<String>| values.iter().find(|value| value.starts_with("data-countdown-end-time-value")).cloned();
                if end(theirs).is_none() || end(theirs) == end(ours) { failures.push(format!("{name}/{scope} step {index}: expected 2.x to know the time and this build not to: {theirs:?} / {ours:?}")); }
                countdown_pages += 1;
            }
        }
        let expected_countdowns = if name.starts_with("countdown_") { scenario["steps"].as_array().unwrap().len() - 2 } else { 0 };
        if countdown_pages != expected_countdowns { failures.push(format!("{name}/{scope}: expected {expected_countdowns} countdown pages, got {countdown_pages}")); }
        let mut v2 = v2;
        if name.starts_with("settings_") {
            for answer in v2["responses"].as_array_mut().unwrap() { as_record_invalid(answer); }
            for answer in rust["responses"].as_array_mut().unwrap() { without_split_tool(answer); }
        }
        if name.starts_with("hook_") {
            for answer in v2["responses"].as_array_mut().unwrap() { as_router_bad_request(answer); }
        }
        if name.starts_with("signal_action_") {
            for answer in v2["responses"].as_array_mut().unwrap() { as_record_invalid(answer); }
            let ours = rust["responses"].as_array().unwrap().clone();
            if let Some(message) = v2["responses"].as_array_mut().unwrap().iter_mut().zip(&ours).find_map(|(a, b)| escaped_label(a, b).err()) {
                failures.push(format!("{name}/{scope} (listed divergence): {message}"));
                continue;
            }
            if let Err(message) = without_new_tokens(&mut v2).and_then(|()| without_new_tokens(&mut rust)) {
                failures.push(format!("{name}/{scope}: {message}"));
                continue;
            }
            // A cable payload is markup: compared as a page is (html::normalize), as the api_ scenarios compare theirs.
            for answer in v2["responses"].as_array_mut().unwrap().iter_mut().chain(rust["responses"].as_array_mut().unwrap()) {
                if let Some(sent) = answer.get_mut("broadcasts").and_then(Value::as_array_mut) {
                    for payload in sent.iter_mut() { *payload = json!(html::normalize(payload.as_str().unwrap_or_default())); }
                }
            }
        }
        if name.starts_with("wizard_signal_") {
            // The wizard's save draws each rule's token (plan 8e), on each side its own.
            if let Err(message) = without_new_tokens(&mut v2).and_then(|()| without_new_tokens(&mut rust)) {
                failures.push(format!("{name}/{scope}: {message}"));
                continue;
            }
        }
        if name.starts_with("override_") || name.starts_with("custom_allocation_") || name.starts_with("follow_index_") || name.starts_with("merge_") || name.starts_with("split_") {
            // A bot action under Rack's override header, the menu's class switch and the dashboard's merge and split (which bump the run generation): compared as the API's bot writes are, without the ownership counters.
            for answer in v2["responses"].as_array_mut().unwrap().iter_mut().chain(rust["responses"].as_array_mut().unwrap()) { without_ownership(answer); }
            for bot in rust["bots"].as_array_mut().unwrap() { without_counters(bot); }
        }
        if name.starts_with("api_") {
            for answer in v2["responses"].as_array_mut().unwrap() { as_parse_error(answer); as_router_bad_request(answer); }
            for answer in v2["responses"].as_array_mut().unwrap().iter_mut().chain(rust["responses"].as_array_mut().unwrap()) { without_ownership(answer); }
            for bot in rust["bots"].as_array_mut().unwrap() { without_counters(bot); }
            // A cable payload is markup: compared as a page is (html::normalize), whitespace between tags aside.
            for answer in v2["responses"].as_array_mut().unwrap().iter_mut().chain(rust["responses"].as_array_mut().unwrap()) {
                if let Some(sent) = answer.get_mut("broadcasts").and_then(Value::as_array_mut) {
                    for payload in sent.iter_mut() { *payload = json!(html::normalize(payload.as_str().unwrap_or_default())); }
                }
            }
        }
        if name.starts_with("settings_pref_regenerate") {
            if let Err(message) = without_random_tokens(&mut v2).and_then(|()| without_random_tokens(&mut rust)) {
                failures.push(format!("{name}/{scope} (listed divergence): {message}"));
                continue;
            }
        }
        if !pending_bots.is_empty() {
            let ours = rust["responses"].as_array_mut().unwrap();
            for (theirs, ours) in v2["responses"].as_array_mut().unwrap().iter_mut().zip(ours.iter_mut()) {
                without_pending_market(&mut theirs["body"], &mut ours["body"], &pending_txs, &pending_bots, &waiting_bots);
                if let (Some(a), Some(b)) = (theirs.get_mut("broadcasts").and_then(Value::as_array_mut), ours.get_mut("broadcasts").and_then(Value::as_array_mut)) {
                    for (a, b) in a.iter_mut().zip(b.iter_mut()) { without_pending_market(a, b, &pending_txs, &pending_bots, &waiting_bots); }
                }
            }
        }
        for answer in v2["responses"].as_array_mut().unwrap() {
            if without_broker_gate(&mut answer["body"]) > 0 { broker_gate_pages += 1; }
            with_move_to_label(&mut answer["body"]);
        }
        let (mut sheet_answers, mut chooser_tiles, mut sheet_flows) = (0, 0, 0);
        for (index, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
            let (Some(theirs), Some(ours)) = (v2["responses"].get_mut(index), rust["responses"].get_mut(index)) else { continue };
            let path = step["path"].as_str().unwrap_or_default();
            // D-BOT-KEY-SHEET, D-TRACKER-COINGECKO-SHEET: the cards first, under the form the step posted.
            match wizard_sheet::key_cards(path, step["method"].as_str().unwrap_or("GET"), &step["form"], &mut theirs["body"], &mut ours["body"]) {
                Ok(adapted) => sheet_flows += adapted,
                Err(e) => failures.push(format!("{name}/{scope} step {index}: D-BOT-KEY-SHEET: {e}")),
            }
            match wizard_sheet::sheet_flows(path, step["method"].as_str().unwrap_or("GET"), &mut theirs["body"], &mut ours["body"]) {
                Ok(adapted) => sheet_flows += adapted,
                Err(e) => failures.push(format!("{name}/{scope} step {index}: D-SHEET-EVERYWHERE: {e}")),
            }
            // The wizard's order as the session holds it, when the step reads the session.
            let flow = ours.get("session").and_then(|s| s.get("bot_config")).filter(|c| c.is_object()).map(|c| c["flow"].as_str().unwrap_or("exchange_first").to_string());
            let sheet = wizard_sheet::wizard_sheet(path, flow.as_deref(), &mut theirs["body"], &mut ours["body"]);
            match (sheet, wizard_sheet::chooser(path, theirs, ours)) {
                (Ok(sheets), Ok(tiles)) => { sheet_answers += sheets; chooser_tiles += tiles; }
                (Err(e), _) | (_, Err(e)) => failures.push(format!("{name}/{scope} step {index}: D-WIZARD-SHEET: {e}")),
            }
        }
        for (witness, count) in [("wizard_exchange_first_binance", sheet_answers), ("wizard_kucoin_key_stream", sheet_answers), ("wizard_chooser", chooser_tiles),
                                 ("wizard_signal_kraken", sheet_flows), ("rules_wizard_exchange", sheet_flows), ("settings_pick_page_en", sheet_flows), ("settings_key_incorrect", sheet_flows),
                                 ("settings_bot_key_form_es", sheet_flows), ("settings_setup_coingecko_tracker_non_admin", sheet_flows)] {
            if name == witness && count == 0 { failures.push(format!("{name}/{scope}: D-WIZARD-SHEET: no rendered witness")); }
        }
        let expected_brokers = expected_broker_pages(&name, &scenario);
        if broker_gate_pages != expected_brokers { failures.push(format!("{name}/{scope}: expected {expected_brokers} broker pages, got {broker_gate_pages}")); }
        if name.starts_with("settings_ibkr_") {
            // D-IBKR-NOECHO: 2.x's credentials form shows the stored consumer key, access token and secret; this crate's never does.
            for answer in v2["responses"].as_array_mut().unwrap() { without_echoed_credentials(&mut answer["body"]); }
            // D-IBKR-FILE-NAMES: the downloads are named after the portal's fields; 2.x's are ibkr_signing, ibkr_encryption, ibkr_dhparam.
            for answer in v2["responses"].as_array_mut().unwrap() {
                let Some(named) = answer["headers"].get_mut("content-disposition") else { continue };
                let was = named.as_str().unwrap_or_default().to_string();
                *named = json!(was.replace("ibkr_signing.pem", "signing_public_key.pem").replace("ibkr_encryption.pem", "encryption_public_key.pem").replace("ibkr_dhparam.pem", "diffie_hellman_parameters.pem"));
            }
            // D-IBKR-RECONNECT: 2.x's "generating" for a key its job never completed, here Disconnect only.
            if name == "settings_ibkr_reconnect_generating" {
                if let Err(message) = v2["responses"].as_array_mut().unwrap().last_mut().map_or(Err("no response".to_string()), |answer| as_reconnect(&mut answer["body"])) {
                    failures.push(format!("{name}/{scope} (listed divergence): {message}"));
                    continue;
                }
            }
        }
        if let Err(error)=index_shortfall_difference(&name,&scenario,&v2,&mut rust).and_then(|()|liquidation_request_difference(&name,&scenario,&mut v2,&mut rust)).and_then(|()|redeploy_request_difference(&name,&scenario,&mut v2,&mut rust)).and_then(|()|rebalance_resolution_difference(&name,&mut rust)).and_then(|()|rules_differences(&name,&scenario,&mut v2,&mut rust)).and_then(|()|bot_csv_difference(&name,&mut v2)).and_then(|()|without_history_generation(&name,&mut rust)).and_then(|()|tracker_api_difference(&name,&mut v2)).and_then(|()|tax_api_difference(&name,&mut v2)).and_then(|()|no_user_name_divergences(&name,&scenario,&mut v2,&mut rust)).and_then(|()|account_divergences(&name,&scenario,&mut v2,&mut rust)).and_then(|()|market_data_divergences(&name,&mut v2,&mut rust)).and_then(|()|currency_needs_market_data(&name,&mut v2,&mut rust)).and_then(|()|a18_divergences(&name,&mut v2,&mut rust)).and_then(|()|a20_divergences(&name,&mut v2,&mut rust)).and_then(|()|a20c_divergences(&name,&mut v2,&rust)).and_then(|()|merge_repeat_divergence(&name,&mut v2,&mut rust)).and_then(|()|alpaca_one_key_divergence(&name,&mut v2)) {
            failures.push(format!("{name}/{scope}: {error}")); continue;
        }
        match unknown_origin_ring(&name, &v2, &rust).or_else(||desktop_divergence(&name, &scenario, &v2, &rust)).or_else(||action_divergence(&name, &scenario, &v2, &rust)).or_else(||liquidation_gone_divergence(&name, &v2, &rust)).or_else(||listed_divergence(&name, &scenario, &v2, &rust)) {
            Some(Ok(())) => {}
            Some(Err(message)) => failures.push(format!("{name}/{scope} (listed divergence): {message}")),
            None => if let Some(message) = difference(&format!("{name}/{scope}"), &v2, &rust) { failures.push(message); },
        }
    }
    }
    eprintln!("page shard {}: replay {:?}", shard + 1, replay.elapsed());
    assert!(failures.is_empty(), "{} failures across {} scenarios in shard {}:\n{}", failures.len(), dirs.len(), shard + 1, failures.join("\n"));
}

/// D-CURRENCY-NO-REDIRECT (3.0): an accepted display-currency write answers 204 with no body and sets no notice; the page
/// that made it redraws its own currency regions (currency_switch_controller.js). 2.x redirected back (303) and showed
/// "updated" on the page after. The rows written are compared as they are.
fn currency_saved_without_redirect(name: &str, v2: &mut Value, rust: &mut Value) -> Result<(), String> {
    let step = v2["responses"].as_array().and_then(|r| r.iter().position(|a| a.get("settings_rows").is_some())).ok_or_else(|| format!("{name}: no write step"))?;
    let (theirs, ours) = (v2["responses"][step].clone(), rust["responses"][step].clone());
    if theirs["status"] != 303 { return Err(format!("D-CURRENCY-NO-REDIRECT: 2.x no longer redirects: {theirs}")) }
    let empty = match &ours["body"] { Value::Array(parts) => parts.iter().all(|p| p.as_str().is_some_and(str::is_empty)), Value::String(b) => b.is_empty(), Value::Null => true, _ => false };
    if ours["status"] != 204 || !empty { return Err(format!("D-CURRENCY-NO-REDIRECT: expected an empty 204: {ours}")) }
    if theirs["settings_rows"] != ours["settings_rows"] { return Err(format!("D-CURRENCY-NO-REDIRECT: rows differ:\n  2.x: {}\n  rust: {}", theirs["settings_rows"], ours["settings_rows"])) }
    v2["responses"][step] = ours;
    Ok(())
}

/// The key check's requests (jobs::coingecko::check, 2.x's validate_coingecko_api_key): the paid API's plan ping, then one
/// coins/markets page on the demo API.
fn coingecko_check_requests() -> Value {
    let markets = [("locale", "en"), ("order", "market_cap_desc"), ("page", "1"), ("per_page", "250"), ("precision", "full"), ("sparkline", "false"), ("vs_currency", "usd")];
    json!([{"method": "GET", "host": "pro-api.coingecko.com", "path": "/api/v3/ping", "params": []},
           {"method": "GET", "host": "api.coingecko.com", "path": "/api/v3/coins/markets", "params": markets}])
}

/// D-CURRENCY-NEEDS-MARKET-DATA (3.0): with no market-data provider, a pick of another display currency is not saved (the page
/// could not convert to it). The write answers 422 with a toast saying so and a Connect button, and every row stays as it
/// was; 2.x saved the pick (303). Checked on this build's answer, then 2.x's step and rows are taken as this build's and
/// the page after it compared as 2.x drew it before the pick.
fn currency_needs_market_data(name: &str, v2: &mut Value, rust: &mut Value) -> Result<(), String> {
    if matches!(name, "settings_pref_currency_absent" | "settings_pref_currency_blank" | "settings_pref_currency_same") { return currency_saved_without_redirect(name, v2, rust) }
    // D-CURRENCY-RATE-FIRST (3.0): a provider is configured, but it gives no rate (nothing answers here): not saved either,
    // with a toast saying the rate is not available now.
    let rate_unavailable = name == "settings_pref_currency_from_bots";
    if !rate_unavailable && !matches!(name, "settings_pref_currency_de" | "settings_pref_currency_lowercase" | "settings_pref_currency_foreign_referer" | "settings_pref_currency_no_referer") { return Ok(()) }
    let step = v2["responses"].as_array().and_then(|r| r.iter().position(|a| a.get("settings_rows").is_some())).ok_or_else(|| format!("{name}: no write step"))?;
    let (theirs, ours) = (&v2["responses"][step], &rust["responses"][step]);
    if theirs["status"] != 303 { return Err(format!("D-CURRENCY-NEEDS-MARKET-DATA: 2.x no longer saves the pick: {theirs}")) }
    let body: String = match &ours["body"] { Value::Array(parts) => parts.iter().filter_map(Value::as_str).collect(), other => other.as_str().unwrap_or_default().to_string() };
    let toast = if rate_unavailable { body.contains("target=\"flash\"") && body.contains("exchange rate isn") } else {
        body.contains("target=\"flash\"") && body.contains("/tracker/connect_market_data") && body.contains("data-turbo-frame=\"modal\"")
    };
    if ours["status"] != 422 || !toast {
        return Err(format!("D-CURRENCY-NEEDS-MARKET-DATA: expected the 422 toast: {ours}"));
    }
    let stored = ours["settings_rows"]["users"][0]["display_currency"].clone();
    if stored != json!("USD") { return Err(format!("D-CURRENCY-NEEDS-MARKET-DATA: the pick was written: {stored}")) }
    let mut expected = theirs.clone();
    expected["settings_rows"]["users"] = ours["settings_rows"]["users"].clone();
    let mut theirs_rows = theirs["settings_rows"].clone();
    theirs_rows["users"] = json!(null);
    let mut ours_rows = ours["settings_rows"].clone();
    ours_rows["users"] = json!(null);
    if theirs_rows != ours_rows { return Err(format!("D-CURRENCY-NEEDS-MARKET-DATA: rows past users differ:\n  2.x: {theirs_rows}\n  rust: {ours_rows}")) }
    v2["responses"][step] = ours.clone();
    v2["users"] = rust["users"].clone();
    // The page after it (settings_pref_currency_de's GET): drawn on the stored dollars, without 2.x's "updated" toast.
    if let (Some(after), Some(ours_after)) = (v2["responses"].get(step + 1).cloned(), rust["responses"].get(step + 1)) {
        let mut lines: Vec<String> = after["body"].as_array().ok_or("D-CURRENCY-NEEDS-MARKET-DATA: no page after")?.iter().filter_map(|l| l.as_str().map(str::to_string)).collect();
        let toast = lines.iter().position(|l| l.trim_start().starts_with("<div class=\"flash__message salert salert--primary\"")).ok_or("D-CURRENCY-NEEDS-MARKET-DATA: 2.x's page has no toast")?;
        lines.drain(toast..toast + 4);
        let chip = |on: bool, code: &str| format!("aria-checked=\"{on}\" class=\"segmented__option{}\" data-action=\"segmented#select keydown->segmented#keys\" data-segmented-target=\"option\" data-value=\"{code}\" role=\"radio\" tabindex=\"{}\"", if on { " is-on" } else { "" }, if on { 0 } else { -1 });
        let lines: Vec<Value> = lines.into_iter().map(|l| json!(l.replace(&chip(false, "USD"), &chip(true, "USD")).replace(&chip(true, "EUR"), &chip(false, "EUR"))
            .replace("name=\"user[display_currency]\" type=\"hidden\" value=\"EUR\"", "name=\"user[display_currency]\" type=\"hidden\" value=\"USD\""))).collect();
        let mut expected = after.clone();
        expected["body"] = json!(lines);
        // 2.x's session changed as its flash was read; nothing was put in this build's.
        expected["headers"].as_object_mut().map(|h| h.shift_remove("set-cookie"));
        if &expected != ours_after { return Err("D-CURRENCY-NEEDS-MARKET-DATA: the page after differs past the pick and its toast".into()) }
        v2["responses"][step + 1] = expected;
    }
    Ok(())
}

/// A17-1's named divergences (PLAN-A17-coingecko-market-data.md), each on the last step it changes, with a witness that 2.x
/// still behaves as described; the rest of the scenario is compared whole.
fn market_data_divergences(name: &str, v2: &mut Value, rust: &mut Value) -> Result<(), String> {
    let (Some(theirs), Some(ours)) = (v2["responses"].as_array_mut().and_then(|r| r.last_mut()), rust["responses"].as_array_mut().and_then(|r| r.last_mut())) else { return Ok(()) };
    let configs = |v: &Value| v["settings_rows"]["app_configs"].as_array().cloned().unwrap_or_default();
    let config = |v: &Value, key: &str| configs(v).into_iter().find(|row| row["key"] == key).map(|row| row["value"].clone());
    match name {
        // D-CG-SETTINGS-KEY-CHECKED: a key saved in settings is checked first; 2.x asks CoinGecko nothing.
        "settings_market_data_update_coingecko_new_key" => {
            if theirs.get("venue_requests").is_some() { return Err("D-CG-SETTINGS-KEY-CHECKED: 2.x now asks CoinGecko on a settings save".into()) }
            if ours.as_object_mut().and_then(|o| o.remove("venue_requests")) != Some(coingecko_check_requests()) {
                return Err("D-CG-SETTINGS-KEY-CHECKED: the posted key was not checked once".into());
            }
        }
        // D-CG-SETTINGS-KEY-CHECKED: a key CoinGecko refuses is answered as the tracker answers it (422, the alert) and nothing is
        // written; 2.x saves it unchecked.
        "settings_market_data_update_coingecko_bad_key" => {
            if theirs["status"] != 200 || config(theirs, "coingecko_api_key") != Some(json!("CG-bad-key")) || theirs.get("venue_requests").is_some() {
                return Err(format!("D-CG-SETTINGS-KEY-CHECKED: expected 2.x to save the key unchecked: {theirs}"));
            }
            let alert = "Invalid CoinGecko API key";
            let body: String = ours["body"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            if ours["status"] != 422 || ours["headers"]["content-type"] != "text/vnd.turbo-stream.html; charset=utf-8" || !body.contains("target=\"flash\"") || !body.contains(alert)
                || ours["venue_requests"] != coingecko_check_requests() || !configs(ours).is_empty() {
                return Err(format!("D-CG-SETTINGS-KEY-CHECKED: expected the 422 alert after one check, nothing written: {ours}"));
            }
            let mut expected = theirs.clone();
            expected["settings_rows"]["app_configs"] = json!([]);
            for key in ["status", "body", "venue_requests"] { expected[key] = ours[key].clone(); }
            expected["headers"]["content-type"] = ours["headers"]["content-type"].clone();
            *theirs = expected;
        }
        // D-CG-DISCONNECT-KEEPS-PLATFORM: 2.x's disconnect also drops a claimed platform's data-api URL and token.
        "settings_market_data_disconnect_platform" => {
            if config(theirs, "market_data_url").is_some() || config(theirs, "market_data_token").is_some() {
                return Err("D-CG-DISCONNECT-KEEPS-PLATFORM: 2.x now keeps the platform's credentials".into());
            }
            if config(ours, "market_data_url") != Some(json!("http://data-api.invalid")) || config(ours, "market_data_token") != Some(json!("platform-token")) {
                return Err(format!("D-CG-DISCONNECT-KEEPS-PLATFORM: the platform's credentials must stay: {}", ours["settings_rows"]["app_configs"]));
            }
            if let Some(rows) = ours["settings_rows"]["app_configs"].as_array_mut() { rows.retain(|row| row["key"] != "market_data_url" && row["key"] != "market_data_token"); }
        }
        // D-INDEX-TOP-N: 2.x composes Top Coins on CoinGecko live for the bot page; this build reads the stored ranking.
        "wizard_index_top_coingecko" => {
            let markets = coingecko_check_requests()[1].clone();
            if theirs.as_object_mut().and_then(|o| o.remove("venue_requests")) != Some(json!([markets])) {
                return Err("D-INDEX-TOP-N: expected 2.x to ask CoinGecko for the ranking on the bot page".into());
            }
            if ours.get("venue_requests").is_some() { return Err("D-INDEX-TOP-N: the bot page asked CoinGecko".into()) }
        }
        _ => {}
    }
    Ok(())
}

/// The A18 stocks writes 2.x serves and this build refuses (D-STOCKS-RETIRED).
const STOCKS_WITNESSES: [&str; 6] = ["settings_stocks_update_new_key", "settings_stocks_update_existing_key", "settings_stocks_update_live",
                                     "settings_stocks_update_missing", "settings_stocks_update_invalid", "settings_stocks_disconnect"];

/// A18's named divergences (PLAN-A18-stocks-platform-settings.md), on the write each changes, with a witness that 2.x still
/// behaves as described: this build's answer is `head :unprocessable_entity` with every row as the fixture left it.
fn a18_divergences(name: &str, v2: &mut Value, rust: &mut Value) -> Result<(), String> {
    if !STOCKS_WITNESSES.contains(&name) && name != "settings_platform_destroy_hosted" { return Ok(()) }
    let (Some(theirs), Some(ours)) = (v2["responses"].as_array_mut().and_then(|r| r.last_mut()), rust["responses"].as_array_mut().and_then(|r| r.last_mut())) else { return Ok(()) };
    let rows = |v: &Value, table: &str| v["settings_rows"][table].as_array().cloned().unwrap_or_default();
    let config = |v: &Value, key: &str| rows(v, "app_configs").into_iter().find(|row| row["key"] == key).map(|row| row["value"].clone());
    let seeded = |v: &Value| rows(v, "api_keys").into_iter().any(|row| row["key"] == "stock-key");
    let streams = |v: &Value, target: &str| v["body"].as_array().into_iter().flatten().filter_map(Value::as_str).any(|l| l.contains(&format!("target=\"{target}\"")));
    let witness = match name {
        // 2.x stores the install credential and seeds the admin's Alpaca key, marked valid.
        "settings_stocks_update_new_key" => theirs["status"] == 200 && config(theirs, "alpaca_api_key") == Some(json!("stock-key")) && seeded(theirs),
        // Only when the admin has none.
        "settings_stocks_update_existing_key" => theirs["status"] == 200 && config(theirs, "alpaca_api_key") == Some(json!("stock-key")) && !seeded(theirs),
        // A live key is checked on Alpaca's live API.
        "settings_stocks_update_live" => theirs["status"] == 200 && config(theirs, "alpaca_mode") == Some(json!("live"))
            && theirs["venue_requests"].as_array().into_iter().flatten().any(|r| r["host"] == "api.alpaca.markets"),
        "settings_stocks_update_missing" | "settings_stocks_update_invalid" => theirs["status"] == 422 && streams(theirs, "stocks_settings") && config(theirs, "alpaca_api_key").is_none(),
        "settings_stocks_disconnect" => theirs["status"] == 200 && config(theirs, "alpaca_api_key").is_none(),
        // D-PLATFORM-HOSTED-KEPT: 2.x deletes the claim's rows on a hosted install, its proxies among them.
        _ => theirs["status"] == 200 && config(theirs, "proxy_binance").is_none() && config(theirs, "market_data_url").is_none(),
    };
    if !witness { return Err(format!("{name}: 2.x no longer behaves as the divergence describes: {theirs}")); }
    let kept = match name {
        "settings_stocks_disconnect" => config(ours, "alpaca_api_key") == Some(json!("stock-key")),
        "settings_platform_destroy_hosted" => config(ours, "proxy_binance").is_some() && config(ours, "market_data_url") == Some(json!("http://data-api.invalid"))
            && config(ours, "platform_connected_at").is_some(),
        _ => config(ours, "alpaca_api_key").is_none() && config(ours, "alpaca_mode").is_none() && !seeded(ours),
    };
    // An empty body normalizes to the bare document skeleton.
    let empty = ours["body"].as_array().is_none_or(|lines| lines.iter().all(|l| l.as_str().is_some_and(|l| ["", "<html>", "<head>", "</head>", "<body>", "</body>", "</html>"].contains(&l.trim()))));
    // Every row as the snapshot step before the write found it.
    let before = rust["responses"].as_array().and_then(|r| r.len().checked_sub(2).map(|at| r[at]["settings_rows"].clone())).unwrap_or(Value::Null);
    let ours = rust["responses"].as_array().and_then(|r| r.last()).unwrap();
    if before.is_null() || ours["settings_rows"] != before { return Err(format!("{name}: this build's write changed rows: {} -> {}", before, ours["settings_rows"])); }
    if ours["status"] != 422 || !empty || ours.get("venue_requests").is_some() || !kept {
        return Err(format!("{name}: expected head :unprocessable_entity with nothing written or asked: {ours}"));
    }
    *theirs = ours.clone();
    Ok(())
}

/// A20's named divergences (PLAN-A20-small-pages.md), each on the steps it changes, each with a witness that 2.x still
/// behaves as described; everything else is compared whole.
fn a20_divergences(name: &str, v2: &mut Value, rust: &mut Value) -> Result<(), String> {
    fn last(v: &mut Value) -> &mut Value { v["responses"].as_array_mut().and_then(|r| r.last_mut()).expect("a scenario has steps") }
    if name.starts_with("broadcasts_fetch_open_orders") {
        // D-OPEN-ORDERS-WAKE: 2.x reads the waiting order inside the request; this build reads nothing there.
        if name == "broadcasts_fetch_open_orders_waiting" {
            let (theirs, ours) = (last(v2), last(rust));
            if theirs["venue_requests"] != json!([{"method": "GET", "host": "paper-api.alpaca.markets", "path": "/v2/orders/refresh-1", "params": []}]) {
                return Err(format!("D-OPEN-ORDERS-WAKE: 2.x no longer reads the order in the request: {}", theirs["venue_requests"]));
            }
            if ours.get("venue_requests").is_some() { return Err(format!("D-OPEN-ORDERS-WAKE: this build's request reached a venue: {}", ours["venue_requests"])); }
            theirs.as_object_mut().unwrap().shift_remove("venue_requests");
        }
        // The request it leaves the engine instead (polling::REFRESH_KEY), a Rust-only key 2.x has no column for.
        let key = regex::Regex::new(r#"(,"rust_open_orders_wanted":\d+|"rust_open_orders_wanted":\d+,?)"#).unwrap();
        let mut requested = 0;
        for bot in rust["bots"].as_array_mut().into_iter().flatten() {
            if let Some(text) = bot["transient_data"].as_str().map(str::to_string) {
                if key.is_match(&text) { requested += 1; bot["transient_data"] = json!(key.replace(&text, "").to_string()); }
            }
        }
        let expected = match name { "broadcasts_fetch_open_orders" => 2, "broadcasts_fetch_open_orders_waiting" => 1, _ => 0 };
        if requested != expected { return Err(format!("D-OPEN-ORDERS-WAKE: {requested} bots hold a refresh request, expected {expected}")); }
    }
    // D-API-DOCS-FILENAME: 2.x's send_file appends its own file name to the disposition it is given.
    if name.starts_with("settings_api_docs") {
        let doubled = json!("attachment; filename=\"deltabadger-api.md\"; filename=\"api.md\"; filename*=UTF-8''api.md");
        for step in v2["responses"].as_array_mut().into_iter().flatten().filter(|r| r["headers"].get("content-disposition").is_some()) {
            if step["headers"]["content-disposition"] != doubled { return Err(format!("D-API-DOCS-FILENAME: 2.x now sends {}", step["headers"]["content-disposition"])); }
            step["headers"]["content-disposition"] = json!("attachment; filename=\"deltabadger-api.md\"; filename*=UTF-8''deltabadger-api.md");
        }
        // D-API-ACCOUNT-ID (#710 slice 6): the manual documents `account_id`: one section and two status codes 2.x's has
        // not. Exactly that: this build's manual without them is 2.x's.
        let ours: Vec<Value> = rust["responses"].as_array().cloned().unwrap_or_default();
        for (step, mine) in v2["responses"].as_array_mut().into_iter().flatten().zip(ours) {
            if step["headers"].get("content-disposition").is_none() { continue; }
            let text = |v: &Value| match v { Value::String(s) => s.clone(), Value::Array(lines) => lines.iter().map(|l| l.as_str().unwrap_or_default()).collect::<Vec<_>>().join("\n"), _ => String::new() };
            // D-API-INGREDIENTS: its manual edits, exactly, before the account section is cut.
            let mine_text = without_ingredients_manual(&text(&mine["body"]))?;
            let start = mine_text.find("### Several accounts on one exchange").ok_or("D-API-ACCOUNT-ID: the manual no longer has its section")?;
            let end = mine_text.find("### Not served yet").ok_or("D-API-ACCOUNT-ID: no section after it")?;
            let reverted = format!("{}{}", &mine_text[..start], &mine_text[end..]).replace("`bot_not_found`, `account_not_found`, ", "`bot_not_found`, ")
                .replace("`missing_required_parameter`, `account_required`, ", "`missing_required_parameter`, ");
            // D-IMPORT-API: its manual edits, exactly.
            let reverted = without_import_manual(&reverted)?;
            let reverted = without_known_price_manual(&reverted)?;
            if text(&step["body"]) != reverted { return Err("D-API-ACCOUNT-ID: 2.x's manual is not this build's without the account section".into()); }
            step["body"] = mine["body"].clone();
        }
    }
    // D-TEST-EMAIL-ERROR-SAFE: 2.x's alert carries the server's reply, which names the SMTP account; this one its codes only.
    if name == "settings_email_test_failed" {
        let theirs = last(v2);
        let reply = "535 5.7.8 Authentication failed for smtp-user@example.com";
        let mut seen = false;
        for line in theirs["body"].as_array_mut().into_iter().flatten() {
            if let Some(text) = line.as_str().filter(|l| l.contains(reply)) { seen = true; *line = json!(text.replace(reply, "auth: 535 5.7.8")); }
        }
        if !seen { return Err(format!("D-TEST-EMAIL-ERROR-SAFE: 2.x's alert no longer carries the server's reply: {theirs}")); }
    }
    // D-NO-MAIL-SAYS-SO: with registration open, this build redraws the registration row with the mail widget; 2.x does not.
    if name == "settings_email_disconnect_registration_open" {
        let opening = "<turbo-stream action=\"replace\" target=\"registration_settings\">";
        let (theirs, ours) = (last(v2), last(rust));
        if theirs["body"].as_array().into_iter().flatten().any(|l| l.as_str().is_some_and(|l| l.contains(opening))) {
            return Err("D-NO-MAIL-SAYS-SO: 2.x now redraws the registration row on a disconnect".into());
        }
        let lines = ours["body"].as_array_mut().ok_or("no body")?;
        let start = lines.iter().position(|l| l.as_str().is_some_and(|l| l.contains(opening))).ok_or("D-NO-MAIL-SAYS-SO: this build no longer redraws the registration row")?;
        let indent = lines[start].as_str().unwrap().len() - lines[start].as_str().unwrap().trim_start().len();
        let end = (start + 1..lines.len()).find(|&i| lines[i].as_str().is_some_and(|l| l.trim() == "</turbo-stream>" && l.len() - l.trim_start().len() == indent))
            .ok_or("the registration row's stream does not end")?;
        lines.drain(start..=end);
    }
    Ok(())
}

/// D-REFUSAL-KEEPS-NOTICE (merge_create_repeat): a second Confirm sent after the merge answered, before the redirect's visit
/// read the flash. 2.x's refusal renders the whole flash, so it shows the waiting "Bots merged." beside its alert on a page the
/// visit is about to replace (writing the session to drop it), and the merged bot's page then shows none. This crate's refusal
/// shows its alert alone and leaves the notice for the bot page, whose session write takes it. Compared as a move: the notice
/// and the cookie 2.x's refusal carries must be the ones this crate's bot page carries, and each answer is compared without them.
fn merge_repeat_divergence(name: &str, v2: &mut Value, rust: &mut Value) -> Result<(), String> {
    if name != "merge_create_repeat" { return Ok(()); }
    // The notice's flash message, opening line through its closing tag at the same indent, with the text node that separated
    // it from the next message; returned dedented, so a stream's and a page's compare.
    fn take_notice(body: &mut Value) -> Result<Vec<String>, String> {
        let lines = body.as_array_mut().ok_or("no body lines")?;
        let start = lines.iter().position(|l| l.as_str().is_some_and(|l| l.contains("flash__message") && l.contains("salert--primary"))).ok_or("no notice")?;
        let indent = |l: &Value| l.as_str().map_or(0, |l| l.len() - l.trim_start().len());
        let open = indent(&lines[start]);
        let end = (start + 1..lines.len()).find(|&i| indent(&lines[i]) == open && lines[i].as_str().is_some_and(|l| l.trim() == "</div>")).ok_or("unclosed notice")?;
        let end = if lines.get(end + 1).and_then(Value::as_str).is_some_and(|l| l.trim() == "\" \"") { end + 1 } else { end };
        Ok(lines.drain(start..=end).map(|l| l.as_str().unwrap_or_default().get(open..).unwrap_or_default().to_string()).collect())
    }
    let refusal = v2["responses"].as_array_mut().and_then(|r| r.get_mut(4)).ok_or("no 2.x refusal")?;
    let theirs = take_notice(&mut refusal["body"]).map_err(|e| format!("D-REFUSAL-KEEPS-NOTICE: 2.x's refusal: {e}"))?;
    let their_cookie = refusal["headers"].as_object_mut().ok_or("no 2.x headers")?.remove("set-cookie").ok_or("D-REFUSAL-KEEPS-NOTICE: 2.x's refusal kept the session")?;
    let page = rust["responses"].as_array_mut().and_then(|r| r.get_mut(5)).ok_or("no bot page")?;
    let ours = take_notice(&mut page["body"]).map_err(|e| format!("D-REFUSAL-KEEPS-NOTICE: this crate's bot page: {e}"))?;
    let our_cookie = page["headers"].as_object_mut().ok_or("no bot page headers")?.remove("set-cookie").ok_or("D-REFUSAL-KEEPS-NOTICE: this crate's bot page kept the session")?;
    if !theirs.iter().any(|l| l.contains("Bots merged.")) { return Err(format!("D-REFUSAL-KEEPS-NOTICE: 2.x's notice is not the merge's: {theirs:?}")); }
    if theirs != ours { return Err(format!("D-REFUSAL-KEEPS-NOTICE: the notice moved changed:\n  2.x: {theirs:?}\n  rust:  {ours:?}")); }
    if their_cookie != our_cookie { return Err(format!("D-REFUSAL-KEEPS-NOTICE: the session write moved changed: {their_cookie} / {our_cookie}")); }
    Ok(())
}

/// D-OPEN-ORDERS-UNREAD-NAMED (3.0 A20c): 2.x's ListOpen drops an exchange whose open orders it cannot list
/// (2.x's ListOpen skips it); this build names it in `unavailable`. On an `api_` step the two answers may differ only by
/// rows of that reason after 2.x's own; 2.x's body then takes them, and its weak tag (Rack::ETag over the body) follows.
/// A body-less step (HEAD) that carried a rewritten tag takes the new tag too. The names each step adds are pinned
/// (UNREAD_STEPS: scenario, step, exchanges in order): a step not listed may not differ, and a listed one must, so a
/// wrong exchange, a missing one, or a 2.x fix shows here.
fn a20c_divergences(name: &str, v2: &mut Value, rust: &Value) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    const UNREAD: &str = "not read live on this build";
    // The owner holds correct trading keys on Kraken and Binance beside Alpaca (api_case's venues); the second user
    // (`second-token`) holds none, so their steps name nothing. A filter names its own exchange alone; a blank one is none.
    const BOTH: &[&str] = &["Kraken", "Binance"];
    const UNREAD_STEPS: &[(&str, usize, &[&str])] = &[
        ("api_balances_live", 1, BOTH), ("api_balances_venue_down", 1, BOTH),
        ("api_orders_formats", 0, BOTH), ("api_orders_formats", 1, BOTH), ("api_orders_formats", 2, BOTH), ("api_orders_formats", 4, BOTH),
        ("api_orders_no_key", 0, BOTH), ("api_orders_not_granted", 1, BOTH), ("api_orders_null_grant", 0, BOTH), ("api_orders_null_grant", 1, BOTH),
        ("api_orders_rows", 0, BOTH), ("api_orders_rows", 2, &["Kraken"]), ("api_orders_rows", 4, BOTH),
        ("api_orders_tokens", 4, BOTH), ("api_orders_tokens", 5, BOTH), ("api_orders_tokens", 7, BOTH), ("api_orders_tokens", 11, BOTH),
        ("api_orders_tokens", 12, BOTH), ("api_orders_tokens", 13, BOTH),
    ];
    if !name.starts_with("api_") { return Ok(()); }
    let (mut seen, mut unpinned) = (vec![], vec![]);
    let mut retagged = std::collections::BTreeMap::new();
    for (step, (theirs, ours)) in v2["responses"].as_array_mut().into_iter().flatten().zip(rust["responses"].as_array().into_iter().flatten()).enumerate() {
        let (Some(t), Some(o)) = (theirs["body"].as_str(), ours["body"].as_str()) else { continue };
        if t == o { continue; }
        let (Ok(t_json), Ok(o_json)) = (serde_json::from_str::<Value>(t), serde_json::from_str::<Value>(o)) else { continue };
        let (Some(t_rows), Some(o_rows)) = (t_json["data"]["unavailable"].as_array(), o_json["data"]["unavailable"].as_array()) else { continue };
        let added = o_rows.get(t_rows.len()..).unwrap_or_default();
        let mut expected = t_json.clone();
        expected["data"]["unavailable"] = json!(o_rows);
        if o_rows.len() <= t_rows.len() || o_rows[..t_rows.len()] != t_rows[..] || expected != o_json
            || !added.iter().all(|r| r["error"] == UNREAD && r["exchange"].is_string() && r.as_object().is_some_and(|m| m.len() == 2)) {
            continue; // Any other difference is compared, and fails, as it is.
        }
        let names = added.iter().map(|r| r["exchange"].as_str().unwrap_or_default()).collect::<Vec<_>>();
        if !UNREAD_STEPS.contains(&(name, step, &names[..])) { unpinned.push(format!("({name:?}, {step}, &{names:?})")); continue; }
        seen.push(step);
        theirs["body"] = json!(o);
        if let Some(old) = theirs["headers"]["etag"].as_str().map(str::to_string) {
            let new = format!("W/\"{}\"", &hex::encode(Sha256::digest(o.as_bytes()))[..32]);
            theirs["headers"]["etag"] = json!(new);
            retagged.insert(old, new);
        }
    }
    for theirs in v2["responses"].as_array_mut().into_iter().flatten().filter(|r| r["body"].as_str().is_none_or(str::is_empty)) {
        if let Some(new) = theirs["headers"]["etag"].as_str().and_then(|t| retagged.get(t)) { theirs["headers"]["etag"] = json!(new); }
    }
    if !unpinned.is_empty() { return Err(format!("D-OPEN-ORDERS-UNREAD-NAMED: steps that name exchanges not pinned: {}", unpinned.join(", "))); }
    if let Some((_, step, _)) = UNREAD_STEPS.iter().find(|(n, step, _)| *n == name && !seen.contains(step)) {
        return Err(format!("D-OPEN-ORDERS-UNREAD-NAMED: {name} step {step} no longer differs (2.x names it now, or this build does not)"));
    }
    Ok(())
}

/// D-NO-USER-NAME (PLAN-NO-USER-NAME §2), past the name rows and fields v2_answer already drops: the name write is
/// unrouted, and a sign-up 2.x refused only for its name is accepted. Each with a witness that 2.x still does as described.
/// D-ALPACA-ONE-KEY: Alpaca's key has no permissions, so a tracker key there is the trading key the bots read. Where 2.x
/// saved a second, read-only row beside the account's trading key, this build writes the credential into the trading row
/// (its id and created_at kept). Only the scenarios named, and each must show exactly that 2.x shape.
fn alpaca_one_key_divergence(name: &str, v2: &mut Value) -> Result<(), String> {
    const SAVES: [&str; 3] = ["settings_key_save_read_only", "settings_key_legacy_create", "settings_r2_json_key_create"];
    if !SAVES.iter().any(|s| name.trim_end_matches('/') == *s) { return Ok(()) }
    let mut folded = false;
    for answer in v2["responses"].as_array_mut().into_iter().flatten() {
        let Some(keys) = answer.pointer_mut("/settings_rows/api_keys").and_then(Value::as_array_mut) else { continue };
        let Some(reading) = keys.iter().position(|k| k["key_type"] == 2) else { continue };
        let row = keys.remove(reading);
        let trading = keys.iter_mut().find(|k| k["key_type"] == 0 && k["user_id"] == row["user_id"] && k["exchange_id"] == row["exchange_id"])
            .ok_or_else(|| format!("D-ALPACA-ONE-KEY {name}: 2.x's read-only row has no trading row beside it"))?;
        for column in ["key", "secret", "passphrase", "status", "updated_at", "last_sync_error", "last_synced_at", "balances_synced_at"] { trading[column] = row[column].clone(); }
        folded = true;
    }
    if !folded { return Err(format!("D-ALPACA-ONE-KEY {name}: 2.x saved no read-only row")) }
    Ok(())
}

fn no_user_name_divergences(name: &str, scenario: &Value, v2: &mut Value, rust: &mut Value) -> Result<(), String> {
    let last = |v: &Value| v["responses"].as_array().and_then(|r| r.last()).cloned().ok_or_else(|| format!("{name}: no responses"));
    let (theirs, ours) = (last(v2)?, last(rust)?);
    let without_stamp = |rows: &Value| -> Value {
        let mut rows = rows.clone();
        for row in rows.as_array_mut().into_iter().flatten() { row.as_object_mut().map(|r| r.shift_remove("updated_at")); }
        rows
    };
    if name.starts_with("settings_write_name_") {
        // PATCH /settings/update_name answers as any unknown route: the 501 page naming it, with the refusal headers of a
        // signed-in request (refusal_headers), and nothing written: every snapshot row, users' updated_at included, as it
        // was right before the request. 2.x's rows differ from those only by the name and the stamp its save moved.
        if theirs["status"] != 200 && theirs["status"] != 422 { return Err(format!("D-NO-USER-NAME: 2.x no longer answers the name write: {theirs}")) }
        let mut ours = ours.clone();
        let before = ours.as_object_mut().unwrap().shift_remove("settings_rows_before").ok_or("D-NO-USER-NAME: no rows before the write")?;
        if ours["settings_rows"] != before { return Err(format!("D-NO-USER-NAME: the unrouted write changed rows:\n  before: {before}\n  after: {}", ours["settings_rows"])) }
        let expected_head = json!({ "status": 501, "headers": refusal_headers(true) });
        if json!({ "status": ours["status"], "headers": ours["headers"] }) != expected_head || !ours["body"].to_string().contains("PATCH /settings/update_name") {
            return Err(format!("D-NO-USER-NAME: expected the unknown route's 501:\n  expected: {expected_head}\n  rust: {ours}"));
        }
        let rows = |answer: &Value| { let mut rows = answer["settings_rows"].clone(); if let Some(users) = rows.get_mut("users") { *users = without_stamp(users); } rows };
        if rows(&theirs) != rows(&ours) { return Err(format!("D-NO-USER-NAME: 2.x's rows differ past the name and its stamp:\n  2.x: {}\n  rust: {}", rows(&theirs), rows(&ours))) }
        // The users rows the scenario compares at its end: 2.x's past the stamp its save moved, and this build's unchanged.
        if without_stamp(&v2["users"]) != without_stamp(&rust["users"]) { return Err(format!("D-NO-USER-NAME: users differ past the stamp: {} vs {}", v2["users"], rust["users"])) }
        if theirs["status"] == 422 && v2["users"] != rust["users"] { return Err(format!("D-NO-USER-NAME: users differ after a write 2.x refused: {} vs {}", v2["users"], rust["users"])) }
        // The expected answer, written out: the unknown route's (the 501 page as this build renders it), with the rows above.
        let mut expected = expected_head;
        expected["body"] = ours["body"].clone();
        expected["settings_rows"] = before;
        v2["users"] = rust["users"].clone();
        let at = v2["responses"].as_array().unwrap().len() - 1;
        v2["responses"][at] = expected;
        rust["responses"][at] = ours;
    }
    if name == "signup_bad_name" {
        // 2.x refused only the name; this build asks none, so the sign-up is 2.x's own signup_success, whose form differs
        // only by the name: 2.x's answer, account rows, mails and users from that recording (under the name adapter) are
        // the expectation, and D-SIGNUP-NO-THANK-YOU (account_divergences) and the whole comparison run on them as on it.
        if theirs["status"] != 422 || theirs["mails"] != json!([]) { return Err(format!("D-NO-USER-NAME: 2.x no longer refuses {name}: {theirs}")) }
        let twin_name = "signup_success";
        let dir = (0..5).map(|k| grid_recording(&format!("shard-{k}")).path.join("expected").join(twin_name)).find(|d| d.join("expected.json").is_file())
            .ok_or("D-NO-USER-NAME: no signup_success recording")?;
        let twin_scenario = self::scenario(&dir);
        // The two differ by the name and by the status each recording expects of the submit (2.x's 422 and 303), nothing else.
        let expects = |steps: &Value| steps.as_array().and_then(|s| s.last()).map(|s| s["expect"].clone());
        if expects(&scenario["steps"]) != Some(json!(422)) || expects(&twin_scenario["steps"]) != Some(json!(303)) { return Err(format!("D-NO-USER-NAME: {name} and {twin_name} no longer expect 422 and 303")) }
        let without_name = |steps: &Value| {
            let mut steps = steps.clone();
            for step in steps.as_array_mut().into_iter().flatten() {
                if let Some(f) = step["form"].as_object_mut() { f.shift_remove("user[name]"); }
                step.as_object_mut().map(|s| s.shift_remove("expect"));
            }
            steps
        };
        if without_name(&scenario["steps"]) != without_name(&twin_scenario["steps"]) { return Err(format!("D-NO-USER-NAME: {name} and {twin_name} differ past the name and the expected status")) }
        let recorded: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("expected.json")).unwrap()).unwrap();
        let answers: Vec<Value> = recorded["responses"].as_array().unwrap().iter().zip(twin_scenario["steps"].as_array().unwrap()).map(|(answer, step)| v2_answer(answer, step)).collect();
        let at = v2["responses"].as_array().unwrap().len() - 1;
        if answers.len() != at + 1 { return Err(format!("D-NO-USER-NAME: {twin_name} has {} steps", answers.len())) }
        v2["responses"][at] = answers[at].clone();
        v2["users"] = recorded["users"].clone();
    }
    Ok(())
}

/// A16's named divergences (PLAN-A16-signup-password.md), each on the steps it changes, each with a witness that 2.x
/// still behaves as described. What a divergence does not touch is compared whole, the rows and mails of every step included.
fn account_divergences(name: &str, scenario: &Value, v2: &mut Value, rust: &mut Value) -> Result<(), String> {
    if !name.starts_with("signup_") && !name.starts_with("password_") { return Ok(()) }
    let steps = v2["responses"].as_array().map_or(0, Vec::len);
    let token = regex::Regex::new(r#"(id="user_reset_password_token" name="user\[reset_password_token\]" type="hidden" value=")[A-Za-z0-9_-]{20}""#).unwrap();
    for index in 0..steps {
        let (theirs, ours) = (v2["responses"][index].clone(), rust["responses"][index].clone());
        let location = |v: &Value| v["headers"]["location"].as_array().and_then(|l| l.first()).and_then(Value::as_str).or_else(|| v["headers"]["location"].as_str()).unwrap_or("").to_string();
        let text = |v: &Value| v["body"].to_string();
        // The step's locale prefix ("/de/signup" -> "/de").
        let path = scenario["steps"][index]["path"].as_str().unwrap_or("");
        let prefix = path.split('/').nth(1).filter(|segment| deltabadger::web::locale::known(segment).is_some()).map(|l| format!("/{l}")).unwrap_or_default();
        let empty = json!(html::normalize(""));
        // This build's redirect, exactly: 303 to `expected` (the step's locale kept), an empty body. 2.x's other headers stay
        // and are compared; the Location and the session cookie (the flash) are this build's.
        let expect_redirect = |v2: &mut Value, expected: &str, divergence: &str| -> Result<(), String> {
            let found = location(&ours);
            if ours["status"] != 303 || (found != expected && found != format!("http://localhost:3000{expected}")) || ours["body"] != empty {
                return Err(format!("{divergence} step {index}: expected 303 to {expected} with no body: {ours}"));
            }
            // The flash lives in the session: this build must write the session cookie, with the attributes 2.x gives it.
            let session = v2["responses"].as_array().into_iter().flatten().find_map(|r| r["headers"].get("set-cookie").cloned());
            if session.is_none() || ours["headers"].get("set-cookie") != session.as_ref() {
                return Err(format!("{divergence} step {index}: expected the session cookie {session:?} (the flash): {ours}"));
            }
            let answer = &mut v2["responses"][index];
            answer["status"] = json!(303);
            answer["body"] = empty.clone();
            answer["headers"]["location"] = ours["headers"]["location"].clone();
            answer["headers"]["set-cookie"] = session.unwrap_or_default();
            Ok(())
        };
        // D-SIGNUP-NO-THANK-YOU: 2.x sends a signup, new or taken, to /thank-you (302 for a taken address, 303 for a new
        // one); this build answers both 303 to the login page, with the signed_up_but_unconfirmed notice.
        // The flow scenarios follow a link each side mailed with its own random token.
        if name.starts_with("password_flow_") {
            for side in [&mut *v2, &mut *rust] {
                if let Some(lines) = side["responses"][index]["body"].as_array_mut() {
                    for line in lines.iter_mut() { if let Some(l) = line.as_str() { *line = json!(token.replace(l, "${1}[mailed]\"").to_string()); } }
                }
            }
        }
        if location(&theirs).contains("/thank-you") {
            expect_redirect(v2, &format!("{prefix}/login"), "D-SIGNUP-NO-THANK-YOU")?;
        }
        // D-RESET-UPDATE-STALE-TOKEN: 2.x re-renders the form with an error on a hidden field, which nobody sees.
        if theirs["status"] == 422 && text(&theirs).contains("user[reset_password_token]") && ours["status"] == 303 {
            if text(&theirs).contains("form__info--invalid") { return Err(format!("D-RESET-UPDATE-STALE-TOKEN step {index}: 2.x now shows the error: {theirs}")) }
            expect_redirect(v2, &format!("{prefix}/password/new"), "D-RESET-UPDATE-STALE-TOKEN")?;
            continue;
        }
        // D-RESET-NOTICE-COPY: 2.x's reset request shows the confirmation copy.
        for locale in ["en", "de"] {
            let (wrong, right) = (deltabadger::web::i18n::text(locale, "devise.confirmations.send_paranoid_instructions", &[]),
                                  deltabadger::web::i18n::text(locale, "devise.passwords.send_paranoid_instructions", &[]));
            if let Some(lines) = v2["responses"][index]["body"].as_array_mut() {
                for line in lines.iter_mut() {
                    if let Some(l) = line.as_str().filter(|l| l.contains(&wrong)) { *line = json!(l.replace(&wrong, &right)); }
                }
            }
        }
        // D-RESET-FORM-KEEPS-FIELDS: when Devise re-renders the form it drops the code field, the patterns, the email and the
        // minimum length. Compared without them, and this build's form must have them all.
        let devise_refusal = theirs["status"] == 422 && text(&theirs).contains("id=\\\"user_reset_password_token\\\"") && !text(&theirs).contains("data-form--password-strength-length-pattern-value");
        if devise_refusal {
            let two_factor = text(&v2["responses"][0]).contains("user_otp_code_token");
            let full = text(&ours);
            if !full.contains("data-form--password-strength-length-pattern-value") || !full.contains("value=\\\"owner@example.com\\\"") || two_factor != full.contains("user_otp_code_token") {
                return Err(format!("D-RESET-FORM-KEEPS-FIELDS step {index}: this build's form lacks a field: {full}"));
            }
            for side in [&mut *v2, &mut *rust] { without_reset_form_extras(&mut side["responses"][index]["body"]); }
        }
    }
    // ActionController::ParameterMissing: 2.x's test environment shows its exception page; here 400 with public/400.html.
    if name == "signup_no_user" {
        let page = html::normalize(&String::from_utf8_lossy(deltabadger::web::assets::find("/400.html").unwrap().body));
        let last = steps - 1;
        if v2["responses"][last]["status"] != 400 || rust["responses"][last]["status"] != 400 || rust["responses"][last]["body"] != json!(page) {
            return Err(format!("expected 400 with public/400.html: {}", rust["responses"][last]));
        }
        // 2.x's 400 here is its test environment's exception page; production answers the bare public page with these
        // headers (as_parse_error), which this build's answer is then compared against whole.
        v2["responses"][last]["body"] = json!(page);
        v2["responses"][last]["headers"] = json!({
            "content-type": "text/html; charset=utf-8", "cache-control": "no-cache",
            "content-security-policy-report-only": masked_nonce(&deltabadger::web::headers::content_security_policy("n")).0,
        });
    }
    Ok(())
}

/// What Devise drops from the reset form it re-renders (D-RESET-FORM-KEEPS-FIELDS), taken out of a normalized body.
fn without_reset_form_extras(body: &mut Value) {
    let Some(lines) = body.as_array() else { return };
    let mut lines: Vec<String> = lines.iter().map(|l| l.as_str().unwrap_or_default().to_string()).collect();
    let indent = |l: &str| l.len() - l.trim_start().len();
    // The subtree opened at `start`: up to its closing line at the same depth.
    let subtree_end = |lines: &[String], start: usize| (start + 1..lines.len()).find(|&i| indent(&lines[i]) == indent(&lines[start]) && lines[i].trim_start().starts_with("</")).unwrap_or(start);
    // The code field's row, and the minimum length's item.
    for marker in ["id=\"user_otp_code_token\"", "data-form--password-strength-target=\"length\""] {
        let Some(at) = lines.iter().position(|l| l.contains(marker)) else { continue };
        let row = if marker.contains("otp") { (0..at).rev().find(|&i| indent(&lines[i]) < indent(&lines[at])).unwrap_or(at) } else { at };
        let end = subtree_end(&lines, row);
        lines.drain(row..=end);
    }
    let attributes = regex::Regex::new(r#" (pattern|data-form--password-strength-[a-z]+-pattern-value)="[^"]*""#).unwrap();
    let email = regex::Regex::new(r#" value="[^"]*""#).unwrap();
    let lines: Vec<Value> = lines.into_iter()
        .filter(|l| !l.trim().trim_matches('"').trim().is_empty()) // the blank text the removals leave
        .map(|l| { let l = attributes.replace_all(&l, "").to_string(); json!(if l.contains("id=\"user_email\"") { email.replace_all(&l, "").to_string() } else { l }) })
        .collect();
    *body = Value::Array(lines);
}

/// D-IMPORT-BUSY's fence (PLAN-A8-bot-csv): an import that writes rows bumps the bot's Rust-only history generation by one,
/// and nothing else moves it. Checked step by step on this build's rows, then taken out: 2.x has no such key.
fn without_history_generation(name: &str, rust: &mut Value) -> Result<(), String> {
    if !name.starts_with("bot_csv_") { return Ok(()) }
    let key = deltabadger::engine::model::HISTORY_GENERATION;
    let generation = |rows: &Value, id: &Value| rows["bots"].as_array().and_then(|b| b.iter().find(|bot| bot["id"] == *id)).map_or(0, |bot| bot["transient_data"][key].as_i64().unwrap_or(0));
    for (index, response) in rust["responses"].as_array_mut().ok_or("no responses")?.iter_mut().enumerate() {
        if response["action_snapshot"] != true { continue }
        let written = |rows: &Value| rows["transactions"].as_array().map_or(0, Vec::len);
        let grew = written(&response["rows_after"]) > written(&response["rows_before"]);
        for bot in response["rows_after"]["bots"].as_array().cloned().unwrap_or_default() {
            let id = &bot["id"];
            let (before, after) = (generation(&response["rows_before"], id), generation(&response["rows_after"], id));
            let wrote = grew && response["rows_after"]["transactions"].as_array().is_some_and(|rows| rows.iter().any(|row| row["bot_id"] == *id
                && !response["rows_before"]["transactions"].as_array().is_some_and(|old| old.iter().any(|o| o["id"] == row["id"]))));
            if after != before + i64::from(wrote) { return Err(format!("step {index}: bot {id} history generation {before} -> {after}")) }
        }
        for rows in ["rows_before", "rows_after"] {
            for bot in response[rows]["bots"].as_array_mut().into_iter().flatten() {
                if let Some(data) = bot["transient_data"].as_object_mut() { data.remove(key); }
            }
        }
    }
    for bot in rust["bots"].as_array_mut().into_iter().flatten() {
        let Some(mut data) = bot["transient_data"].as_str().and_then(|t| serde_json::from_str::<Value>(t).ok()) else { continue };
        if data.as_object_mut().and_then(|d| d.shift_remove(key)).is_some() { bot["transient_data"] = json!(data.to_string()); }
    }
    Ok(())
}

/// A REST step that writes the tracker or starts its sync (PLAN-A11).
fn tracker_write_step(step: &Value) -> bool {
    let path = step["path"].as_str().unwrap_or("").split('?').next().unwrap_or("");
    step["client"] == "api" && (path.starts_with("/api/v1/transactions/account/") || path == "/api/v1/tracker/sync") && step["method"] != "GET"
}

/// The listed tracker API divergences (PLAN-A11): 2.x's answer is turned into the one this build owes, after checking
/// 2.x still answers what the divergence names. Everything else of the scenario (rows, other steps) stays compared.
fn tracker_api_difference(name: &str, v2: &mut Value) -> Result<(), String> {
    use deltabadger::web::tracker::api;
    // D-EXPORT-CUT-SECOND (#1110): a truncated export leaves out the second the row limit cuts, whole (2.x cuts inside
    // it): 2.x's trailing rows of its last second go, and the count it returned with them (the tag follows below).
    if name == "api_tracker_export_over_cap" {
      for r in v2["responses"].as_array_mut().into_iter().flatten().filter(|r| r["headers"]["x-truncated"] == "true") {
        let body = r["body"].as_str().ok_or("no export body")?.to_string();
        let mut lines: Vec<&str> = body.lines().collect();
        let last = lines.last().map(|l| l[..19.min(l.len())].to_string()).ok_or("an empty export")?;
        let kept = lines.iter().rposition(|l| !l.starts_with(&last)).ok_or("one second only")? + 1;
        let dropped = lines.len() - kept;
        lines.truncate(kept);
        r["body"] = json!(lines.join("\n") + if body.ends_with('\n') { "\n" } else { "" });
        let returned: usize = r["headers"]["x-returned-transactions"].as_str().and_then(|n| n.parse().ok()).ok_or("no returned count")?;
        r["headers"]["x-returned-transactions"] = json!((returned - dropped).to_string());
      }
    }
    // D-CSV-ACCOUNT-COLUMN: the export's `account` column, 1 on every row of a 2.x install, and Rack::ETag's tag of that body.
    // A HEAD's answer keeps the tag of the body it does not send.
    if name.starts_with("api_tracker") {
        use sha2::Digest;
        let mut tags = std::collections::HashMap::new();
        for r in v2["responses"].as_array_mut().into_iter().flatten() {
            if common::csv_account::walk(&mut r["body"]) == 0 { continue; }
            let Some(old) = r["headers"]["etag"].as_str().map(str::to_string) else { continue };
            let body = r["body"].as_str().unwrap_or_default().to_string();
            tags.insert(old, format!("W/\"{}\"", &hex::encode(sha2::Sha256::digest(body.as_bytes()))[..32]));
        }
        for r in v2["responses"].as_array_mut().into_iter().flatten() {
            if let Some(new) = r["headers"]["etag"].as_str().and_then(|old| tags.get(old)).cloned() { r["headers"]["etag"] = json!(new); }
        }
    }
    let responses = v2["responses"].as_array_mut().ok_or("no responses")?;
    let status = |responses: &[Value], i: usize| responses[i]["status"].as_u64().unwrap_or(0);
    // Step `i` answered as step `like` (its status, headers and body; and its jobs, since a refusal enqueues none).
    let answer_as = |responses: &mut Vec<Value>, i: usize, like: usize, v2_status: u64| -> Result<(), String> {
        if status(responses, i) != v2_status { return Err(format!("step {i}: 2.x answers {} where the divergence names {v2_status}", status(responses, i))); }
        let reference = responses[like].clone();
        let step = &mut responses[i];
        for key in ["status", "headers", "body", "job_classes"] { step[key] = reference[key].clone(); }
        for key in ["exception", "sync_keys"] { step.as_object_mut().unwrap().remove(key); }
        Ok(())
    };
    let envelope = |code: &str, message: &str| json!({"data": null, "error": {"code": code, "message": message}}).to_string();
    match name {
        // D-API-DATE-STRICT: Date.parse reads a date out of each; this build answers step 0's invalid_date.
        "api_tracker_d_dates" => for i in 1..=6 { answer_as(responses, i, 0, 200)?; },
        // D-API-ENTRY-TYPE: 2.x filters by the text as given; this build refuses it (step 0's 422 headers).
        "api_tracker_d_entry_type" => for i in 1..=3 {
            answer_as(responses, i, 0, 200)?;
            responses[i]["body"] = json!(envelope("invalid_entry_type", api::INVALID_ENTRY_TYPE));
        },
        // D-API-NONSCALAR: 2.x raises on Array#to_i; this build answers as an unknown exchange (step 0) or the default limit (step 1).
        "api_tracker_d_nonscalar" => { answer_as(responses, 2, 0, 500)?; answer_as(responses, 3, 1, 500)?; answer_as(responses, 4, 0, 500)?; }
        // D-LINK-KIND: 2.x answers "No matching transfer"; this build 422 not_transferable (step 0's 422 headers).
        "api_tracker_d_link_kind" => for i in 1..=2 {
            answer_as(responses, i, 0, 404)?;
            responses[i]["body"] = json!(envelope("not_transferable", api::NOT_TRANSFERABLE));
        },
        // D-PRICE-NONTEXT: 2.x clears (on a row that has no stated price, so nothing is written) and enqueues the ledger.
        "api_tracker_d_price_nontext" => for i in 1..=3 { answer_as(responses, i, 0, 200)?; },
        // D-SYNC-VENUE: a reading key on a venue this build does not sync refuses the sync; nothing is woken.
        "api_tracker_d_sync_venue" => {
            if status(responses, 0) != 202 { return Err("2.x no longer starts the sync".into()); }
            let step = &mut responses[0];
            step["status"] = json!(501);
            step["body"] = json!(envelope("not_ported", &api::sync_unsupported(&["Interactive Brokers"])));
            step["job_classes"] = json!([]);
            step.as_object_mut().unwrap().remove("sync_keys");
        }
        _ => {}
    }
    Ok(())
}

/// D-TAX-NOT-PORTED-GATE (PLAN-A12 item 6): a create this build cannot compute yet is
/// refused up front as 501 `not_ported`, nothing written or queued. Every create 2.x accepted (202) in an `api_tax_d_`
/// scenario becomes that answer, after checking 2.x accepted it and enqueued its job; its pending_report write is taken
/// back (each scenario's accepted creates are its only user writes). Everything else stays compared.
fn tax_api_difference(name: &str, v2: &mut Value) -> Result<(), String> {
    if !name.starts_with("api_tax_d_not_ported") { return Ok(()) }
    let responses = v2["responses"].as_array_mut().ok_or("no responses")?;
    let mut users_before: Option<Value> = None;
    let mut served_last = false;
    for (i, step) in responses.iter_mut().enumerate() {
        if step["status"] != 202 {
            // After a gated create, the owner 2.x left with a pending report is the owner this build never changed.
            if let Some(users) = &users_before { for key in ["rows_before", "rows_after"] { step[key]["users"] = users.clone(); } }
            continue;
        }
        let data: Value = serde_json::from_str(step["body"].as_str().unwrap_or_default()).map_err(|e| format!("step {i}: {e}"))?;
        if step["job_classes"] != json!(["Tax::GenerateReportJob"]) || data["data"]["state"] != "generating" { return Err(format!("step {i}: 2.x no longer accepts the report: {step}")) }
        // A jurisdiction this build computes is served, compared whole, from the owner a gated create left unchanged.
        if deltabadger::tax::jurisdictions::ported(data["data"]["country"].as_str().unwrap_or_default(), data["data"]["year"].as_i64().unwrap_or(0)) {
            if let Some(users) = &users_before { step["rows_before"]["users"] = users.clone(); }
            served_last = true;
            continue;
        }
        served_last = false;
        let message = deltabadger::tax::api::not_ported_message(data["data"]["name"].as_str().ok_or("no jurisdiction name")?);
        step["status"] = json!(501);
        step["body"] = json!(json!({"data": null, "error": {"code": "not_ported", "message": message}}).to_string());
        step["job_classes"] = json!([]);
        step.as_object_mut().unwrap().remove("tax_jobs");
        let users = users_before.get_or_insert_with(|| step["rows_before"]["users"].clone()).clone();
        for key in ["rows_before", "rows_after"] { step[key]["users"] = users.clone(); }
    }
    let users_before = users_before.ok_or("2.x accepted no create: drop or rename this scenario")?;
    if served_last { return Ok(()) }
    for user in v2["users"].as_array_mut().ok_or("no users")? {
        let before = users_before.as_array().into_iter().flatten().find(|row| row["id"] == user["id"]).ok_or("a user 2.x did not hold before")?;
        user["updated_at"] = before["updated_at"].clone();
    }
    Ok(())
}

/// The listed bot CSV divergences (PLAN-A8-bot-csv): 2.x's answer is turned into the one this build owes, after checking
/// 2.x still does what the divergence names. Everything else of the scenario stays compared.
fn bot_csv_difference(name: &str, v2: &mut Value) -> Result<(), String> {
    use deltabadger::web::i18n;
    let notice = |count: i64| if count > 0 { i18n::text("en", "bot.details.stats.import_success", &[("count", i18n::Arg::Count(count))]) }
                              else { i18n::text("en", "bot.details.stats.import_no_new_orders", &[]) };
    let skipped = |count: usize| format!(" {}", i18n::text("en", "bot.details.stats.import_skipped", &[("count", i18n::Arg::Text(&count.to_string()))]));
    // (the import step, 2.x's count, this build's count, the rows skipped and counted, 2.x's rows this build does not write)
    let (step, theirs, ours, counted, dropped): (usize, i64, i64, usize, &[&str]) = match name {
        // D-IMPORT-COUNTS: an open and a cancelled row, skipped uncounted by 2.x.
        "bot_csv_import_not_closed" => (3, 1, 1, 2, &[]),
        // D-IMPORT-COUNTS: QQQM names two members; 2.x counts the skip and shows nothing.
        "bot_csv_import_ambiguous" => (3, 1, 1, 1, &[]),
        // R-IMPORT-INDEX-NO-ASSET: 2.x stores ZZZZ without an asset.
        "bot_csv_import_index_unlisted" => (3, 2, 1, 1, &["imported_1_u-1"]),
        // D-IMPORT-DUP: 2.x's insert_all drops the second d-1 and counts it imported.
        "bot_csv_import_duplicate" => (3, 2, 1, 0, &[]),
        // D-IMPORT-REIMPORT: the bot's own imported id comes back as itself, already held.
        "bot_csv_import_own_export" => (5, 1, 0, 0, &["imported_1_imported_1_o1"]),
        // D-IMPORT-COUNTS: the mismatch alert counts the row it skipped too.
        "bot_csv_import_quote_mismatch" => {
            let alert = i18n::text("en", "bot.details.stats.import_currency_mismatch", &[("csv_quote", i18n::Arg::Text("EUR")), ("bot_quote", i18n::Arg::Text("USD"))]);
            let (from, to) = (format!(" {alert} "), format!(" {alert}{} ", skipped(1)));
            let lines = v2["responses"][4]["body"].as_array_mut().ok_or("the page after the import is not markup")?;
            let shown = lines.iter_mut().filter_map(|line| line.as_str().filter(|l| l.contains(&from)).map(|l| l.replace(&from, &to)).map(|l| *line = json!(l))).count();
            return if shown == 1 { Ok(()) } else { Err(format!("2.x's page shows {from:?} {shown} times")) };
        }
        _ => return Ok(()),
    };
    let responses = v2["responses"].as_array_mut().ok_or("no responses")?;
    let import = responses.get_mut(step).ok_or("no import step")?;
    let rows = import["rows_after"]["transactions"].as_array_mut().ok_or("no transactions after the import")?;
    let before = rows.len();
    rows.retain(|row| !dropped.contains(&row["external_id"].as_str().unwrap_or_default()));
    if before - rows.len() != dropped.len() { return Err(format!("2.x no longer writes {dropped:?}")); }
    if name == "bot_csv_import_index_unlisted" && !rows.iter().all(|row| row["base_asset_id"].is_i64()) { return Err("a row left without an asset".into()); }
    // The rows this build writes take the ids 2.x's dropped ones took.
    let first_new = import["rows_before"]["transactions"].as_array().map_or(0, Vec::len);
    for (i, row) in import["rows_after"]["transactions"].as_array_mut().unwrap().iter_mut().enumerate().skip(first_new) { row["id"] = json!(i as i64 + 1); }
    let page = responses.get_mut(step + 1).ok_or("no page after the import")?;
    let (from, to) = (format!(" {} ", notice(theirs)), format!(" {}{} ", notice(ours), if counted > 0 { skipped(counted) } else { String::new() }));
    let lines = page["body"].as_array_mut().ok_or("the page after the import is not markup")?;
    let shown = lines.iter_mut().filter_map(|line| line.as_str().filter(|l| l.contains(&from)).map(|l| l.replace(&from, &to)).map(|l| *line = json!(l))).count();
    if shown != 1 { return Err(format!("2.x's page shows {from:?} {shown} times")); }
    Ok(())
}

/// Replay the affected page flow in-process, including its real request and engine resync.
/// Cable broadcasts remain covered by the full shard; this checks pages and all database effects
/// without needing the shard's mock HTTP server or WebSocket listener.
#[tokio::test(flavor = "current_thread")]
async fn follow_index_shortfall_pages_and_rows_match_after_engine_resync() {
    let name = "follow_index_create_unbounded";
    let (_recording, root, dirs) = recorded_grid(name);
    assert_eq!(dirs.len(), 1);
    let dir = root.path().join(name);
    let scenario = scenario(&dir);
    let recorded: Value = serde_json::from_str(&std::fs::read_to_string(dirs[0].join("expected.json")).unwrap()).unwrap();
    assert_eq!(recorded["network"], json!([]));
    let mut now: chrono::DateTime<chrono::Utc> = scenario["at"].as_str().unwrap().parse().unwrap();
    let clock = TestClock::starting(now);
    let app = web::app_in(&dir, scenario["secret_key_base"].as_str().unwrap(), None, scenario["env"].as_object().unwrap_or(&serde_json::Map::new()), clock.clone());
    app.attach_engine(Default::default());
    app.attach_jobs(Default::default()).unwrap();
    let mut browser = Browser::default();
    let (mut theirs, mut ours) = (vec![], vec![]);
    for (step, recorded) in scenario["steps"].as_array().unwrap().iter().zip(recorded["responses"].as_array().unwrap()) {
        now += chrono::Duration::seconds(step["advance"].as_i64().unwrap_or(0));
        clock.set(now);
        if step["resync"] == true { rank_fixture(&dir, &app.cipher, now); }
        let before = action_rows(&dir, &app.cipher).unwrap();
        let headers: Vec<_> = step["headers"].as_object().unwrap().iter().map(|(k, v)| (k.as_str(), v.as_str().unwrap())).collect();
        let form: Option<Vec<_>> = step["form"].as_object().map(|f| f.iter().map(|(k, v)| (k.as_str(), v.as_str().unwrap())).collect());
        let csrf = match step["csrf"].as_str() {
            Some("form") => Csrf::Form,
            Some("both") if web::form_token(browser.page.as_deref().unwrap_or_default(), step["path"].as_str().unwrap()).is_some() => Csrf::Both,
            Some("both") => Csrf::Header, // a modal keeps the parent page's meta token, as run() does
            None => Csrf::None,
            other => panic!("unexpected CSRF: {other:?}"),
        };
        let answer = browser.send(&app, step["method"].as_str().unwrap(), step["path"].as_str().unwrap(), form.as_deref(), csrf, &headers).await;
        assert_genuine(&app, &browser, &answer, now, name);
        follow_skipped_chooser(&app, &mut browser, step["path"].as_str().unwrap(), &answer, &headers).await;
        let mut expected = v2_answer(recorded, step);
        let mut actual = rust_answer(&answer, step);
        assert_eq!(action_rows(&dir, &app.cipher).unwrap().0["bot_activity_logs"], before.0["bot_activity_logs"], "no request-side activity");
        if step["resync"] == true {
            let c = rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
            deltabadger::parity::resync_marked(&c, &app.cipher, now).await.unwrap();
        }
        panels_published(&app).await;
        if step["action_snapshot"] == true {
            let after = action_rows(&dir, &app.cipher).unwrap();
            actual["rows_before"] = before.0;
            actual["other_rows_before"] = before.1;
            actual["rows_after"] = after.0;
            actual["other_rows_after"] = after.1;
            actual["may_mutate"] = step["may_mutate"].clone();
            without_ownership(&mut expected);
            without_ownership(&mut actual);
        }
        // Use the full shard's existing, independently validated page divergences too.
        without_broker_gate(&mut expected["body"]);
        with_move_to_label(&mut expected["body"]);
        without_low_funds(&mut actual["body"]);
        without_split_item(&mut actual["body"]);
        without_small_tickers(&mut actual["body"]);
        let path = step["path"].as_str().unwrap_or_default();
        wizard_sheet::key_cards(path, step["method"].as_str().unwrap_or("GET"), &step["form"], &mut expected["body"], &mut actual["body"]).unwrap_or_else(|e| panic!("{name}: D-BOT-KEY-SHEET: {e}"));
        wizard_sheet::sheet_flows(path, step["method"].as_str().unwrap_or("GET"), &mut expected["body"], &mut actual["body"]).unwrap_or_else(|e| panic!("{name}: D-SHEET-EVERYWHERE: {e}"));
        wizard_sheet::wizard_sheet(path, None, &mut expected["body"], &mut actual["body"]).and_then(|_| wizard_sheet::chooser(path, &mut expected, &mut actual)).unwrap_or_else(|e| panic!("{name}: D-WIZARD-SHEET: {e}"));
        let _ = index_rules(&mut actual["body"]);
        let _ = signal_rules(&mut actual["body"]);
        theirs.push(expected);
        ours.push(actual);
    }
    let v2 = json!({"responses":theirs});
    let mut rust = json!({"responses":ours});
    index_shortfall_difference(name, &scenario, &v2, &mut rust).unwrap();
    for (expected, actual) in v2["responses"].as_array().unwrap().iter().zip(rust["responses"].as_array().unwrap()) {
        for key in ["status", "headers", "body"] { assert_eq!(actual[key], expected[key], "{name}: {key}"); }
    }
    for (index, step) in scenario["steps"].as_array().unwrap().iter().enumerate().filter(|(_, s)| s["action_snapshot"] == true) {
        assert_eq!(action_snapshot_difference(name, &v2["responses"][index], &rust["responses"][index]), None, "{step}");
    }
}

#[test]
fn index_shortfall_divergence_accepts_only_the_exact_resync_notice() {
    let name = "follow_index_create_unbounded";
    let scenario = json!({"at":"2026-09-10T12:00:30.123456Z", "steps":[{"method":"POST","path":"/bots/1/index","resync":true},{"method":"GET","path":"/bots/1"}]});
    let v2 = json!({"responses":[{"rows_before":{"bot_activity_logs":[]},"rows_after":{"bot_activity_logs":[]}},
        {"body":["<tbody id=\"orders_list\">","<tr id=\"orders_list_placeholder\">","\" \"","<td class=\"text-center text-inactive\" colspan=\"5\" style=\"padding-bottom: 2rem;\">","\". . .\"","</td>","\" \"","</tr>","\" \"","</tbody>"]}]});
    let note = json!({"id":1,"bot_id":1,"created_at":"2026-09-10 12:00:30.123456", "event":"index_composition_shortfall",
        "level":1,"message":"Index composition: 4 of 10 requested assets are tradable on Alpaca in USD.","details":{"available":4,"requested":10}});
    let mut rust = v2.clone();
    rust["responses"][0]["rows_after"]["bot_activity_logs"] = json!([note]);
    rust["responses"][1]["body"] = json!(["<tbody id=\"orders_list\">","</tbody>"]);
    let mut normalized = rust.clone();
    index_shortfall_difference(name, &scenario, &v2, &mut normalized).unwrap();
    assert_eq!(normalized, v2);
    for (field, bad) in [("id",json!(2)), ("bot_id",json!(2)), ("created_at",json!("2026-09-11")), ("event",json!("other")),
        ("level",json!(0)), ("message",json!("wrong")), ("details",json!({"available":5,"requested":10}))] {
        let mut changed = rust.clone();
        changed["responses"][0]["rows_after"]["bot_activity_logs"][0][field] = bad;
        assert!(index_shortfall_difference(name, &scenario, &v2, &mut changed).is_err(), "{field}");
    }
    for notes in [json!([]), json!([note,note]), json!([note,{"id":2,"event":"unexpected"}])] {
        let mut changed = rust.clone();
        changed["responses"][0]["rows_after"]["bot_activity_logs"] = notes;
        assert!(index_shortfall_difference(name, &scenario, &v2, &mut changed).is_err());
    }
    let mut changed = rust.clone();
    changed["responses"][0]["rows_before"]["bot_activity_logs"] = json!([note]);
    assert!(index_shortfall_difference(name, &scenario, &v2, &mut changed).is_err());
    let mut changed = rust.clone();
    let mut no_resync = scenario.clone();
    no_resync["steps"][0]["resync"] = json!(false);
    assert!(index_shortfall_difference(name, &no_resync, &v2, &mut changed).is_err());
    let mut changed = rust.clone();
    changed["responses"][1]["body"] = json!(["unexpected page"]);
    assert!(index_shortfall_difference(name, &scenario, &v2, &mut changed).is_err());
    let mut changed = rust.clone();
    index_shortfall_difference("follow_index_create", &scenario, &v2, &mut changed).unwrap();
    assert_eq!(changed, rust, "no allowance for another page scenario");
}

// The response is deliberately identical: only a primary row is corrupted in each case.
fn assert_action_snapshot_corruption(table: &str, column: &str, changed: Value) {
    let snapshot = json!({
        "bots": [{"id": 1, "settings_changed_at": "2026-09-10 12:00:30.123456"}],
        "bot_index_assets": [{"id": 3, "target_allocation": 0.6}],
        "bot_activity_logs": [{"id": 7, "event": "started"}],
        "transactions": [], "api_keys": [], "users": []
    });
    let v2 = json!({"responses": [{"status": 200, "headers": {}, "body": "same",
        "action_snapshot": true, "rows_before": snapshot, "rows_after": snapshot,
        "other_rows_before": {}, "other_rows_after": {}}]});
    let mut rust = v2.clone();
    rust["responses"][0]["rows_after"][table][0][column] = changed;
    let message = difference("actions_sensitivity", &v2, &rust)
        .unwrap_or_else(|| panic!("corruption of {table}.{column} passed"));
    assert!(message.contains("actions_sensitivity") && message.contains(table)
        && message.contains("id=") && message.contains(column), "{message}");
    assert_eq!(difference("actions_sensitivity", &v2, &v2), None);
}

#[test]
fn action_snapshot_missing_is_an_error() {
    let answer = json!({"responses": [{"status": 200, "headers": {}, "body": "same", "action_snapshot": true}]});
    let message = difference("actions_missing", &answer, &answer)
        .unwrap_or_else(|| panic!("missing snapshots passed"));
    assert!(message.contains("rows_before"), "{message}");
}

#[test]
fn action_snapshot_allocation() {
    assert_action_snapshot_corruption("bot_index_assets", "target_allocation", json!(0.4));
}

#[test]
fn action_snapshot_settings_timestamp() {
    assert_action_snapshot_corruption("bots", "settings_changed_at", json!("2026-09-10 12:00:30.123000"));
}

#[test]
fn action_snapshot_activity_event() {
    assert_action_snapshot_corruption("bot_activity_logs", "event", json!("stopped"));
}

#[test]
fn action_snapshot_sqlite_types() -> Result<(), Box<dyn std::error::Error>> {
    let c = rusqlite::Connection::open_in_memory()?;
    c.execute_batch("CREATE TABLE bots (id INTEGER, allocation REAL, settings TEXT, transient_data TEXT, label TEXT, stopped_at TEXT);
        INSERT INTO bots VALUES (1, 0.6, '{\"amount\":1,\"carry\":\"1\",\"null\":null,\"array\":[2,1]}', '{}', '{\"plain\":true}', NULL);")?;
    let actual = read_rows(&c, "bots", &[], true)?;
    assert_eq!(actual, json!([{"id": 1, "allocation": 0.6, "settings": {"amount": 1, "carry": "1", "null": null, "array": [2,1]},
        "transient_data": {}, "label": "{\"plain\":true}", "stopped_at": null}]));
    for value in [json!({"amount": "1", "carry": "1", "null": null, "array": [2,1]}),
        json!({"amount": 1, "carry": "1", "array": [2,1]}),
        json!({"amount": 1, "carry": "1", "null": null, "array": [1,2]})] {
        let mut changed = actual.clone();
        changed[0]["settings"] = value;
        assert!(row_difference("actions_types", &json!({"bots": actual}), &json!({"bots": changed})).is_some());
    }
    Ok(())
}

#[test]
fn action_snapshot_forbids_other_primary_writes() {
    let rows: serde_json::Map<String, Value> = ACTION_TABLES.into_iter().map(|table| (table.to_string(), json!([]))).collect();
    let mut response = json!({"rows_before": rows, "rows_after": rows,
        "other_rows_before": {"app_configs": [{"id": 1, "value": "old"}]},
        "other_rows_after": {"app_configs": [{"id": 1, "value": "new"}]}});
    let message = action_snapshot_difference("actions_forbidden", &response, &response)
        .unwrap_or_else(|| panic!("equal forbidden writes passed"));
    assert!(message.contains("forbidden write") && message.contains("app_configs") && message.contains("value"), "{message}");
    response["other_rows_after"] = response["other_rows_before"].clone();
    response["rows_after"]["transactions"] = json!([{"id": 1}]);
    let message = action_snapshot_difference("actions_forbidden", &response, &response)
        .unwrap_or_else(|| panic!("transaction insert passed"));
    assert!(message.contains("transactions") && message.contains("forbidden write"), "{message}");
}

#[test]
fn action_snapshot_scopes_writes_to_the_declared_tables() {
    let rows: serde_json::Map<String, Value> = ACTION_TABLES.into_iter().map(|table| (table.to_string(), json!([]))).collect();
    let mut response = json!({"may_mutate": ["api_keys"], "rows_before": rows, "rows_after": rows, "other_rows_before": {}, "other_rows_after": {}});
    response["rows_after"]["api_keys"] = json!([{"id": 1, "key": "placeholder-key"}]);
    assert_eq!(action_snapshot_difference("scoped", &response, &response), None, "a declared table may change");
    response["rows_after"]["bots"] = json!([{"id": 1}]);
    let message = action_snapshot_difference("scoped", &response, &response).unwrap_or_else(|| panic!("an undeclared bot insert passed"));
    assert!(message.contains("forbidden write") && message.contains("bots"), "{message}");
    response["rows_after"]["bots"] = json!([]);
    response.as_object_mut().unwrap().remove("may_mutate");
    let message = action_snapshot_difference("scoped", &response, &response).unwrap_or_else(|| panic!("a key write passed a bot action"));
    assert!(message.contains("forbidden write") && message.contains("api_keys"), "{message}");
}

/// Rust's own tables (rust_schema_migrations and the registry's) exist only on Rust's side: they are left out of
/// 2.x against Rust, but a write to one during an action is still a forbidden write.
#[test]
fn action_snapshot_leaves_rust_tables_out_of_v2_against_rust_but_not_out_of_forbidden_writes() {
    let rows: serde_json::Map<String, Value> = ACTION_TABLES.into_iter().map(|table| (table.to_string(), json!([]))).collect();
    let v2 = json!({"rows_before": rows, "rows_after": rows, "other_rows_before": {}, "other_rows_after": {}});
    let mut rust = v2.clone();
    for key in ["other_rows_before", "other_rows_after"] { rust[key]["rust_schema_migrations"] = json!([{"version": "20990101000001"}]); }
    assert_eq!(action_snapshot_difference("rust_tables", &v2, &rust), None, "a Rust-only table is not a 2.x difference");
    rust["other_rows_after"]["rust_schema_migrations"] = json!([]);
    let message = action_snapshot_difference("rust_tables", &v2, &rust).unwrap_or_else(|| panic!("a write to a Rust table passed"));
    assert!(message.contains("forbidden write") && message.contains("rust_schema_migrations"), "{message}");
    let mut rust = v2.clone();
    rust["other_rows_before"]["schema_migrations"] = json!([{"version": "1"}]);
    rust["other_rows_after"]["schema_migrations"] = json!([{"version": "1"}]);
    assert!(action_snapshot_difference("rust_tables", &v2, &rust).is_some(), "a 2.x table still compares");
}

#[test]
fn venue_transcripts_raw_rows_and_session_values_are_compared() {
    let account = json!({"method": "GET", "host": "paper-api.alpaca.markets", "path": "/v2/account", "params": []});
    let v2 = json!({"responses": [{"status": 200, "headers": {}, "body": "same", "venue_requests": [account],
        "raw_rows": {"bots": [{"id": 1, "settings": "{\"a\":1.0}"}]}, "session": {"tracker_connect": {"exchange_id": 1}}, "job_classes": []}], "users": [], "bots": []});
    assert_eq!(difference("transcript", &v2, &v2), None);
    let changed = |key: &str, value: Value| { let mut rust = v2.clone(); rust["responses"][0][key] = value; rust };
    let extra = json!([account, {"method": "DELETE", "host": "paper-api.alpaca.markets", "path": "/v2/orders/1", "params": []}]);
    for (key, value) in [("venue_requests", extra), ("venue_requests", Value::Null), ("raw_rows", json!({"bots": [{"id": 1, "settings": "{\"a\":1}"}]})),
                         ("session", json!({"tracker_connect": null})), ("job_classes", json!(["rust:ledger_sync"])), ("job_classes", Value::Null)] {
        let message = difference("transcript", &v2, &changed(key, value.clone())).unwrap_or_else(|| panic!("{key} = {value} passed"));
        assert!(message.contains(key), "{message}");
    }
}

/// The explicitly different action contracts still assert both databases, including 2.x's writes.
/// Only the named action response is adapted; authentication and every other fragment stay compared.
fn action_divergence(name: &str, scenario: &Value, v2: &Value, rust: &Value) -> Option<Result<(),String>> {
    if !name.starts_with("actions_") { return None }
    // Rust-only ownership bookkeeping is asserted by the lifecycle/placement protocol
    // tests. Keep every business field and response byte in this 2.x comparison.
    let business = |source: &Value| {
        let mut value = source.clone();
        for response in value["responses"].as_array_mut().unwrap() {
            for key in ["rows_before", "rows_after"] {
                if response.get(key).is_some() {
                    response[key] = common::ownership_business_rows(response[key].take());
                }
            }
        }
        value
    };
    let v2 = business(v2);
    let rust = business(rust);
    let (v2, rust) = (&v2, &rust);
    Some((|| {
        if let Some(kind) = scenario.get("divergence") {
            if kind != "crypto_actions" { return Err(format!("unknown divergence: {kind}")); }
        }
        let mut expected = v2.clone();
        let steps = scenario["steps"].as_array().ok_or("missing steps")?;
        let responses = expected["responses"].as_array_mut().ok_or("missing responses")?;
        let ours = rust["responses"].as_array().ok_or("missing Rust responses")?;
        if responses.len()!=ours.len() { return Err("response count differs".into()) }
        for (index,(a,b)) in responses.iter_mut().zip(ours).enumerate() {
            let step = steps.get(index).ok_or("missing step")?;
            if step["action_snapshot"] != true { continue }
            for (side,value) in [("2.x",&*a),("Rust",b)] {
                if let Some(error)=action_snapshot_difference(side,value,value) { return Err(error) }
            }
            if let Some(error)=row_difference("before action",&a["rows_before"],&b["rows_before"]) { return Err(error) }
            let path=step["path"].as_str().ok_or("missing action path")?;
            let locale=if path.starts_with("/de/") {"de"}else{"en"};
            let n=name.strip_prefix("actions_").ok_or("action name")?;
            if scenario["divergence"] == "crypto_actions" {
                if a["status"] != 200 || b["status"] != 200 { return Err(format!("crypto action expected 200: {} / {}", a["status"], b["status"])); }
                if path.contains("start_fresh=false") {
                    let request = json!({"requested_at":"2026-09-10T12:00:30.123456Z", "was_stopped":true});
                    let bot = b["rows_after"]["bots"].as_array().and_then(|rows| rows.iter().find(|row| row["id"] == 1)).ok_or("crypto bot")?;
                    if bot["transient_data"]["rust_continue_start"] != request { return Err("continue request payload differs".into()); }
                    let expected_bot = a["rows_after"]["bots"].as_array_mut().and_then(|rows| rows.iter_mut().find(|row| row["id"] == 1)).ok_or("2.x crypto bot")?;
                    if expected_bot["transient_data"].get("rust_continue_start").is_some() { return Err("2.x unexpectedly has engine request".into()); }
                    expected_bot["transient_data"]["rust_continue_start"] = request;
                }
                continue;
            }
            if n=="start_no_key" {
                // #507 closes this former divergence: require real 422 parity and no writes on either side.
                for (side,response) in [("2.x",&*a),("Rust",b)] {
                    if response["status"]!=422 { return Err(format!("{side} key validation must return 422")); }
                    if let Some(error)=row_difference(side,&response["rows_before"],&response["rows_after"]) { return Err(error); }
                }
            }
            if n.strip_prefix("venue_basket_").and_then(|rest|rest.strip_suffix("_not_ported_reverse")).is_some() {
                // 2.x flips a buying basket of several into selling. This crate commits the same rotation and answers the listed
                // ⇄ refresh (below), and the page it refreshes to is then refused: the engine sells a basket of several on
                // Kraken and Binance (plan CB T3), but these pages do not render one that sells on any venue yet (6b-web).
                if a["status"]!=200 || b["status"]!=200 { return Err(format!("{n}: expected 200 from both, got {} / {}",a["status"],b["status"])) }
                let flipped=a["rows_after"]["bots"].as_array().and_then(|rows|rows.iter().find(|row|row["id"]==1)).ok_or("2.x bot 1")?;
                if flipped["settings"]["direction"]!="selling" { return Err(format!("{n}: 2.x no longer flips the basket into selling")) }
                if b["body"]!=json!(html::normalize(deltabadger::web::turbo::refresh())) { return Err(format!("{n}: expected a refresh, got {}",b["body"])) }
                a["body"]=b["body"].clone();
                continue;
            }
            if let Some(rotation)=n.strip_prefix("reverse_").or_else(|| n.strip_prefix("venue_kraken_reverse_")).or_else(|| n.strip_prefix("venue_binance_reverse_")) {
                // Listed divergence (plan 6a, Revision r4): 2.x answers ⇄ with the settings, Start/Stop and metrics panels
                //. The metrics panel is drawn from figures this build does not compute for a
                // request, so it commits the same rotation and answers a refresh, which redraws the bot page it now serves. The
                // request calls no venue: a resting order's cancel is left to the engine (`rust_reversal_cancels`), where 2.x
                // sends it inline. Every other row, the status and the headers stay 2.x's.
                if a["status"]!=200 || b["status"]!=200 { return Err(format!("{n}: expected 200 from both, got {} / {}",a["status"],b["status"])) }
                if b["body"]!=json!(html::normalize(deltabadger::web::turbo::refresh())) { return Err(format!("{n}: expected a refresh, got {}",b["body"])) }
                if rotation=="scheduled" {
                    // 2.x enqueues Bot::ActionJob at next_interval_checkpoint_at from the new start. Live, its clock has moved past
                    // that start, so the job lands one interval on (hourly here); the recorder's frozen clock puts it at the start
                    // itself. This crate holds the live answer in its own deferral, which the queue 2.x's job sits in is not compared with.
                    let bot=b["rows_after"]["bots"].as_array().and_then(|rows|rows.iter().find(|row|row["id"]==1)).ok_or("Rust bot 1")?;
                    let deferral=&bot["transient_data"]["rust_defer_until"];
                    // One interval of each bot: hourly (Alpaca's coin), a day (Kraken), a week (Binance).
                    let until=if n.starts_with("venue_kraken_") {"2026-09-11T12:00:30.123456Z"} else if n.starts_with("venue_binance_") {"2026-09-17T12:00:30.123456Z"} else {"2026-09-10T13:00:30.123456Z"};
                    if deferral["until"]!=until || deferral["origin"]!="local" { return Err(format!("{n}: the next checkpoint is not one interval after the flip: {deferral}")) }
                    let expected=a["rows_after"]["bots"].as_array_mut().and_then(|rows|rows.iter_mut().find(|row|row["id"]==1)).ok_or("2.x bot 1")?;
                    expected["transient_data"]["rust_defer_until"]=deferral.clone();
                }
                if rotation=="waiting_buy" {
                    let bot=a["rows_after"]["bots"].as_array_mut().and_then(|rows|rows.iter_mut().find(|row|row["id"]==1)).ok_or("2.x bot 1")?;
                    if bot["transient_data"]["flip_reserve_pending"]!=json!([1]) { return Err("2.x no longer leaves the resting buy's reserve to its final poll".into()) }
                    bot["transient_data"][deltabadger::engine::reversal::CANCELS]=json!([{"id":1,"registered":true,"sent":false}]);
                    // 2.x cancels and re-reads the order inline; this crate sends nothing from the request.
                    let order=|method:&str| json!({"method":method,"host":"paper-api.alpaca.markets","path":"/v2/orders/order-1-BTC-2026-09-10T11:00:00Z","params":[]});
                    if a.get("venue_requests")!=Some(&json!([order("DELETE"),order("GET")])) || b.get("venue_requests").is_some() {
                        return Err(format!("{n}: expected 2.x's inline cancel and no request from this crate: {:?} / {:?}",a.get("venue_requests"),b.get("venue_requests")))
                    }
                    a.as_object_mut().ok_or("response object")?.remove("venue_requests");
                }
                a["body"]=b["body"].clone();
                continue;
            }
            let start_guard=matches!(n,"single_start"|"basket_start"|"index_start"|"start_created"|"start_stopped"|"start_missing"|"start_future"|"start_missed_false"|"start_missed_true"|"extra_paid_start_start_fresh_false"|"extra_paid_start_start_fresh_true"|"extra_defaults_start_start_fresh_true"|"extra_hour"|"extra_start_0"|"extra_start_1"|"extra_start_TRUE"|"extra_start_false"
                |"index_history_start_false"|"index_history_start_true"|"basket_sold_start_false"|"basket_sold_start_true");
            // Their histories pass the page and the engine; the guard refuses only what refuses every stock bot of this grid, whose
            // listings carry no instrument type.
            if n.starts_with("index_history_start") || n.starts_with("basket_sold_start") {
                let body=b["body"].to_string();
                if !body.contains("asset category Stock / instrument") || body.contains("order(s)") || body.contains("row(s)") {
                    return Err(format!("{n}: the guard refused something other than the grid's stock listings: {body}"));
                }
            }
            let working_start=matches!(n,"start_scheduled"|"start_executing"|"start_retrying"|"start_waiting");
            let working_settings=matches!(n,"working_amount"|"working_limit"|"working_smart");
            let html=matches!(n,"extra_html_update"|"extra_html_start_start_fresh_true"|"extra_html_stop"|"extra_html_archive"|"venue_basket_kraken_html"|"venue_basket_binance_html");
            let scope=matches!(n,"start_invalid"|"update_exchange_ibkr");
            let safety=matches!(n,"stop_invalid"|"archive_invalid"|"stop_archived");
            // No flag starts fresh (start_missing is an ordinary guarded start); only a junk flag is refused as such.
            // A junk flag is refused before the row is read, so a working bot answers it too (start_junk_working).
            let flag=matches!(n,"start_junk"|"start_junk_working");
            let empty=n=="extra_empty_root";
            if start_guard || working_start || working_settings || html || scope || safety || flag || empty {
                let v2_status=if html {406}
                    else if empty {400} else if working_start || flag || matches!(n,"start_no_key"|"start_invalid"|"archive_invalid") {422} else {200};
                let rust_status=if empty {400} else if html {406} else if scope {501} else if safety {200} else {422};
                if a["status"]!=v2_status || b["status"]!=rust_status { return Err(format!("{n}: expected 2.x {v2_status}, Rust {rust_status}; got {} / {}",a["status"],b["status"])) }
                // HTML update, stop and archive are refused before they write; HTML start still commits first.
                // 2.x's stop skips settings validation, so an invalid row stops as any other does.
                let v2_rows=expected_action_rows(if n=="stop_invalid" {"extra_html_stop"} else {n},step,&a["rows_before"],v2_status==200 || n=="extra_html_start_start_fresh_true")?;
                if let Some(error)=row_difference("2.x measured action",&v2_rows,&a["rows_after"]) { return Err(error) }
                let rust_rows=if safety { expected_action_rows(if n=="archive_invalid" {"extra_html_archive"}else{"extra_html_stop"},step,&b["rows_before"],true)? } else { b["rows_before"].clone() };
                if let Some(error)=row_difference("Rust fixed action contract",&rust_rows,&b["rows_after"]) { return Err(error) }
                let mut headers=refusal_headers(true);
                if html { headers.as_object_mut().ok_or("headers")?.remove("content-type"); }
                else if !scope { headers["content-type"]=json!("text/vnd.turbo-stream.html; charset=utf-8"); }
                if b["headers"]!=headers { return Err(format!("{n}: Rust action headers differ: {} / {headers}",b["headers"])) }
                let body=b["body"].to_string();
                if html {
                    if !body.contains("Not Acceptable") && b["body"]!=json!("") && b["body"]!=json!([]) { return Err(format!("unexpected 406 body: {body}")) }
                } else if scope {
                    if !body.contains(path) { return Err("scope refusal does not name the request".into()) }
                } else if safety {
                    if n=="stop_invalid" && !body.contains("refresh") { return Err("unrenderable safety write must refresh".into()) }
                    if n=="archive_invalid" && stream_targets(b)!=vec!["status_bar_bots_dca_multi_asset_1","progress_bar_bots_dca_multi_asset_1","status_button_bots_dca_multi_asset_1","tile_status_button_bots_dca_multi_asset_1","menu_bots_dca_multi_asset_1","bot-count"] { return Err("safety Archive fragments differ".into()) }
                    if n=="stop_archived" && stream_targets(b)!=vec!["settings","exchange_select","status_button_bots_dca_multi_asset_1","tile_status_button_bots_dca_multi_asset_1","status_button_bots_dca_multi_asset_2","tile_status_button_bots_dca_multi_asset_2"] { return Err("archived Stop fragments differ".into()) }
                } else {
                    // A refused start on a working bot re-renders its panel, whichever refusal it is.
                    let six=working_start || n=="start_junk_working" || working_settings || empty;
                    let targets=stream_targets(b);
                    let wanted=if six { vec!["label_bots_dca_multi_asset_1","settings","exchange_select","status_bar_bots_dca_multi_asset_1","progress_bar_bots_dca_multi_asset_1","status_button_bots_dca_multi_asset_1","tile_status_button_bots_dca_multi_asset_1","flash"] } else {vec!["flash"]};
                    if targets!=wanted { return Err(format!("{n}: stream targets {targets:?}, expected {wanted:?}")) }
                    let key=if working_start {"engine.already_running"} else if flag {"engine.invalid_start_fresh"} else {"engine.write_refused"};
                    if start_guard || working_start || working_settings || flag {
                        let text=deltabadger::web::i18n::text(locale,key,&[("reason",deltabadger::web::i18n::Arg::Text("[reason]"))]);
                        let needle=text.split("[reason]").next().ok_or("translation")?;
                        if !body.contains(needle) { return Err(format!("{n}: missing {key}: {body}")) }
                    }
                    if working_settings {
                        // The five shared fragments remain exact even though the guard adds a flash.
                        if without_flash(&a["body"])!=without_flash(&b["body"]) { return Err(format!("{n}: a non-flash fragment differs")) }
                    }
                }
                // These are the exact differing fields after asserting their individual contracts.
                for key in ["status","headers","body","rows_after","exception"] {
                    if let Some(value)=b.get(key) { a[key]=value.clone(); } else { a.as_object_mut().ok_or("response object")?.remove(key); }
                }
            } else if matches!(n,"single_label"|"basket_label"|"index_label") {
                // 2.x trusts its label as stream HTML. Compare the entire remainder, and require
                // the Rust label to be a single escaped text node with the exact submitted text.
                let mut raw=a["body"].as_array().ok_or("2.x HTML")?.clone();
                let replacement=b["body"].as_array().ok_or("Rust HTML")?;
                let end=raw.iter().position(|v|v.as_str().is_some_and(|s|s.trim()=="</turbo-stream>")).ok_or("label stream")?;
                let rust_end=replacement.iter().position(|v|v.as_str().is_some_and(|s|s.trim()=="</turbo-stream>")).ok_or("Rust label stream")?;
                if !raw[..end].iter().any(|v|v.as_str().is_some_and(|s|s.trim()=="<b>")) { return Err("2.x label is no longer unescaped: retire divergence".into()) }
                if replacement[..rust_end].iter().any(|v|v.as_str().is_some_and(|s|s.trim()=="<b>")) || !b["body"].to_string().contains("A <b>&") { return Err("unsafe or changed label".into()) }
                raw.splice(..=end,replacement[..=rust_end].iter().cloned());
                a["body"]=json!(raw);
            }
        }
        difference(name,&expected,rust).map_or(Ok(()),Err)
    })())
}

fn stream_targets(response: &Value) -> Vec<&str> {
    response["body"].as_array().into_iter().flatten().filter_map(|v| {
        let s=v.as_str()?.trim();
        if !s.starts_with("<turbo-stream ") { return None }
        s.split("target=\"").nth(1)?.split('"').next()
    }).collect()
}
fn without_flash(body: &Value) -> Value {
    let mut out=vec![];
    let mut flash=false;
    for line in body.as_array().into_iter().flatten() {
        let text=line.as_str().unwrap_or("");
        if text.contains("<turbo-stream action=\"prepend\" target=\"flash\">") { flash=true; }
        if !flash { out.push(line.clone()); }
        if flash && text.trim()=="</turbo-stream>" { flash=false; }
    }
    json!(out)
}

fn expected_action_rows(name: &str, step: &Value, before: &Value, writes: bool) -> Result<Value,String> {
    let mut rows=before.clone();
    if !writes { return Ok(rows) }
    if name=="stop_archived" { return Ok(rows) }
    let at="2026-09-10 12:00:30.123456";
    let bots=rows["bots"].as_array_mut().ok_or("bots snapshot")?;
    let bot=bots.iter_mut().find(|r|r["id"]==1).ok_or("bot 1")?;
    let mut event=None;
    if name=="update_exchange_ibkr" {
        bot["exchange_id"]=json!(2); bot["updated_at"]=json!(at); bot["settings_changed_at"]=json!(at);
        for key in ["price_limit_in_ticker_id","price_drop_limit_in_ticker_id","moving_average_limit_in_ticker_id","indicator_limit_in_ticker_id","sell_price_limit_in_ticker_id","sell_price_drop_limit_in_ticker_id","sell_moving_average_limit_in_ticker_id","sell_indicator_limit_in_ticker_id"] {bot["settings"][key]=json!(4);}
        for member in rows["bot_index_assets"].as_array_mut().ok_or("members")? {
            if member["bot_id"]==1 { member["ticker_id"]=json!(if member["asset_id"]==2 {2}else{4});member["updated_at"]=json!(at); }
        }
        return Ok(rows)
    }
    if name.starts_with("working_") || name=="extra_html_update" {
        if name=="extra_html_update" { bot["label"]=json!("Renamed"); }
        else {
            let form=step["form"].as_object().ok_or("working form")?;
            for (key,value) in form {
                let field=key.strip_prefix("bots_dca_multi_asset[").and_then(|s|s.strip_suffix(']')).ok_or("working field")?;
                let text=value.as_str().ok_or("working value")?;
                bot["settings"][field]=match field {
                    "limit_ordered"|"smart_intervaled" => json!(text=="1"),
                    "limit_order_pcnt_distance" => json!(0.04),
                    _ => json!(text.parse::<f64>().map_err(|e|e.to_string())?),
                };
            }
            bot["settings_changed_at"]=json!(at);
            bot["transient_data"]["missed_quote_amount"]=if name=="working_smart" {json!(10.0)}else{json!(5)};
            bot["transient_data"]["missed_quote_amount_was_set"]=Value::Null;
        }
        bot["updated_at"]=json!(at);
    } else if matches!(name,"extra_html_stop"|"extra_html_archive") {
        bot["status"]=json!(if name=="extra_html_archive" {7}else{2});bot["stopped_at"]=json!(at);bot["updated_at"]=json!(at);bot["stop_message_key"]=Value::Null;
        event=Some(("stopped",json!({})));
    } else {
        let path=step["path"].as_str().ok_or("start path")?;
        let fresh=!(path.ends_with("=false") || path.ends_with("=0"));
        bot["status"]=json!(1);bot["updated_at"]=json!(at);bot["stop_message_key"]=Value::Null;
        if fresh {
            bot["started_at"]=json!(match name {"start_future"=>"2026-09-12 10:00:00","extra_hour"=>"2026-09-11 10:00:00",_=>at});
            if bot["transient_data"].get("last_action_job_at").is_some() { bot["transient_data"]["last_action_job_at"]=Value::Null; }
            bot["transient_data"]["missed_quote_amount"]=Value::Null;
        }
        if name=="extra_hour" {
            bot["settings"]["start_at"]=json!("2026-09-11T10:00:00Z");bot["settings_changed_at"]=json!(at);
            bot["transient_data"]["missed_quote_amount"]=json!(0);
            bot["transient_data"]["missed_quote_amount_was_set"]=Value::Null;
        }
        if name=="extra_defaults_start_start_fresh_true" {
            for (key,value) in [("smart_interval_quote_amount",json!(10.0)),("limit_ordered",json!(false)),("quote_amount_limit",json!(1000)),("price_limit",json!(1000000))] { bot["settings"][key]=value; }
        }
        event=Some(("started",json!({"start_fresh":fresh})));
    }
    if let Some((event,details))=event {
        let logs=rows["bot_activity_logs"].as_array_mut().ok_or("logs")?;
        let id=logs.iter().filter_map(|r|r["id"].as_i64()).max().unwrap_or(0)+1;
        logs.push(json!({"id":id,"bot_id":1,"event":event,"level":0,"message":null,"details":details,"created_at":at}));
    }
    Ok(rows)
}

#[test]
fn action_unknown_divergence_is_rejected() {
    let scenario = json!({"divergence": "typo", "steps": []});
    let answer = json!({"responses": [], "users": [], "bots": []});
    assert!(matches!(action_divergence("actions_single_start", &scenario, &answer, &answer),
        Some(Err(message)) if message.contains("unknown divergence")));
}

// Subscribe to the streams, then use a marker to collect broadcasts without a timing sleep.
struct ActionObserver {
    /// The streams subscribed to; the first carries the marker that ends a drain.
    streams: Vec<String>,
    socket: tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    _server: ActionServer,
}
struct ActionServer(tokio::task::JoinHandle<()>);
impl Drop for ActionServer { fn drop(&mut self) { self.0.abort(); } }
impl ActionObserver {
    async fn open(app: &App, cookie: Option<&str>, streams: &[&str]) -> Result<Self, Box<dyn std::error::Error>> {
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let served = app.clone();
        let server = ActionServer(tokio::spawn(async move { let _ = deltabadger::web::server::serve_on(listener, served, Default::default()).await; }));
        let mut request = format!("ws://{address}/cable").into_client_request()?;
        request.headers_mut().insert("origin", format!("http://{address}").parse()?);
        request.headers_mut().insert("sec-websocket-protocol", "actioncable-v1-json".parse()?);
        request.headers_mut().insert("cookie", format!("_deltabadger_rust_session={}", cookie.ok_or("signed-in observer cookie")?).parse()?);
        let socket = tokio::time::timeout(std::time::Duration::from_secs(5), tokio_tungstenite::connect_async(request)).await??.0;
        let mut observer = Self { streams: streams.iter().map(|s| s.to_string()).collect(), socket, _server: server };
        for stream in streams {
            let identifier = json!({"channel":"Turbo::StreamsChannel", "signed_stream_name":cable::signed_stream_name(&app.keys.streams, stream)}).to_string();
            observer.socket.send(Message::Text(json!({"command":"subscribe", "identifier":identifier}).to_string().into())).await?;
            observer.receive(true).await?;
        }
        Ok(observer)
    }
    /// The payloads received until the subscription is confirmed or the marker arrives.
    async fn receive(&mut self, subscribing: bool) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        use futures_util::StreamExt;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut payloads = vec![];
            while let Some(message) = self.socket.next().await {
                let value: Value = serde_json::from_str(message?.to_text()?)?;
                if subscribing && value["type"] == "confirm_subscription" || value["message"] == "parity-marker" { return Ok(payloads); }
                if let Some(payload) = value["message"].as_str() { payloads.push(payload.to_string()); }
            }
            Err("action observer closed".into())
        }).await?
    }
    async fn drain(&mut self, app: &App) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        app.hub.broadcast(&self.streams[0], "parity-marker");
        self.receive(false).await
    }
}

#[path = "support/page_figures_grid.rs"]
mod page_figures_grid;

async fn mount_rule_reads(server: &wiremock::MockServer) {
    use wiremock::{matchers, Mock, ResponseTemplate};
    Mock::given(matchers::path("/api.gemini.com/v1/approvedAddresses/account/bitcoin"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"approvedAddresses": [
            {"network": "bitcoin", "address": "bc1qx0destination0000000000000000000000", "label": "cold", "status": "active"}
        ]}))).with_priority(10).mount(server).await;
    // Binance's address book and coin list, which 2.x's tile start never reads: Rust's start re-lists the destination
    // against both (§4, D-RULE-ADDRESS-RECHECK).
    Mock::given(matchers::path("/api.binance.com/sapi/v1/capital/withdraw/address/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"coin": "BTC", "network": "BTC", "address": "bc1qx0destination0000000000000000000000"}
        ]))).with_priority(10).mount(server).await;
    Mock::given(matchers::path("/api.binance.com/sapi/v1/capital/config/getall"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"coin": "BTC", "networkList": [
            {"network": "BTC", "withdrawEnable": true, "withdrawTag": false, "withdrawFee": "0.0001", "isDefault": true}
        ]}]))).with_priority(10).mount(server).await;
    Mock::given(matchers::header("X-GEMINI-APIKEY", "rules-empty"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"approvedAddresses":[]}))).with_priority(1).mount(server).await;
    Mock::given(matchers::header("X-GEMINI-APIKEY", "rules-failed"))
        .respond_with(ResponseTemplate::new(503).set_body_json(json!({"result":"error","reason":"System"})))
        .with_priority(1).mount(server).await;
}

/// W1's named differences remove only the affected venue option, destination member, or refused action.
/// The remaining HTML, session, requests and rows still pass through the ordinary comparator.
fn rules_listed_entry_picker(v2: &mut Value, rust: &Value) -> Result<(), String> {
    let (Some(a), Some(b)) = (v2.as_array_mut(), rust.as_array()) else { return Ok(()); };
    // The recorded W1 grid lists one Gemini destination, with this address and network.
    // Assert the complete new option value, retaining all other attributes and text verbatim.
    let address = "bc1qx0destination0000000000000000000000";
    let identity = format!("{{\"address\":{address:?},\"network\":\"bitcoin\",\"tag\":null,\"key\":null}}");
    let mut in_picker = false;
    for (old, new) in a.iter_mut().zip(b) {
        let Some(line) = old.as_str() else { continue; };
        if line.trim_start().starts_with("<input ") && attr(line, "data-rule-toggle-target").as_deref() == Some("checkbox") {
            // D-RULE-LISTED-ENTRY: native validation must stop every change action,
            // restoring the checkbox before submission, styling or disabling runs.
            let guard = "if (!this.form.checkValidity()) { this.form.reportValidity(); this.checked = !this.checked; event.stopImmediatePropagation(); }";
            let expected = line.replace(" type=\"checkbox\"", &format!(" onchange={guard:?} type=\"checkbox\""));
            if new != &json!(expected) { return Err("D-RULE-LISTED-ENTRY: only the native validation guard may differ on the toggle".into()); }
            *old = json!(expected);
        } else if line.trim_start().starts_with("<select ") && matches!(attr(line,"name").as_deref(), Some("address" | "rules_withdrawal[address]")) {
            let expected = line.replace("name=\"address\"", "name=\"destination\"")
                .replace("name=\"rules_withdrawal[address]\"", "name=\"rules_withdrawal[destination]\"");
            let expected = expected.strip_suffix('>').unwrap().to_string()
                + if attr(line, "name").as_deref() == Some("address") { " required=\"\">" } else { " required=\"required\">" };
            if new != &json!(expected) { return Err("D-RULE-LISTED-ENTRY: unexpected picker attributes".into()); }
            *old = json!(expected);
            in_picker = true;
        } else if in_picker && line.trim_start().starts_with("<option ") {
            if attr(line,"value").as_deref() != Some(address) { return Err("D-RULE-LISTED-ENTRY: recorded destination changed".into()); }
            let expected = line.replace(&format!("value={address:?}"), &format!("value={identity:?}"));
            if new != &json!(expected) { return Err("D-RULE-LISTED-ENTRY: option must carry exactly Gemini's listed destination".into()); }
            *old = json!(expected);
        } else if in_picker && line.trim() == "</select>" {
            in_picker = false;
        }
    }
    Ok(())
}

/// The Binance tile's start, now that Binance withdraws (D-RULE-BINANCE-NO-LIVE-FIXTURE): only these named differences,
/// each asserted exactly.
fn rules_start_differences(name: &str, step: &Value, a: &mut Value, b: &Value) -> Result<(),String> {
    if step["method"]!="PATCH" { return Ok(()) }
    if matches!(name,"rules_tile_start_created"|"rules_tile_start_stopped") {
        // D-RULE-ADDRESS-RECHECK: the one service re-lists the destination (address book, then the coin list's networks,
        // §4) before it schedules; 2.x starts unchecked.
        let read=json!([{"method":"GET","host":"api.binance.com","path":"/sapi/v1/capital/withdraw/address/list","params":[["recvWindow","5000"]]},
            {"method":"GET","host":"api.binance.com","path":"/sapi/v1/capital/config/getall","params":[["recvWindow","5000"]]}]);
        if !a["venue_requests"].is_null() || b["venue_requests"]!=read { return Err(format!("D-RULE-ADDRESS-RECHECK: {name} reads the address list and coin list once: {} / {}", a["venue_requests"], b["venue_requests"])) }
        a["venue_requests"]=read;
        // D-RULE-LISTED-ENTRY: the start stores the listed entry's exact network; nothing else in the row differs.
        let mut v2=a["raw_rows"].clone();
        let mut settings:Value=serde_json::from_str(v2["rules"][0]["settings"].as_str().unwrap_or("null")).unwrap_or(Value::Null);
        if settings.get("network").is_some() { return Err(format!("{name}: the recorded 2.x row changed")) }
        settings["network"]=json!("BTC");
        v2["rules"][0]["settings"]=json!(settings.to_string());
        if v2!=b["raw_rows"] { return Err(format!("D-RULE-LISTED-ENTRY: {name} adds only the listed network: {} / {}", v2, b["raw_rows"])) }
        a["raw_rows"]=b["raw_rows"].clone();
    }
    if name=="rules_tile_start_invalid" {
        // D-RULE-ONE-MATRIX: every surface refuses with the API's Bounds message (2.x's web shows the model's).
        let body=a["body"].to_string().replace("Max fee percentage can't be blank and Max fee percentage is not a number","max_fee_percentage is required for threshold_type fee_percentage.")
            .replace("Max fee percentage can&#39;t be blank and Max fee percentage is not a number","max_fee_percentage is required for threshold_type fee_percentage.");
        a["body"]=serde_json::from_str(&body).unwrap();
    }
    if name=="rules_tile_combined_invalid_start" {
        // D-RULE-ONE-MATRIX: a refused write writes nothing (2.x saves the invalid max_fee_percentage while refusing).
        let mut v2=a["raw_rows"].clone();
        let settings:Value=serde_json::from_str(v2["rules"][0]["settings"].as_str().unwrap_or("null")).unwrap_or(Value::Null);
        if settings["max_fee_percentage"]!="-1" { return Err(format!("{name}: the recorded 2.x write changed")) }
        let body=a["body"].to_string().replace("Max fee percentage must be greater than 0","max_fee_percentage must be a number greater than 0 and at most 100.");
        a["body"]=serde_json::from_str(&body).unwrap();
        v2["rules"][0]["settings"]=json!(json!({"withdrawal_percentage":"100","threshold_type":"fee_percentage","max_fee_percentage":"1"}).to_string());
        if v2!=b["raw_rows"] { return Err(format!("D-RULE-ONE-MATRIX: {name} must leave the rule as it was")) }
        a["raw_rows"]=b["raw_rows"].clone();
    }
    Ok(())
}

/// W2 changes only the explicitly named writes; assert their entire response against 2.x twins.
fn rules_service_differences(name: &str, step: &Value, a: &mut Value, b: &Value) -> Result<(),String> {
    let refuse_update=name=="rules_tile_settings_scheduled";
    let stop=name=="rules_tile_combined_invalid_stop";
    if step["method"]=="PATCH" && (refuse_update||stop) {
        let vectors:Value=serde_json::from_str(include_str!("fixtures/withdrawal_vectors.json")).unwrap();
        let twin_case=if stop {"tile_stop_scheduled"} else {"tile_address_not_listed"};
        let twin=vectors["pages"].as_array().unwrap().iter().find(|v|v["case"]==twin_case).unwrap();
        let mut expected=twin["body"].as_str().unwrap().to_string();
        if !stop {
            let reason="Stop the withdrawal rule before updating it.";
            expected=expected.replace("That address is not on the exchange&#39;s withdrawal allowlist",reason)
                .replace("That address is not on the exchange's withdrawal allowlist",reason);
        }
        if b["body"]!=json!(html::normalize(&expected)) || b["status"]!=if stop {200} else {422}
            || b["headers"]["content-type"]!="text/vnd.turbo-stream.html; charset=utf-8" || b.get("venue_requests").is_some() {
            return Err(format!("D-RULE-ONE-MATRIX: {name} must match its complete 2.x stream twin without venue reads"));
        }
        let settings=json!({"withdrawal_percentage":"100","threshold_type":"fee_percentage","max_fee_percentage":"1"});
        let expected_row=json!({"rules":[{"id":1,"user_id":1,"type":"Rules::Withdrawal",
            "status":if stop {2} else {1},
            "exchange_id":1,"asset_id":1,"settings":settings.to_string()}],"rule_logs":[]});
        let mut actual=b["raw_rows"].clone();
        let actual_settings:Value=serde_json::from_str(actual["rules"][0]["settings"].as_str().unwrap()).unwrap();
        if actual_settings!=settings {return Err(format!("D-RULE-ONE-MATRIX: {name} wrote settings"));}
        actual["rules"][0]["settings"]=json!(settings.to_string());
        if actual!=expected_row {return Err(format!("D-RULE-ONE-MATRIX: {name} changed rows beyond its status"));}
        a["raw_rows"]=b["raw_rows"].clone();
        a["status"]=json!(if stop {200} else {422});
        a["body"]=json!(html::normalize(&expected));
        a.as_object_mut().unwrap().remove("venue_requests");
    }
    if name=="rules_wizard_duplicate" && step["method"]=="POST" && step["path"]=="/rules/withdrawals/confirm_settings" {
        let expected=json!([{"method":"POST","host":"api.gemini.com","path":"/v1/approvedAddresses/account/bitcoin","params":[]}]);
        if a["venue_requests"]!=expected || b.get("venue_requests").is_some() {return Err("D-RULE-ONE-MATRIX: duplicate refuses before listing".into())}
        a.as_object_mut().unwrap().remove("venue_requests");
    }
    if name=="rules_tile_settings_stopped" && step["method"]=="PATCH" {
        let request=json!({"method":"POST","host":"api.gemini.com","path":"/v1/approvedAddresses/account/bitcoin","params":[]});
        if a["venue_requests"]!=json!([request]) || b["venue_requests"]!=json!([request,request]) {
            return Err("D-RULE-ONE-MATRIX: service rechecks the destination before the tile's display read".into());
        }
        a["venue_requests"]=b["venue_requests"].clone();
    }
    if matches!(name,"rules_wizard_gemini"|"rules_wizard_revive"|"rules_tile_settings_stopped")
        && a["raw_rows"]["rules"].as_array().is_some_and(|r| !r.is_empty())
        && (step["path"]=="/rules" || step["method"]=="PATCH" || step["path"]=="/rules/withdrawals/confirm_settings") {
        let mut expected:Value=serde_json::from_str(a["raw_rows"]["rules"][0]["settings"].as_str().unwrap()).unwrap();
        if name=="rules_tile_settings_stopped" {expected["network"]=json!("bitcoin");}
        else if name=="rules_wizard_gemini" {expected["max_fee_percentage"]=json!("0.5");}
        else {
            expected["threshold_type"]=json!("fee_percentage");
            expected["max_fee_percentage"]=json!("0.5");
            expected["min_amount"]=json!("0.1");
        }
        let mut actual:Value=serde_json::from_str(b["raw_rows"]["rules"][0]["settings"].as_str().unwrap()).unwrap();
        expected.as_object_mut().unwrap().retain(|_,v|!v.is_null());
        actual.as_object_mut().unwrap().retain(|_,v|!v.is_null());
        if expected!=actual {return Err(format!("D-RULE-ONE-MATRIX: {name} defaults differ: {expected} / {actual}"));}
        a["raw_rows"]["rules"][0]["settings"]=b["raw_rows"]["rules"][0]["settings"].clone();
    }
    if name=="rules_wizard_revive" && step["method"]=="GET" && step["path"]=="/rules" {
        // A revived rule now has a valid 0.5% threshold, so its existing 2.x fee hint is visible.
        let lines=b["body"].as_array().unwrap();
        let at=lines.iter().position(|line|line.as_str().is_some_and(|s|s.trim()=="<div class=\"small-info\">"))
            .ok_or("D-RULE-ONE-MATRIX: revived threshold has no fee hint")?;
        let end=subtree_end(lines,at);
        let expected=html::normalize("<div class=\"small-info\">\nThe current fee is 0.0001 BTC, so the withdrawal will be triggered at <b>0.02 BTC</b>.\n</div>");
        let actual=lines[at..end].iter().map(|v|v.as_str().unwrap().trim_start()).collect::<Vec<_>>();
        let expected:Vec<Value>=expected.into_iter().map(Value::String).collect();
        let expected_at=expected.iter().position(|v|v.as_str().unwrap().trim()=="<div class=\"small-info\">").unwrap();
        let expected_end=subtree_end(&expected,expected_at);
        let expected=expected[expected_at..expected_end].iter().map(|v|v.as_str().unwrap().trim_start()).collect::<Vec<_>>();
        if actual!=expected || !is_space(&lines[end]) {
            return Err(format!("D-RULE-ONE-MATRIX: revived fee hint must state exactly the validated 0.5% threshold: {actual:?} / {expected:?}"));
        }
        a["body"].as_array_mut().unwrap().splice(at..at,lines[at..=end].iter().cloned());
    }

    Ok(())
}

fn rules_differences(name: &str, scenario: &Value, v2: &mut Value, rust: &mut Value) -> Result<(), String> {
    if !name.starts_with("rules_") { return Ok(()) }
    for ((a,b),step) in v2["responses"].as_array_mut().unwrap().iter_mut()
        .zip(rust["responses"].as_array_mut().unwrap()).zip(scenario["steps"].as_array().unwrap()) {
        rules_service_differences(name, step, a, b)?;
        rules_start_differences(name, step, a, b)?;
        rules_listed_entry_picker(&mut a["body"], &b["body"])?;
        // D-RULE-BINANCE-US-UNSUPPORTED (the picker offers no Binance US) is checked by wizard_sheet::sheet_flows, which compares
        // the sheet's venues with 2.x's before the step's body is set aside (D-RULES-SHEET).
        if name=="rules_tile_address_listed" && step["method"]=="PATCH" {
            let old=&a["raw_rows"]["rules"][0]["settings"];
            let mut expected:Value=serde_json::from_str(old.as_str().unwrap()).unwrap();
            expected["network"]=json!("bitcoin");
            let actual:Value=serde_json::from_str(b["raw_rows"]["rules"][0]["settings"].as_str().unwrap()).unwrap();
            if expected!=actual {return Err("D-RULE-LISTED-ENTRY must persist exactly Gemini's listed network".into())}
            a["raw_rows"]["rules"][0]["settings"]=b["raw_rows"]["rules"][0]["settings"].clone();
        }
        if name=="rules_destroy_scheduled" && step["method"]=="DELETE" {
            if a["status"]!=200 || b["status"]!=422 || a["raw_rows"]["rules"][0]["status"]!=3 || b["raw_rows"]["rules"][0]["status"]!=1 {
                return Err("D-RULE-TILE-DELETE-CREATED: scheduled DELETE must refuse without changing status".into());
            }
            let vectors:Value=serde_json::from_str(include_str!("fixtures/withdrawal_vectors.json")).unwrap();
            let twin=vectors["pages"].as_array().unwrap().iter().find(|v|v["case"]=="tile_address_not_listed").unwrap();
            let expected=twin["body"].as_str().unwrap().replace("That address is not on the exchange&#39;s withdrawal allowlist","Stop the withdrawal rule before deleting it.")
                .replace("That address is not on the exchange's withdrawal allowlist","Stop the withdrawal rule before deleting it.");
            if b["body"]!=json!(html::normalize(&expected)){return Err("D-RULE-TILE-DELETE-CREATED: refusal is not the 2.x error-and-refresh twin".into())}
            if b["headers"]["content-type"]!="text/vnd.turbo-stream.html; charset=utf-8"{return Err("DELETE refusal must be a Turbo stream".into())}
            a["raw_rows"]["rules"][0]["status"]=json!(1);
            a["status"]=json!(422);
            a["body"]=b["body"].clone();
            // Both are controller streams; the refusal sets the same headers as the successful refresh.
        }
        if name=="rules_post_withdrawals" && step["path"]=="/rules/withdrawals" && step["method"]=="POST" {
            if a["status"]!=404 || b["status"]!=404 {return Err("D-RULE-POST-404: POST must remain unrouted".into())}
            let public=deltabadger::web::assets::find("/404.html").unwrap();
            if b["body"]!=json!(html::normalize(std::str::from_utf8(public.body).unwrap())) {return Err("D-RULE-POST-404: expected public 404 page".into())}
            // 2.x test mode draws its diagnostic page before a controller; Rust draws public/404.html.
            a["body"]=b["body"].clone();
            a["headers"]=b["headers"].clone();
        }
    }
    Ok(())
}

/// The resolution flows need no venue reads (no rows exist). Replay them in-process too, so the
/// core page/CSRF/redirect contract remains runnable where the sandbox forbids listening sockets.
#[tokio::test]
async fn rebalance_resolution_pages_match_v2_without_a_listener() {
    let (recording,_scratch,dirs)=recorded_grid("rebalance_resolution_");
    if dirs.is_empty() {return} // PAGES can select another part of the inventory.
    assert_eq!(dirs.len(),1+1,"clear and owed-buy resolution flows");
    for dir in dirs {
        let name=dir.file_name().unwrap().to_os_string();
        let dir=_scratch.path().join(&name);
        let scenario=scenario(&dir);
        let recorded:Value=serde_json::from_slice(&std::fs::read(recording.path.join("expected").join(&name).join("expected.json")).unwrap()).unwrap();
        let app=web::app_in(&dir,scenario["secret_key_base"].as_str().unwrap(),None,
            &scenario["env"].as_object().cloned().unwrap_or_default(),TestClock::at(scenario["at"].as_str().unwrap()));
        let mut browser=web::Browser::default();
        for (step,v2) in scenario["steps"].as_array().unwrap().iter().zip(recorded["responses"].as_array().unwrap()) {
            let path=step["path"].as_str().unwrap();
            let token=browser.page.as_deref().and_then(|page| {
                let doc=scraper::Html::parse_document(page);
                doc.select(&scraper::Selector::parse("input[name=halt_token]").unwrap()).next().and_then(|e|e.value().attr("value")).map(str::to_string)
            });
            let mut form:Vec<(&str,&str)>=step["form"].as_object().into_iter().flatten().map(|(k,v)|(k.as_str(),v.as_str().unwrap())).collect();
            if path.ends_with("rebalance_resolutions") {form.push(("halt_token",token.as_deref().expect("Resume carries the halt token")));}
            let csrf=match step["csrf"].as_str() {Some("header")=>Csrf::Header,Some("form")=>Csrf::Form,_=>Csrf::None};
            let answer=browser.send(&app,step["method"].as_str().unwrap(),path,(!form.is_empty()).then_some(form.as_slice()),csrf,&[]).await;
            assert_eq!(answer.status as u64,v2["status"].as_u64().unwrap(),"{name:?}: {path}: {}",answer.body);
            if let Some(location)=answer.header("location") {assert_eq!(html::location(location),html::location(v2["headers"]["location"].as_str().unwrap()),"{name:?}: redirect");}
            if path.starts_with("/bots/") && step["method"]=="GET" {
                let c=rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
                let body=html::without_rebalance_attestation(&answer.body,&c);
                let mut ours=json!(html::normalize(&body));
                // The existing D-SPLIT-BOT-MENU applies to these basket pages too.
                let bot=deltabadger::engine::model::load_bot(&c,1).unwrap();
                assert_eq!(without_split_item(&mut ours),usize::from(bot.transient["rebalance_pending"].is_null()),"{name:?}: Split is offered after the pending swap clears");
                assert_eq!(without_selling_targets(&mut ours),2,"{name:?}: D-LIQUIDATION-ONE-LINE");
                let ours=ours.as_array().unwrap().iter().map(|line|line.as_str().unwrap().to_string()).collect::<Vec<_>>();
                if let Some(diff)=html::first_difference(&html::normalize(&controls_in_widget(v2["body"].as_str().unwrap())),&ours) {panic!("{name:?}: {path}: {diff}")}
            }
        }
        let c=rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
        let bot=deltabadger::engine::model::load_bot(&c,1).unwrap();
        let mut transient=bot.transient;
        assert!(uuid::Uuid::parse_str(transient.as_object_mut().unwrap().remove("rust_rebalance_resolution").unwrap().as_str().unwrap()).is_ok());
        let expected:Value=serde_json::from_str(recorded["bots"][0]["transient_data"].as_str().unwrap()).unwrap();
        assert_eq!(transient,expected,"{name:?}: 2.x's resulting ledger");
        let count:i64=c.query_row("SELECT count(*) FROM bot_activity_logs WHERE event='rebalance_manually_resolved' AND json_extract(details,'$.user_id')=1",[],|r|r.get(0)).unwrap();
        assert_eq!(count,1);
        let route="/bots/1/rebalance_resolutions";
        c.execute("UPDATE bots SET transient_data=json_set(transient_data,'$.rebalance_pending',json('{\"phase\":\"ambiguous\"}')) WHERE id=1",[]).unwrap();
        let halted=deltabadger::engine::model::load_bot(&c,1).unwrap();
        let token=deltabadger::engine::rebalance::resolution_token(&halted);
        let forged=browser.send(&app,"POST",route,Some(&[("halt_token",&token)]),Csrf::None,&[]).await;
        assert_eq!(forged.status,302,"2.x's unverified-request handler redirects");
        assert_eq!(forged.header("location"),Some("/"));
        assert_eq!(deltabadger::engine::model::load_bot(&c,1).unwrap().transient,halted.transient,"a valid halt confirmation without CSRF cannot resolve it");
        browser.get(&app,"/bots/1").await;
        c.execute("UPDATE bots SET settings=json_set(settings,'$.future_limited',1) WHERE id=1",[]).unwrap();
        let refused=browser.send(&app,"POST",route,Some(&[("halt_token",&token)]),Csrf::Header,&[]).await;
        assert_eq!(refused.status,422,"a current attestation cannot bypass another eligibility blocker: {}",refused.body);
        assert!(refused.body.contains("future_limited"));
        assert_eq!(deltabadger::engine::model::load_bot(&c,1).unwrap().transient,halted.transient,"a refused resolution rolls back its state and generation");
        c.execute("UPDATE bots SET settings=json_remove(settings,'$.future_limited') WHERE id=1",[]).unwrap();
        c.execute("INSERT INTO users(id,email,created_at,updated_at) VALUES(9999,'foreign@example.com','2026-01-01','2026-01-01')",[]).unwrap();
        c.execute("UPDATE bots SET user_id=9999 WHERE id=1",[]).unwrap();
        let foreign=browser.send(&app,"POST",route,Some(&[("halt_token","stale")]),Csrf::Header,&[]).await;
        assert_eq!(foreign.status,404,"an owner's session cannot resolve another owner's bot");
        assert_eq!(c.query_row("SELECT count(*) FROM bot_activity_logs WHERE event='rebalance_manually_resolved'",[],|r|r.get::<_,i64>(0)).unwrap(),1);
    }
}

// D-INDEX-IN-ASSETS (PLAN-index-in-wizard): this crate's own walks of the index wizard, now picked on the DCA wizard's Assets
// step, on the installs 2.x's retired index scenarios were recorded on (RETIRED_INDEX_WIZARD): Alpaca, Interactive Brokers,
// Kraken and Binance; the indices Nasdaq 100 (data-api, naming no venue), Top Coins and Layer 1 (Binance only); the platform's
// market data, except on `wizard_index_unconfigured`.
mod index_in_wizard {
    use super::*;

    pub const ASSETS: &str = "/bots/dca_single_assets/pick_buyable_asset/new";
    /// D-INDEX-JOINS-BASKET: a pick stays on the Assets step; its Next is the way on.
    pub const ADVANCE: &str = "/bots/dca_single_assets/pick_buyable_asset/advance";
    const TURBO: &str = "text/vnd.turbo-stream.html, text/html, application/xhtml+xml";

    pub fn get(path: &str, frame: &str) -> Value {
        json!({"method": "GET", "path": path, "headers": if frame.is_empty() { json!({}) } else { json!({"Turbo-Frame": frame}) }, "session": ["bot_config"], "raw": true})
    }
    pub fn post(path: &str, form: Value) -> Value {
        json!({"method": "POST", "path": path, "form": form, "csrf": "both", "headers": {"Accept": TURBO, "Origin": "http://localhost:3000", "Referer": "http://localhost:3000/bots"},
               "session": ["bot_config"], "raw": true})
    }
    /// `name`'s recorded install as the grid built it (before 2.x's requests), started as `serve` starts it, walked by its sign-in
    /// and then `steps`: this crate's answers, the sign-in's two left out.
    pub async fn walk(name: &str, steps: Vec<Value>) -> (tempfile::TempDir, Vec<Value>) {
        let shard = page_inventory()["shards"].as_array().unwrap().iter().position(|s| s.as_array().unwrap().iter().any(|n| n == name)).expect("a recorded scenario");
        let recording = grid_recording(&format!("shard-{shard}"));
        let dir = tempfile::tempdir().unwrap();
        common::copy_tree(&recording.path.join("input").join(name), dir.path());
        deltabadger::store::test_support::migrate(&rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap()).unwrap();
        let mut scenario = scenario(dir.path());
        let sign_in: Vec<Value> = scenario["steps"].as_array().unwrap()[..2].to_vec();
        assert!(sign_in[1]["path"] == "/login" && sign_in[1]["method"] == "POST", "{name} signs in first");
        scenario["steps"] = json!([sign_in, steps].concat());
        // These walks start on a provider whose index catalogue has synced (D-INDEX-SYNC-FIRST).
        scenario["catalogue_synced"] = json!(true);
        std::fs::write(dir.path().join("scenario.json"), scenario.to_string()).unwrap();
        let answers = run(dir.path()).await["responses"].as_array().unwrap()[2..].to_vec();
        (dir, answers)
    }
    pub fn raw(answer: &Value) -> String { answer["raw"].as_str().unwrap_or_default().to_string() }
    pub fn location(answer: &Value) -> String { answer["headers"]["location"].as_str().unwrap_or_default().to_string() }
    pub fn select(s: &str) -> scraper::Selector { scraper::Selector::parse(s).unwrap() }
    /// The answer's status and where it sends the browser: a 302's Location, a stream's redirect, else nothing.
    pub fn went(answer: &Value) -> (u64, String) {
        let to = location(answer);
        let streamed = scraper::Html::parse_fragment(&raw(answer)).select(&select("turbo-stream[action=redirect]")).next().and_then(|s| s.value().attr("target").map(str::to_string));
        (answer["status"].as_u64().unwrap(), if to.is_empty() { streamed.unwrap_or_default() } else { to })
    }
    /// Each track item: "text:state" and what it does ("plain", "GET url" or "POST url field=value…"), as tests/settings.rs reads it.
    pub fn track(answer: &Value) -> Vec<String> {
        let page = scraper::Html::parse_document(&raw(answer));
        assert_eq!(page.select(&select("ol.sheet__track")).count(), 1, "one track: {}", raw(answer));
        page.select(&select("ol.sheet__track > li")).map(|step| {
            let class = step.value().attr("class").unwrap();
            let state = if class.contains("sheet__step--done") { "done" } else if class.contains("sheet__step--current") { "current" } else { "upcoming" };
            let shown = step.text().map(str::trim).filter(|t| !t.is_empty()).collect::<Vec<_>>().join(" ");
            let action = if let Some(a) = step.select(&select("a")).next() {
                assert_eq!(a.value().attr("data-wizard-dir"), Some("back"), "a track link goes back");
                format!("GET {}", a.value().attr("href").unwrap())
            } else if let Some(f) = step.select(&select("form")).next() {
                let fields: Vec<String> = f.select(&select("input[type=hidden]")).filter(|i| i.value().attr("name") != Some("authenticity_token"))
                    .map(|i| format!("{}={}", i.value().attr("name").unwrap(), i.value().attr("value").unwrap())).collect();
                format!("POST {} {}", f.value().attr("action").unwrap(), fields.join(",")).trim_end().to_string()
            } else { "plain".to_string() };
            format!("{shown}:{state} {action}")
        }).collect()
    }
    /// The step inside the sheet, the way every DCA step is drawn.
    pub fn in_sheet(answer: &Value) {
        let page = scraper::Html::parse_document(&raw(answer));
        assert!(page.select(&select("div.sheet turbo-frame.sheet__frame#modal_content div.sheet__pane")).next().is_some(), "the sheet: {}", raw(answer));
        assert!(!raw(answer).contains("dialogview") && !raw(answer).contains("conversational") && !raw(answer).contains("process-progress"), "no full-page dialog, sentence or progress bar");
    }
    /// The Asset / Index switch: each option's (label, href, frame, aria-current).
    pub fn switch(answer: &Value) -> Vec<(String, String, String, Option<String>)> {
        let page = scraper::Html::parse_document(&raw(answer));
        let controls: Vec<_> = page.select(&select(".wizard-search .segmented")).collect();
        assert_eq!(controls.len(), 1, "one switch: {}", raw(answer));
        assert!(controls[0].value().attr("data-segmented-frame").is_none(), "no page history");
        controls[0].select(&select("a.segmented__option")).map(|a| (a.text().collect::<String>().trim().to_string(), a.value().attr("href").unwrap().to_string(),
            a.value().attr("data-turbo-frame").unwrap_or_default().to_string(), a.value().attr("aria-current").map(str::to_string))).collect()
    }
    pub fn switch_of(prefix: &str, index_shown: bool) -> Vec<(String, String, String, Option<String>)> {
        let current = |on: bool| on.then(|| "page".to_string());
        vec![("Asset".into(), format!("{prefix}{ASSETS}?kind=asset"), "modal_content".into(), current(!index_shown)),
             ("Index".into(), format!("{prefix}{ASSETS}?kind=index"), "modal_content".into(), current(index_shown))]
    }
    /// The Index view's rows: each one's index (its category id, the form's `index_type` value), in order.
    pub fn index_rows(answer: &Value) -> Vec<(String, String)> {
        let page = scraper::Html::parse_document(&raw(answer));
        page.select(&select("form[action$='/bots/dca_indexes/pick_index'] button.index-row")).map(|b| {
            (b.value().attr("data-index-category-id").unwrap().to_string(), b.value().attr("value").unwrap().to_string())
        }).collect()
    }
    pub fn rows_of(ids: &[&str]) -> Vec<(String, String)> {
        ids.iter().map(|id| (id.to_string(), if *id == "top-coins" { "top" } else { "category" }.to_string())).collect()
    }
    pub fn config(answer: &Value) -> Value { answer["session"]["bot_config"].clone() }
    pub fn bot_row(dir: &Path) -> (Value, i64) {
        let exchange = rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap().query_row("SELECT exchange_id FROM bots WHERE id = 1", [], |r| r.get(0)).unwrap();
        (rows(dir, "bots", &BOT_COLUMNS), exchange)
    }
    /// What 2.x created at the end of `name`: its bots rows, and the exchange its bot is on.
    pub fn recorded_bot(name: &str, exchange: i64) -> (Value, i64) {
        let shard = page_inventory()["shards"].as_array().unwrap().iter().position(|s| s.as_array().unwrap().iter().any(|n| n == name)).unwrap();
        let expected: Value = serde_json::from_str(&std::fs::read_to_string(grid_recording(&format!("shard-{shard}")).path.join("expected").join(name).join("expected.json")).unwrap()).unwrap();
        (expected["bots"].clone(), exchange)
    }
}
use index_in_wizard::{get, post, walk, went, track, switch, switch_of, index_rows, rows_of, config, in_sheet, raw, select, ADVANCE, ASSETS};

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_the_chooser_is_skipped_and_the_switch_shows_one_list_at_a_time() {
    // The owner has no advanced bots: New bot lands in the wizard. Asset first, the Index view, back to assets, a search, its next page.
    let (_dir, answers) = walk("wizard_index_kraken_key", vec![
        get("/bots/new", "modal"),                                                   // 0
        get("/bots/dca_single_assets/pick_exchange/new", "modal"),                   // 1
        post("/bots/dca_single_assets/order", json!({"flow": "asset_first"})),       // 2
        get(ASSETS, "modal_content"),                                                // 3 the Asset view
        get(&format!("{ASSETS}?kind=index"), "modal_content"),                       // 4 the Index view
        get(ASSETS, "modal_content"),                                                // 5 no index in the session: assets
        get(&format!("{ASSETS}?kind=asset&query="), "asset-picker"),                 // 6 a search from the Asset view
        get("/de/bots/new", "modal"),                                                // 7
        get("/de/bots/dca_single_assets/pick_exchange/new", "modal"),                // 8
        post("/de/bots/dca_single_assets/order", json!({"flow": "asset_first"})),    // 9
        get(&format!("/de{ASSETS}?kind=index"), "modal_content"),                    // 10
    ]).await;
    assert_eq!(went(&answers[0]), (302, "/bots/dca_single_assets/pick_exchange/new".into()), "D-CHOOSER-SKIPPED");
    assert_eq!(config(&answers[0]), json!({}), "the wizard begun as the chooser begins it");
    assert_eq!(went(&answers[2]), (302, ASSETS.into()));
    in_sheet(&answers[3]);
    assert_eq!(switch(&answers[3]), switch_of("", false));
    let asset_view = scraper::Html::parse_document(&raw(&answers[3]));
    assert!(asset_view.select(&select(".wizard-search form[data-turbo-frame=asset-picker] input[type=hidden][name=kind][value=asset]")).next().is_some(), "the search keeps the Asset view");
    assert!(index_rows(&answers[3]).is_empty());
    // The Index view: the same step, no basket and no Next, every index (asset first, nothing chosen: no venue narrows it).
    in_sheet(&answers[4]);
    assert_eq!(switch(&answers[4]), switch_of("", true));
    assert_eq!(index_rows(&answers[4]), rows_of(&["nasdaq-100", "top-coins", "layer-1"]));
    assert!(!raw(&answers[4]).contains("sheet__next"), "nothing chosen: no Next");
    assert_eq!(config(&answers[4]), config(&answers[3]), "a GET of the step writes nothing");
    // Each row: the name, the members' stack, the description under them (its whole text in `title`), or the name alone.
    let page = scraper::Html::parse_document(&raw(&answers[4]));
    let row = |id: &str| page.select(&select(&format!("button.index-row[data-index-category-id='{id}']"))).next().unwrap();
    let top = row("top-coins");
    assert_eq!(top.select(&select(".index-row__name")).next().unwrap().text().collect::<String>().trim(), "Top Coins");
    assert!(top.select(&select(".ticker-group .ticker")).count() >= 1, "the members' stack");
    let described = top.select(&select(".index-row__description")).next().expect("the description under the name");
    assert_eq!(described.value().attr("title"), Some("The largest coins by market cap."));
    assert!(row("nasdaq-100").select(&select(".index-row__description")).next().is_none(), "no description: the first line alone");
    assert!(page.select(&select("[data-controller~=index-filter] input[data-index-filter-target=input]")).next().is_some(), "filtered in the page");
    // Back on assets: the search answers the asset-picker frame and its next page keeps the Asset view.
    assert_eq!(switch(&answers[5]), switch_of("", false));
    let found = scraper::Html::parse_document(&raw(&answers[6]));
    assert!(found.select(&select("turbo-frame#asset-picker button[name='bots_dca_single_asset[base_asset_id]']")).next().is_some(), "assets, in the asset-picker frame");
    assert!(index_rows(&answers[6]).is_empty());
    let next = found.select(&select("turbo-frame[loading=lazy]")).next().expect("a next page").value().attr("src").unwrap().to_string();
    assert!(next.contains("kind=asset") && next.contains("offset=20"), "{next}");
    // In German the links keep the locale (the page under the sheet may be /de/bots or a bot's).
    assert_eq!(went(&answers[7]), (302, "/de/bots/dca_single_assets/pick_exchange/new".into()));
    assert_eq!(switch(&answers[10]).iter().map(|o| o.1.clone()).collect::<Vec<_>>(), [format!("/de{ASSETS}?kind=asset"), format!("/de{ASSETS}?kind=index")]);
}

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_advanced_bots_keep_the_chooser_without_its_index_tile() {
    let mut chooser = get("/bots/new", "modal");
    chooser["before"] = json!("advanced_bots");
    let (_dir, answers) = walk("wizard_index_kraken_key", vec![chooser, post("/bots/dca_indexes", json!({}))]).await;
    assert_eq!(answers[0]["status"], 200);
    let page = scraper::Html::parse_document(&raw(&answers[0]));
    let tiles: Vec<String> = page.select(&select("a.itile")).map(|a| a.value().attr("href").unwrap().to_string()).collect();
    assert_eq!(tiles, ["/bots/dca_single_assets/pick_exchange/new", "/bots/signals/pick_buyable_asset/new"], "Portfolio and Signal");
    // A stale create still restarts the wizard (D-LEGACY-STALE-CREATE), whose start is the chooser here.
    assert_eq!(went(&answers[1]).1, "/bots/new");
}

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_old_urls_and_index_steps_without_an_index_go_to_the_index_view() {
    let index_view = format!("{ASSETS}?kind=index");
    let (_dir, answers) = walk("wizard_index_kraken_key", vec![
        get("/bots/new", "modal"),                                                   // 0 exchange first, nothing chosen
        get("/bots/dca_indexes/setup_coingecko/new", "modal_content"),               // 1
        get("/bots/dca_indexes/pick_index/new", "modal_content"),                    // 2
        get("/bots/dca_indexes/pick_exchange/new", "modal_content"),                 // 3 no index chosen
        get("/bots/dca_indexes/add_api_key/new", "modal_content"),                   // 4
        get("/bots/dca_indexes/pick_spendable_asset/new", "modal_content"),          // 5
        get(&index_view, "modal_content"),                                           // 6 exchange first, no venue: its step
        get("/bots/dca_single_assets/pick_exchange/new", "modal_content"),           // 7
        post("/bots/dca_single_assets/pick_exchange", json!({"bots_dca_single_asset[exchange_id]": "3"})), // 8 Kraken, no key yet
        get(&index_view, "modal_content"),                                           // 9 a venue, no key: the key step
        get("/de/bots/dca_indexes/pick_index/new", "modal_content"),                 // 10
    ]).await;
    for at in [1, 2, 3, 4, 5] { assert_eq!(went(&answers[at]), (302, index_view.clone()), "step {at}"); }
    assert_eq!(went(&answers[6]), (302, "/bots/dca_single_assets/pick_exchange/new".into()), "the earlier step first, kind dropped");
    assert_eq!(went(&answers[8]), (302, "/bots/dca_single_assets/add_api_key/new".into()));
    assert_eq!(went(&answers[9]), (302, "/bots/dca_single_assets/add_api_key/new".into()));
    assert_eq!(went(&answers[10]), (302, format!("/de{index_view}")));
}

/// Picks `index` on the Index view and walks to the created bot in either order on `name`'s install; the key steps submit `key`
/// when the venue has none yet (else they pass on). Returns the install and the answers.
async fn index_bot(name: &str, asset_first: bool, exchange: &str, index: Value, key: Option<Value>, quote: &str) -> (tempfile::TempDir, Vec<Value>) {
    walk(name, index_bot_steps(asset_first, exchange, index, key, quote)).await
}

fn index_bot_steps(asset_first: bool, exchange: &str, index: Value, key: Option<Value>, quote: &str) -> Vec<Value> {
    let mut steps = vec![get("/bots/new", "modal"), get("/bots/dca_single_assets/pick_exchange/new", "modal")];
    let key_step = |namespace: &str| -> Vec<Value> {
        match &key { Some(form) => vec![get(&format!("/bots/{namespace}/add_api_key/new"), "modal_content"), post(&format!("/bots/{namespace}/add_api_key"), form.clone())],
                     None => vec![get(&format!("/bots/{namespace}/add_api_key/new"), "modal_content")] }
    };
    if asset_first {
        steps.extend([post("/bots/dca_single_assets/order", json!({"flow": "asset_first"})), get(&format!("{ASSETS}?kind=index"), "modal_content"),
                      post("/bots/dca_indexes/pick_index", index), post(ADVANCE, json!({})), get("/bots/dca_indexes/add_api_key/new", "modal_content"),
                      get("/bots/dca_indexes/pick_exchange/new", "modal_content"), post("/bots/dca_indexes/pick_exchange", json!({"bots_dca_index[exchange_id]": exchange}))]);
        steps.extend(key_step("dca_indexes"));
    } else {
        steps.push(post("/bots/dca_single_assets/pick_exchange", json!({"bots_dca_single_asset[exchange_id]": exchange})));
        steps.extend(key_step("dca_single_assets"));
        steps.extend([get(&format!("{ASSETS}?kind=index"), "modal_content"), post("/bots/dca_indexes/pick_index", index), post(ADVANCE, json!({})),
                      get("/bots/dca_indexes/add_api_key/new", "modal_content")]);
    }
    steps.extend([get("/bots/dca_indexes/pick_spendable_asset/new", "modal_content"), post("/bots/dca_indexes/pick_spendable_asset", json!({"bots_dca_index[quote_asset_id]": quote}))]);
    steps
}

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_both_orders_create_the_bots_v2_created() {
    let top = || json!({"index_type": "top", "index_category_id": "", "index_name": ""});
    let layer1 = || json!({"index_type": "category", "index_category_id": "layer-1", "index_name": "Layer 1 <L1>"});
    let kraken = || Some(json!({"api_key[key]": "kraken-correct", "api_key[secret]": "c2VjcmV0"}));
    let alpaca = || Some(json!({"api_key[key]": "PKTEST", "api_key[secret]": "c2VjcmV0", "api_key[passphrase]": "paper"}));
    for asset_first in [true, false] {
        for (name, exchange, index, key, quote) in [("wizard_index_kraken_key", "3", top(), kraken(), "18"), ("wizard_index_layer1_binance", "4", layer1(), None, "19"),
                                                    ("wizard_index_top_alpaca", "1", top(), alpaca(), "1")] {
            let picked = index["index_category_id"].as_str().filter(|id| !id.is_empty()).unwrap_or("top-coins").to_string();
            let mut steps = index_bot_steps(asset_first, exchange, index, key, quote);
            // D-ALPACA-IDENTITY-READ: the walk's Alpaca key post sends exactly its own account read (the wizard's slot is empty).
            if name == "wizard_index_top_alpaca" {
                for step in steps.iter_mut().filter(|s| s["method"] == "POST" && s["path"].as_str().is_some_and(|p| p.ends_with("/add_api_key"))) { step["alpaca_reads"] = json!(["posted"]); }
            }
            let view = steps.iter().position(|step| step["path"].as_str().unwrap().ends_with("?kind=index")).unwrap();
            let (dir, answers) = walk(name, steps).await;
            assert!(index_rows(&answers[view]).iter().any(|(id, _)| *id == picked), "{name}: the Index view offers {picked}: {}", raw(&answers[view]));
            // Every step drawn on the way, the index's own included, is the sheet.
            for answer in answers.iter().filter(|a| a["status"] == 200 && raw(a).contains("id=\"modal_content\"")) { in_sheet(answer); }
            let last = answers.last().unwrap();
            assert_eq!(went(last), (200, "/bots/1".into()), "{name} (asset first: {asset_first}): {:?}", answers.iter().map(went).collect::<Vec<_>>());
            assert_eq!(index_in_wizard::bot_row(dir.path()), index_in_wizard::recorded_bot(name, exchange.parse().unwrap()), "{name} (asset first: {asset_first})");
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_the_index_track_on_each_step_in_both_orders() {
    let top = json!({"index_type": "top", "index_category_id": "", "index_name": ""});
    let key = Some(json!({"api_key[key]": "kraken-correct", "api_key[secret]": "c2VjcmV0"}));
    let (assets, exchange) = (ASSETS.to_string(), "/bots/dca_indexes/pick_exchange/new");
    // Asset first: 0 bots/new, 1 exchange step, 2 order, 3 Index view, 4 pick, 5 Next, 6 key (no venue), 7 exchange step, 8 venue,
    // 9 key step, 10 key, 11 quote step, 12 create.
    let (_dir, answers) = index_bot("wizard_index_kraken_key", true, "3", top.clone(), key.clone(), "18").await;
    assert_eq!(went(&answers[4]), (302, format!("{ASSETS}?kind=index")), "D-INDEX-JOINS-BASKET: the pick stays on the step");
    assert_eq!(went(&answers[5]), (302, "/bots/dca_indexes/add_api_key/new".into()), "a lone index: Next goes on as the pick did");
    assert_eq!(went(&answers[6]), (302, exchange.into()), "no venue yet: the index exchange step");
    in_sheet(&answers[7]);
    assert_eq!(track(&answers[7]), [format!("BTC ETH SOL ADA AVAX …:done GET {assets}"), "Exchange:current plain".into(), "Currency:upcoming plain".into()]);
    let venues = scraper::Html::parse_document(&raw(&answers[7]));
    assert!(venues.select(&select(".sheet__search")).next().is_none(), "D-EXCHANGE-NO-SEARCH: no search on the exchange step");
    assert!(venues.select(&select("turbo-frame#exchange-picker section.exchange-group button.exchange-grid__item")).count() >= 2, "Brokers / Exchanges");
    in_sheet(&answers[9]);
    assert_eq!(track(&answers[9]), [format!("BTC ETH SOL ADA AVAX …:done GET {assets}"), "Kraken:current plain".into(), "Currency:upcoming plain".into()]);
    assert_eq!(went(&answers[10]), (200, "/bots/dca_indexes/pick_spendable_asset/new".into()), "a correct key: on to the quote, in the sheet");
    in_sheet(&answers[11]);
    assert_eq!(track(&answers[11]), [format!("BTC ETH SOL ADA AVAX …:done GET {assets}"), format!("Kraken:done GET {exchange}"), "Currency:current plain".into()]);
    let quote = scraper::Html::parse_document(&raw(&answers[11]));
    assert!(quote.select(&select(".sheet__search form[data-turbo-frame=asset-picker][action='/bots/dca_indexes/pick_spendable_asset/new']")).next().is_some(), "the quote's search box");
    assert!(quote.select(&select("turbo-frame#asset-picker button[name='bots_dca_index[quote_asset_id]'] .ticker-group")).next().is_some(), "the rows with their members");
    // Exchange first: 0 bots/new, 1 exchange step, 2 venue, 3 key step, 4 key, 5 Index view, 6 pick, 7 Next, 8 index key step
    // (correct), 9 quote.
    let (_dir, answers) = index_bot("wizard_index_kraken_key", false, "3", top, key, "18").await;
    assert_eq!(went(&answers[4]).1, ASSETS, "the DCA key step goes on to the assets");
    in_sheet(&answers[5]);
    assert_eq!(track(&answers[5]), ["Kraken:done POST /bots/dca_single_assets/pick_buyable_asset/advance to=exchange".to_string(), "Assets:current plain".into(), "Currency:upcoming plain".into()],
               "no index chosen yet: the DCA track");
    assert_eq!(index_rows(&answers[5]), rows_of(&["nasdaq-100", "top-coins"]), "narrowed to Kraken: Layer 1 is Binance's");
    assert_eq!(went(&answers[7]), (302, "/bots/dca_indexes/add_api_key/new".into()));
    assert_eq!(went(&answers[8]), (302, "/bots/dca_indexes/pick_spendable_asset/new".into()));
    assert_eq!(track(&answers[9]), [format!("Kraken:done GET {exchange}"), format!("BTC ETH SOL ADA AVAX …:done GET {assets}"), "Currency:current plain".into()]);
}

/// D-INDEX-SYNC-FIRST: before the provider's catalogue has synced, the Index view shows the provider's mark and "Syncing…"
/// (no search, no list) and refuses a pick; once synced, the list; an empty list says why, not "No results found".
#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_no_list_before_the_providers_catalogue_has_synced() {
    let before = |mut step: Value, what: &str| { step["before"] = json!(what); step };
    let index_view = format!("{ASSETS}?kind=index");
    let pick = |kind: &str, id: &str| post("/bots/dca_indexes/pick_index", json!({"index_type": kind, "index_category_id": id, "index_name": id}));
    let (_dir, answers) = walk("wizard_index_kraken_key", vec![
        get("/bots/new", "modal"),                                                   // 0
        get("/bots/dca_single_assets/pick_exchange/new", "modal"),                   // 1
        post("/bots/dca_single_assets/order", json!({"flow": "asset_first"})),       // 2
        before(get(&index_view, "modal_content"), "catalogue_unsynced"),             // 3 not synced
        pick("top", ""),                                                             // 4 refused
        before(get(&index_view, "modal_content"), "catalogue_synced"),               // 5 synced: the list
        before(get(&index_view, "modal_content"), "unrank_all"),                     // 6 nothing ranked
        before(pick("top", ""), "catalogue_synced"),                                 // 7
        pick("category", "layer-1"),                                                 // 8
        pick("category", "nasdaq-100"),                                              // 9 not followable beside them
        before(get(&index_view, "modal_content"), "drop_nasdaq_row"),                // 10 every index held
        before(get(&index_view, "modal_content"), "resync_running"),                 // 11 a resync: syncing
        before(get(&index_view, "modal_content"), "resync_done"),                    // 12 ended: the view again
        before(get(&index_view, "modal_content"), "resync_stale"),                   // 13 nothing live: the list
    ]).await;
    let page = |at: usize| scraper::Html::parse_document(&raw(&answers[at]));
    let text = |at: usize, css: &str| page(at).select(&select(css)).map(|e| e.text().collect::<String>()).collect::<Vec<_>>();
    assert_eq!(text(3, ".index-sync p").len(), 1, "one line under the provider's mark");
    assert!(page(3).select(&select(".index-sync .index-sync__mark svg")).next().is_some(), "the provider's mark");
    assert!(page(3).select(&select("input[data-index-filter-target=input]")).next().is_none(), "no search while syncing");
    assert!(index_rows(&answers[3]).is_empty() && text(3, "p.index-rows__empty").is_empty(), "no list, no empty line");
    assert_eq!(answers[4]["status"], 422, "a pick before the catalogue synced is refused");
    assert!(page(4).select(&select(".index-sync")).next().is_some(), "and the view still syncs");
    assert!(page(5).select(&select(".index-sync")).next().is_none());
    assert_eq!(index_rows(&answers[5]), rows_of(&["nasdaq-100", "top-coins", "layer-1"]));
    assert_eq!(text(6, "p.index-rows__empty"), [deltabadger::web::i18n::text("en", "bot.setup.index_sync.none", &[])], "synced, nothing ranked");
    for at in [7, 8] { assert_eq!(went(&answers[at]).0, 302, "{at}: {}", raw(&answers[at])); }
    assert_eq!(answers[9]["status"], 422, "Nasdaq 100's members trade where Top's and Layer 1's do not");
    assert!(index_rows(&answers[10]).is_empty());
    assert_eq!(text(10, "p.index-rows__empty"), [deltabadger::web::i18n::text("en", "bot.setup.index_sync.all_held", &[])], "every index held: says so");
    assert!(page(11).select(&select(".index-sync")).next().is_some(), "a resync of a synced catalogue syncs while its toast shows");
    assert!(page(12).select(&select(".index-sync")).next().is_none() && !text(12, "p.index-rows__empty").is_empty(), "and ends with it");
    assert!(page(13).select(&select(".index-sync")).next().is_none(), "a status no live run backs never hides the list");
}

/// On CoinGecko (crypto only) an admin's Index view leads to the Deltabadger API's card, for stock indexes; on the
/// Deltabadger API there is no such link.
#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_on_coingecko_the_index_view_leads_to_the_deltabadger_api() {
    let index_view = format!("{ASSETS}?kind=index");
    let mut on_coingecko = get(&index_view, "modal_content");
    on_coingecko["before"] = json!("to_coingecko");
    let (_dir, answers) = walk("wizard_index_kraken_key", vec![
        get("/bots/new", "modal"),                                                   // 0
        get("/bots/dca_single_assets/pick_exchange/new", "modal"),                   // 1
        post("/bots/dca_single_assets/order", json!({"flow": "asset_first"})),       // 2
        get(&index_view, "modal_content"),                                           // 3 the Deltabadger API: no link
        on_coingecko,                                                                // 4 CoinGecko: the link
        get(&format!("{index_view}&provider=deltabadger"), "modal_content"),         // 5 the card
    ]).await;
    let link = |at: usize| scraper::Html::parse_document(&raw(&answers[at])).select(&select("a.index-view__stocks")).next().map(|a| a.value().attr("href").unwrap().to_string());
    assert_eq!(link(3), None, "the Deltabadger API lists stock indexes already");
    assert!(!index_rows(&answers[3]).is_empty());
    assert_eq!(link(4).as_deref(), Some(format!("{index_view}&provider=deltabadger").as_str()));
    assert!(raw(&answers[4]).contains(&deltabadger::web::i18n::text("en", "bot.setup.market_data.stock_indexes", &[])));
    assert!(!index_rows(&answers[4]).is_empty(), "the list under the link");
    assert!(index_rows(&answers[5]).is_empty(), "the card stands in for the list");
    assert!(link(5).is_none());
    assert!(raw(&answers[5]).contains("index-view__connect"), "the Deltabadger API's card: {}", raw(&answers[5]));
}

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_a_revisit_lists_the_venues_indices_and_adds_to_the_selection() {
    let top = json!({"index_type": "top", "index_category_id": "", "index_name": ""});
    let layer1 = json!({"index_type": "category", "index_category_id": "layer-1", "index_name": "Layer 1 <L1>"});
    // Asset first to the quote step (answers[11]; its create not sent), then back to the Assets step.
    let mut steps = index_bot_steps(true, "3", top.clone(), Some(json!({"api_key[key]": "kraken-correct", "api_key[secret]": "c2VjcmV0"})), "18");
    steps.pop();
    steps.extend([
        get(ASSETS, "modal_content"),                                                // 12 the index chosen: the Index view
        post("/bots/dca_indexes/pick_index", layer1.clone()),                        // 13 not Kraken's
        post("/bots/dca_indexes/pick_index", json!({"index_type": "category", "index_category_id": "nope", "index_name": "x"})), // 14 forged
        post("/bots/dca_indexes/pick_index", top.clone()),                           // 15 the held index again
        get(&format!("{ASSETS}?kind=asset"), "modal_content"),                       // 16 the Asset view: Kraken's assets
        post("/bots/dca_single_assets/pick_buyable_asset", json!({"bots_dca_single_asset[base_asset_id]": "16"})), // 17 BTC beside the index
        get(&format!("{ASSETS}?kind=index"), "modal_content"),                       // 18
        post("/bots/dca_indexes/pick_index", top),                                   // 19 Top is still held
    ]);
    let (_dir, answers) = walk("wizard_index_kraken_key", steps).await;
    assert_eq!(switch(&answers[12]), switch_of("", true), "the session's index: the Index view");
    // Nasdaq 100 names no venue, but none of its members trades on Kraken: it cannot join Top there.
    assert!(index_rows(&answers[12]).is_empty(), "the held Top left out, Nasdaq 100 not followable beside it on Kraken");
    let empty: Vec<String> = scraper::Html::parse_document(&raw(&answers[12])).select(&select("p.index-rows__empty")).map(|e| e.text().collect()).collect();
    assert_eq!(empty, [deltabadger::web::i18n::t("en", "bot.setup.join.no_index_on", &[("exchange", deltabadger::web::i18n::Arg::Text("Kraken"))])]);
    assert_eq!(track(&answers[12]), ["BTC ETH SOL ADA AVAX …:current plain".to_string(), "Kraken:upcoming GET /bots/dca_indexes/pick_exchange/new".into(), "Currency:upcoming plain".into()]);
    for at in [13, 14, 15] {
        assert_eq!(answers[at]["status"], 422, "an index the list does not offer: {at}");
        assert!(raw(&answers[at]).contains(&deltabadger::web::i18n::text("en", "bot.dca_index.setup.pick_index.error", &[])), "{at}");
        assert_eq!(config(&answers[at]), config(&answers[12]), "nothing written: {at}");
    }
    // D-INDEX-JOINS-BASKET: the first asset after an index keeps the venue and the index, as one pick beside it.
    assert_eq!(switch(&answers[16]), switch_of("", false));
    assert_eq!(went(&answers[17]).0, 302);
    let basket = config(&answers[17]);
    assert_eq!(basket["exchange_id"], json!("3"), "the venue stays");
    assert_eq!(basket["settings"]["base_asset_ids"], json!([16]));
    assert_eq!(basket["settings"]["index_ids"], json!([2]), "Top's row, beside BTC");
    for key in ["index_type", "index_category_id", "index_name", "index_name_prefix", "allocation_flattening"] { assert!(basket["settings"].get(key).is_none(), "{key}: {basket}"); }
    assert_eq!(answers[19]["status"], 422, "Top is held: not offered again");
    assert_eq!(config(&answers[19]), basket);
}

// PLAN index-as-ingredient slice 6 (D-INDEX-JOINS-BASKET): an index joins the selection beside assets and other indexes; a
// mixed selection is saved as one grouped basket, through one eligibility check. Walked on the recorded installs.
mod joins {
    use super::*;
    pub const REMOVE: &str = "/bots/dca_single_assets/pick_buyable_asset/remove";
    pub fn begin() -> Vec<Value> {
        vec![get("/bots/new", "modal"), get("/bots/dca_single_assets/pick_exchange/new", "modal"), post("/bots/dca_single_assets/order", json!({"flow": "asset_first"}))]
    }
    pub fn asset(id: &str) -> Value { post("/bots/dca_single_assets/pick_buyable_asset", json!({"bots_dca_single_asset[base_asset_id]": id})) }
    pub fn top() -> Value { post("/bots/dca_indexes/pick_index", json!({"index_type": "top", "index_category_id": "", "index_name": ""})) }
    pub fn category(id: &str) -> Value { post("/bots/dca_indexes/pick_index", json!({"index_type": "category", "index_category_id": id, "index_name": id})) }
    pub fn next() -> Value { post(ADVANCE, json!({})) }
    pub fn drop_index(row: &str) -> Value { post(REMOVE, json!({"index_row": row})) }
    pub fn drop_asset(id: &str) -> Value { post(REMOVE, json!({"bots_dca_single_asset[base_asset_id]": id})) }
    pub fn venue(id: &str) -> Value { post("/bots/dca_multi_assets/pick_exchange", json!({"bots_dca_multi_asset[exchange_id]": id})) }
    pub fn kraken_key() -> Value { post("/bots/dca_multi_assets/add_api_key", json!({"api_key[key]": "kraken-correct", "api_key[secret]": "c2VjcmV0"})) }
    /// The quote form of the last page (or of walk answer `from`), as rendered: its URL carries the selection it was drawn for.
    pub fn quote(id: &str, from: Option<usize>) -> Value {
        let mut step = post("/bots/dca_multi_assets/pick_spendable_asset", json!({"bots_dca_multi_asset[quote_asset_id]": id}));
        step["path_from"] = json!("form[method=post][action*='/bots/dca_multi_assets/pick_spendable_asset']");
        if let Some(at) = from { step["path_from_step"] = json!(at + 2); }
        step
    }
    pub fn with(mut step: Value, before: &str) -> Value { step["before"] = json!(before); step }
    pub fn db(dir: &Path) -> rusqlite::Connection { rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap() }
    /// Bot 1's class, settings and transient data; None when no bot was made.
    pub fn made(dir: &Path) -> Option<(String, Value, Value)> {
        use rusqlite::OptionalExtension;
        db(dir).query_row("SELECT type, settings, transient_data FROM bots WHERE id = 1", [], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))).optional().unwrap()
            .map(|(class, settings, transient)| (class, serde_json::from_str(&settings).unwrap(), serde_json::from_str(&transient).unwrap()))
    }
    /// The venues an exchange step lists.
    pub fn venues(answer: &Value) -> std::collections::BTreeSet<String> {
        scraper::Html::parse_document(&raw(answer)).select(&select("#exchange-picker button.exchange-grid__item")).map(|b| b.value().attr("value").unwrap().to_string()).collect()
    }
    /// The quotes a quote step lists.
    pub fn quotes(answer: &Value) -> Vec<String> {
        scraper::Html::parse_document(&raw(answer)).select(&select("button[name='bots_dca_multi_asset[quote_asset_id]']")).map(|b| b.value().attr("value").unwrap().to_string()).collect()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_two_indexes_and_no_asset_create_one_grouped_basket() {
    use joins::*;
    let mut steps = begin();
    steps.extend([
        get(&format!("{ASSETS}?kind=index"), "modal_content"),                       // 3
        top(),                                                                       // 4
        category("layer-1"),                                                         // 5
        next(),                                                                      // 6
        get("/bots/dca_multi_assets/pick_exchange/new", "modal_content"),            // 7
        venue("4"),                                                                  // 8 Binance
        get("/bots/dca_multi_assets/add_api_key/new", "modal_content"),              // 9 its key is correct
        get("/bots/dca_multi_assets/pick_spendable_asset/new", "modal_content"),     // 10
        quote("19", None),                                                           // 11 USDT
    ]);
    let (dir, answers) = walk("wizard_index_layer1_binance", steps).await;
    assert_eq!(went(&answers[4]), (302, format!("{ASSETS}?kind=index")), "a pick stays on the step");
    let held = config(&answers[5]);
    assert_eq!(held["settings"]["index_ids"], json!([2, 3]), "{held}");
    assert!(held["settings"].get("index_type").is_none() && held["settings"].get("base_asset_ids").is_none(), "{held}");
    assert_eq!(went(&answers[6]), (302, "/bots/dca_multi_assets/pick_exchange/new".into()), "two indexes and no asset complete the Assets step");
    assert_eq!(venues(&answers[7]), ["4".to_string()].into(), "Layer 1 names Binance alone; Top has two members on Alpaca");
    assert_eq!(went(&answers[11]), (200, "/bots/1".into()), "{:?}", answers.iter().map(went).collect::<Vec<_>>());
    let (class, settings, transient) = made(dir.path()).expect("a bot");
    assert_eq!(class, "Bots::DcaMultiAsset");
    assert_eq!(settings["allocations"], json!({}));
    assert!(settings.get("index_ids").is_none(), "the wizard's row ids stay in the wizard: {settings}");
    assert_eq!(settings["index_groups"], json!([
        {"index_type": "top", "num_coins": 10, "hold_all": false, "allocation_flattening": 0.0, "weight": 0.5},
        {"index_type": "category", "index_category_id": "layer-1", "index_name": "Layer 1 <L1>", "num_coins": 10, "hold_all": false, "allocation_flattening": 0.0, "weight": 0.5},
    ]));
    assert_eq!(transient[deltabadger::engine::index::RESYNC_KEY]["n"], json!(1), "the engine composes it: {transient}");
    let members: i64 = joins::db(dir.path()).query_row("SELECT COUNT(*) FROM bot_index_assets WHERE bot_id = 1", [], |r| r.get(0)).unwrap();
    assert_eq!(members, 0, "no member until the engine composes");
    let label: String = joins::db(dir.path()).query_row("SELECT label FROM bots WHERE id = 1", [], |r| r.get(0)).unwrap();
    assert!(label.starts_with("Top") && label.contains("Layer 1"), "the indexes' names: {label}");
}

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_btc_and_an_index_remove_one_after_going_back_from_the_currency_step() {
    use joins::*;
    // BTC first, then Top (the reverse of the revisit's order), to the quote step on Kraken, then back to the Assets step.
    let to_quote = || { let mut steps = begin(); steps.extend([
        get(ASSETS, "modal_content"),                                                // 3
        asset("16"),                                                                 // 4 BTC
        get(&format!("{ASSETS}?kind=index"), "modal_content"),                       // 5
        top(),                                                                       // 6
        next(),                                                                      // 7
        get("/bots/dca_multi_assets/pick_exchange/new", "modal_content"),            // 8
        venue("3"),                                                                  // 9 Kraken
        get("/bots/dca_multi_assets/add_api_key/new", "modal_content"),              // 10
        kraken_key(),                                                                // 11
        get("/bots/dca_multi_assets/pick_spendable_asset/new", "modal_content"),     // 12
        get(ASSETS, "modal_content"),                                                // 13 back by the track
    ]); steps };
    // Top removed: a plain BTC basket, as the asset-only walk makes it.
    let mut steps = to_quote();
    steps.extend([drop_index("2"), next(), get("/bots/dca_multi_assets/pick_spendable_asset/new", "modal_content"), quote("18", None)]);
    let (dir, answers) = walk("wizard_index_kraken_key", steps).await;
    assert_eq!(config(&answers[6])["settings"]["base_asset_ids"], json!([16]), "BTC first keeps BTC");
    assert_eq!(config(&answers[6])["settings"]["index_ids"], json!([2]), "and Top joins it");
    for (at, step) in [(8, "the exchange step"), (10, "the key step"), (12, "the quote step"), (13, "the Asset view")] {
        let page = scraper::Html::parse_document(&raw(&answers[at]));
        let item = page.select(&select("ol.sheet__track .sheet__label--tickers")).next().unwrap_or_else(|| panic!("{step}: {}", raw(&answers[at])));
        assert!(item.select(&select("[data-ticker-symbol=BTC]")).next().is_some(), "{step}: the BTC chip");
        assert_eq!(item.select(&select(".ticker-group--many")).count(), 1, "{step}: one stack for Top");
    }
    assert!(config(&answers[14])["settings"].get("index_ids").is_none(), "{}", config(&answers[14]));
    assert_eq!(went(&answers[15]), (302, "/bots/dca_multi_assets/pick_spendable_asset/new".into()));
    assert_eq!(went(&answers[17]), (200, "/bots/1".into()), "{:?}", answers.iter().map(went).collect::<Vec<_>>());
    let (class, settings, _) = made(dir.path()).unwrap();
    assert_eq!(class, "Bots::DcaMultiAsset");
    assert!(settings.get("index_groups").is_none());
    let mut plain = begin();
    plain.extend([get(ASSETS, "modal_content"), asset("16"), next(), get("/bots/dca_multi_assets/pick_exchange/new", "modal_content"), venue("3"),
                  get("/bots/dca_multi_assets/add_api_key/new", "modal_content"), kraken_key(), get("/bots/dca_multi_assets/pick_spendable_asset/new", "modal_content"),
                  quote("18", None)]);
    let (plain_dir, _) = walk("wizard_index_kraken_key", plain).await;
    assert_eq!(index_in_wizard::bot_row(dir.path()), index_in_wizard::bot_row(plain_dir.path()), "the asset-only walk's basket");
    // BTC removed instead: the lone Top, saved by the index wizard as 2.x saved it.
    let mut steps = to_quote();
    steps.extend([drop_asset("16"), next(), get("/bots/dca_indexes/add_api_key/new", "modal_content"), get("/bots/dca_indexes/pick_spendable_asset/new", "modal_content"),
                  post("/bots/dca_indexes/pick_spendable_asset", json!({"bots_dca_index[quote_asset_id]": "18"}))]);
    let (dir, answers) = walk("wizard_index_kraken_key", steps).await;
    let lone = config(&answers[14]);
    assert_eq!(lone["settings"]["index_type"], json!("top"), "{lone}");
    assert!(lone["settings"].get("index_ids").is_none() && lone["settings"].get("base_asset_ids").is_none(), "{lone}");
    assert_eq!(went(&answers[15]), (302, "/bots/dca_indexes/add_api_key/new".into()));
    assert_eq!(went(&answers[18]), (200, "/bots/1".into()), "{:?}", answers.iter().map(went).collect::<Vec<_>>());
    assert_eq!(made(dir.path()).unwrap().0, "Bots::DcaIndex");
    assert_eq!(index_in_wizard::bot_row(dir.path()), index_in_wizard::recorded_bot("wizard_index_kraken_key", 3));
}

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_a_venue_the_index_does_not_name_is_refused_everywhere() {
    use joins::*;
    // Layer 1 names Binance alone, though six of its members and BTC trade on Kraken in EUR (both keys correct here).
    let mut steps = begin();
    steps.extend([
        get(ASSETS, "modal_content"), asset("16"),                                   // 3, 4
        get(&format!("{ASSETS}?kind=index"), "modal_content"), category("layer-1"),  // 5, 6
        next(),                                                                      // 7
        get("/bots/dca_multi_assets/pick_exchange/new", "modal_content"),            // 8
        venue("3"),                                                                  // 9 Kraken: refused
        post("/bots/dca_single_assets/pick_exchange", json!({"bots_dca_single_asset[exchange_id]": "3"})), // 10 the same by the single step
        venue("4"),                                                                  // 11 Binance
        get("/bots/dca_multi_assets/pick_spendable_asset/new", "modal_content"),     // 12
        with(quote("19", None), "layer1_kraken_only"),                               // 13 Layer 1 now names Kraken alone
        get("/bots/dca_multi_assets/add_api_key/new", "modal_content"),              // 14
        get("/bots/dca_multi_assets/pick_exchange/new", "modal_content"),            // 15
    ]);
    let (dir, answers) = walk("wizard_index_layer1_binance", steps).await;
    assert_eq!(venues(&answers[8]), ["4".to_string()].into());
    for at in [9, 10] {
        assert_eq!(answers[at]["status"], 422, "{at}: {}", raw(&answers[at]));
        assert!(config(&answers[at]).get("exchange_id").is_none(), "{at}: nothing written");
    }
    assert_eq!(answers[13]["status"], 422, "the save checks the venue again");
    assert!(made(dir.path()).is_none(), "no bot");
    assert_eq!(went(&answers[14]), (302, "/bots/dca_multi_assets/pick_exchange/new".into()), "the key step sends a refused venue back");
    assert_eq!(venues(&answers[15]), ["3".to_string()].into());
}

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_the_save_counts_the_engines_ranking_and_refuses_a_retired_pick() {
    use joins::*;
    for (hook, why) in [("ranked_layer1_short", "the engine's Layer 1 ranking holds two distinct non-stablecoin members"), ("retire_layer1", "Layer 1 retired")] {
        let mut steps = begin();
        steps.extend([
            get(&format!("{ASSETS}?kind=index"), "modal_content"), top(), category("layer-1"), next(),   // 3-6
            get("/bots/dca_multi_assets/pick_exchange/new", "modal_content"), venue("4"),               // 7, 8
            get("/bots/dca_multi_assets/pick_spendable_asset/new", "modal_content"),                    // 9
            with(quote("19", None), hook),                                                              // 10
        ]);
        let (dir, answers) = walk("wizard_index_layer1_binance", steps).await;
        assert!(quotes(&answers[9]).contains(&"19".to_string()), "{why}: offered before");
        assert_eq!(answers[10]["status"], 422, "{why}: {}", raw(&answers[10]));
        assert!(made(dir.path()).is_none(), "{why}: no bot");
        assert!(!quotes(&answers[10]).contains(&"19".to_string()), "{why}: no longer offered");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_an_old_quote_form_and_a_refused_quote() {
    use joins::*;
    // BTC + Top on Kraken to the quote step (12), back, Top removed: the old form saves nothing.
    let mut steps = begin();
    steps.extend([
        get(ASSETS, "modal_content"), asset("16"), get(&format!("{ASSETS}?kind=index"), "modal_content"), top(), next(), // 3-7
        get("/bots/dca_multi_assets/pick_exchange/new", "modal_content"), venue("3"),                                    // 8, 9
        get("/bots/dca_multi_assets/add_api_key/new", "modal_content"), kraken_key(),                                    // 10, 11
        get("/bots/dca_multi_assets/pick_spendable_asset/new", "modal_content"),                                         // 12
        get(ASSETS, "modal_content"), drop_index("2"),                                                                   // 13, 14
        quote("18", Some(12)),                                                                                           // 15
    ]);
    let (dir, answers) = walk("wizard_index_kraken_key", steps).await;
    assert_eq!(went(&answers[15]), (409, "/bots/dca_multi_assets/pick_spendable_asset/new".into()), "{}", raw(&answers[15]));
    assert_eq!(config(&answers[15]), config(&answers[14]), "the session untouched");
    assert!(made(dir.path()).is_none());
    // On Binance, BTC + Top, a quote Binance does not list (EUR): refused, and the venues are not narrowed by it afterwards.
    let mut steps = begin();
    steps.extend([
        get(ASSETS, "modal_content"), asset("16"), get(&format!("{ASSETS}?kind=index"), "modal_content"), top(), next(), // 3-7
        get("/bots/dca_multi_assets/pick_exchange/new", "modal_content"), venue("4"),                                    // 8, 9
        get("/bots/dca_multi_assets/pick_spendable_asset/new", "modal_content"), quote("18", None),                      // 10, 11
        get("/bots/dca_multi_assets/pick_exchange/new", "modal_content"),                                                // 12
    ]);
    let (dir, answers) = walk("wizard_index_layer1_binance", steps).await;
    assert_eq!(answers[11]["status"], 422);
    assert!(made(dir.path()).is_none());
    assert!(config(&answers[11])["settings"].get("quote_asset_id").is_none(), "the refused quote is cleared: {}", config(&answers[11]));
    assert!(venues(&answers[12]).contains("3") && venues(&answers[12]).contains("4"), "{:?}", venues(&answers[12]));
}

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_a_single_namespace_venue_repost_keeps_two_indexes() {
    use joins::*;
    let mut steps = begin();
    steps.extend([get(&format!("{ASSETS}?kind=index"), "modal_content"), top(), category("layer-1"),                     // 3-5
                  post("/bots/dca_single_assets/pick_exchange", json!({"bots_dca_single_asset[exchange_id]": "4"}))]);    // 6
    let (_dir, answers) = walk("wizard_index_layer1_binance", steps).await;
    assert_eq!(went(&answers[6]).0, 302, "{}", raw(&answers[6]));
    assert_eq!(config(&answers[6])["exchange_id"], json!("4"));
    assert_eq!(config(&answers[6])["settings"]["index_ids"], json!([2, 3]), "the venue keeps the indexes");
}

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_a_stock_and_a_stock_index_take_the_broker_shortcut() {
    use joins::*;
    let mut steps = begin();
    steps.extend([get(ASSETS, "modal_content"), asset("6"), get(&format!("{ASSETS}?kind=index"), "modal_content"), category("nasdaq-100"), next(), // 3-7
                  get("/bots/dca_multi_assets/add_api_key/new", "modal_content"),                                                           // 8
                  get("/bots/dca_multi_assets/pick_spendable_asset/new", "modal_content")]);                                                // 9
    let (_dir, answers) = walk("wizard_index_kraken_key", steps).await;
    assert_eq!(went(&answers[7]), (302, "/bots/dca_multi_assets/add_api_key/new".into()), "Alpaca, the one broker listing both");
    assert_eq!(config(&answers[7])["exchange_id"], json!(1));
    assert_eq!(went(&answers[8]), (302, "/bots/dca_multi_assets/pick_spendable_asset/new".into()), "its key is correct");
    assert_eq!(joins::quotes(&answers[9]), ["1".to_string()], "USD alone on Alpaca");
    let page = scraper::Html::parse_document(&raw(&answers[9]));
    let item = page.select(&select("ol.sheet__track .sheet__label--tickers")).next().expect("the quote step's track");
    assert_eq!(item.select(&select(".ticker-group--many")).count(), 1, "the stack beside AAPL");
}

/// The Asset view's assets (first page), each with its venue badges.
fn listed_assets(answer: &Value) -> Vec<(String, Vec<String>)> {
    let page = scraper::Html::parse_document(&raw(answer));
    page.select(&select("#asset-picker button[name='bots_dca_single_asset[base_asset_id]']")).map(|b| {
        (b.value().attr("value").unwrap().to_string(), b.select(&select(".modal--search__cell--exchanges span[title]")).map(|s| s.value().attr("title").unwrap().to_string()).collect())
    }).collect()
}

/// Prevent, don't warn: with an index held, each list offers only what Next takes beside it (grouped::Room). Top Coins is
/// followable on Kraken (EUR) and Binance (USDT); on Alpaca only BTC and ETH of it trade.
#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_beside_top_the_lists_offer_only_what_next_takes() {
    use joins::*;
    let mut steps = begin();
    steps.extend([get(&format!("{ASSETS}?kind=index"), "modal_content"), top(),                         // 3-4
                  get(&format!("{ASSETS}?kind=asset"), "modal_content"),                                  // 5
                  asset("6"),                                                                             // 6 AAPL: Alpaca only, forged
                  get(&format!("{ASSETS}?kind=index"), "modal_content"),                                  // 7
                  category("nasdaq-100"),                                                                 // 8 forged
                  asset("16"), next()]);                                                                  // 9-10 BTC: Next takes it
    let (_dir, answers) = walk("wizard_index_kraken_key", steps).await;
    let listed = listed_assets(&answers[5]);
    let ids: Vec<&str> = listed.iter().map(|(id, _)| id.as_str()).collect();
    assert!(!ids.contains(&"6") && !ids.contains(&"4"), "no stock beside Top: {ids:?}");
    let btc = listed.iter().find(|(id, _)| id == "16").expect("BTC is offered");
    assert_eq!(btc.1, ["Binance".to_string(), "Kraken".into()], "its badges: the venues Top runs on, not Alpaca");
    assert_eq!(config(&answers[6]), config(&answers[4]), "a forged pick writes nothing");
    assert_eq!(index_rows(&answers[7]), rows_of(&["layer-1"]), "Nasdaq 100 trades where Top does not");
    assert_eq!(answers[8]["status"], 422);
    assert_eq!(config(&answers[8]), config(&answers[4]));
    assert_eq!(went(&answers[9]).0, 302);
    assert_ne!(went(&answers[10]).1, ASSETS, "Next goes on: {}", raw(&answers[10]));
}

/// A stock picked asset first goes by way of a broker at USD: beside it only Nasdaq 100 is offered; beside both, only what
/// Alpaca lists. Every index left out of a selection that holds one says how to see more.
#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_beside_a_stock_the_lists_offer_the_brokers_picks() {
    use joins::*;
    let mut steps = begin();
    steps.extend([get(ASSETS, "modal_content"), asset("6"), get(&format!("{ASSETS}?kind=index"), "modal_content"), // 3-5
                  top(), category("nasdaq-100"), get(&format!("{ASSETS}?kind=asset"), "modal_content")]);            // 6-8
    let (_dir, answers) = walk("wizard_index_kraken_key", steps).await;
    assert_eq!(index_rows(&answers[5]), rows_of(&["nasdaq-100"]), "only an index a broker can follow beside AAPL");
    assert_eq!(answers[6]["status"], 422, "Top beside AAPL");
    assert_eq!(went(&answers[7]).0, 302);
    let listed = listed_assets(&answers[8]);
    assert!(listed.iter().all(|(_, venues)| venues == &["Alpaca".to_string()]), "{listed:?}");
    assert!(listed.iter().any(|(id, _)| id == "16") && !listed.iter().any(|(id, _)| id == "20"), "BTC on Alpaca, SOL not: {listed:?}");
}

/// Nothing left that fits: the Index view says how to see more.
#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_no_index_fits_says_how_to_see_more() {
    use joins::*;
    let mut steps = begin();
    steps.extend([get(ASSETS, "modal_content"), asset("20"), top(), category("layer-1"), get(&format!("{ASSETS}?kind=index"), "modal_content")]); // 3-7
    let (_dir, answers) = walk("wizard_index_kraken_key", steps).await;
    for at in [5, 6] { assert_eq!(went(&answers[at]).0, 302, "{at}: {}", raw(&answers[at])); }
    assert!(index_rows(&answers[7]).is_empty());
    let page = scraper::Html::parse_document(&raw(&answers[7]));
    let line: Vec<String> = page.select(&select("p.index-rows__empty")).map(|e| e.text().collect()).collect();
    assert_eq!(line, [deltabadger::web::i18n::text("en", "bot.setup.join.no_index", &[])]);
}

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_an_index_heavy_selection_fits_the_cookie() {
    use joins::*;
    // 33 crypto assets and 67 indices (each followable beside them): the hundred ingredients; the 68th index refused on its own POST.
    let crypto: Vec<String> = [16, 17].into_iter().chain(20..=50).map(|id| id.to_string()).collect();
    let indices: Vec<String> = ["layer-1".to_string()].into_iter().chain((0..65).map(|n| format!("a-rather-long-category-identifier-number-{n:03}"))).collect();
    let mut steps = begin();
    steps.push(with(get(ASSETS, "modal_content"), "many_indices"));
    steps.extend(crypto.iter().map(|id| asset(id)));
    steps.push(top());
    steps.extend(indices.iter().map(|id| category(id)));
    steps.push(category("a-rather-long-category-identifier-number-065"));
    steps.push(get(ASSETS, "modal_content"));
    let (_dir, answers) = walk("wizard_index_kraken_key", steps).await;
    let picks = &answers[4..answers.len() - 2];
    assert_eq!(picks.len(), 100);
    for (at, answer) in picks.iter().enumerate() { assert_eq!(answer["status"], 302, "pick {at}: {}", raw(answer)); }
    let held = config(&picks[99]);
    assert_eq!(held["settings"]["base_asset_ids"].as_array().unwrap().len(), 33, "{held}");
    assert_eq!(held["settings"]["index_ids"].as_array().unwrap().len(), 67, "{held}");
    let refused = &answers[answers.len() - 2];
    assert_eq!(refused["status"], 422, "the 101st ingredient");
    assert_eq!(config(refused), held);
    assert_eq!(answers.last().unwrap()["status"], 200);
}

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_a_removed_catalogue_row_stays_removable() {
    use joins::*;
    let mut steps = begin();
    steps.extend([get(&format!("{ASSETS}?kind=index"), "modal_content"), top(), category("layer-1"),       // 3-5
                  with(get(&format!("{ASSETS}?kind=index"), "modal_content"), "drop_layer1_row"),          // 6
                  drop_index("3")]);                                                                        // 7
    let (_dir, answers) = walk("wizard_index_kraken_key", steps).await;
    let page = scraper::Html::parse_document(&raw(&answers[6]));
    assert!(page.select(&select("form[action$='/pick_buyable_asset/remove'] input[name=index_row][value='3']")).next().is_some(), "its × is still drawn: {}", raw(&answers[6]));
    assert_eq!(went(&answers[7]).0, 302);
    let lone = config(&answers[7]);
    assert_eq!(lone["settings"]["index_type"], json!("top"), "Top alone again: {lone}");
    assert!(lone["settings"].get("index_ids").is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_btc_and_top_store_no_defaulted_rule_subject() {
    use joins::*;
    // A grouped bot never persists a defaulted rule subject (slice 3): BTC + Top saved, no rule names BTC's pair.
    let mut steps = begin();
    steps.extend([
        get(ASSETS, "modal_content"), asset("16"), get(&format!("{ASSETS}?kind=index"), "modal_content"), top(), next(), // 3-7
        get("/bots/dca_multi_assets/pick_exchange/new", "modal_content"), venue("3"),                                    // 8, 9
        get("/bots/dca_multi_assets/add_api_key/new", "modal_content"), kraken_key(),                                    // 10, 11
        get("/bots/dca_multi_assets/pick_spendable_asset/new", "modal_content"), quote("18", None),                      // 12, 13
    ]);
    let (dir, answers) = walk("wizard_index_kraken_key", steps).await;
    assert_eq!(went(&answers[13]), (200, "/bots/1".into()), "{:?}", answers.iter().map(went).collect::<Vec<_>>());
    let (class, settings, _) = made(dir.path()).unwrap();
    assert_eq!(class, "Bots::DcaMultiAsset");
    for rule in ["price_limit", "price_drop_limit", "moving_average_limit", "indicator_limit"] {
        for key in [format!("{rule}_in_ticker_id"), format!("sell_{rule}_in_ticker_id")] { assert!(settings.get(&key).is_none_or(Value::is_null), "{key}: {settings}"); }
    }
    assert!(settings.get("index_ids").is_none(), "{settings}");
}

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_the_save_needs_the_ranking_provider() {
    use joins::*;
    let mut steps = begin();
    steps.extend([
        get(&format!("{ASSETS}?kind=index"), "modal_content"), top(), category("layer-1"), next(),   // 3-6
        get("/bots/dca_multi_assets/pick_exchange/new", "modal_content"), venue("4"),               // 7, 8
        get("/bots/dca_multi_assets/pick_spendable_asset/new", "modal_content"),                    // 9
        with(quote("19", None), "drop_market_data_token"),                                          // 10
    ]);
    let (dir, answers) = walk("wizard_index_layer1_binance", steps).await;
    assert_eq!(answers[10]["status"], 422, "no provider to compose it: {}", raw(&answers[10]));
    assert!(made(dir.path()).is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_an_unresolved_index_stays_when_the_other_ingredient_goes() {
    use joins::*;
    // BTC + Layer 1, Layer 1's catalogue row gone, BTC removed: Layer 1's placeholder and its × stay.
    let mut steps = begin();
    steps.extend([get(ASSETS, "modal_content"), asset("16"), get(&format!("{ASSETS}?kind=index"), "modal_content"), category("layer-1"), // 3-6
                  with(drop_asset("16"), "drop_layer1_row"), get(&format!("{ASSETS}?kind=index"), "modal_content")]);                    // 7, 8
    let (_dir, answers) = walk("wizard_index_layer1_binance", steps).await;
    assert_eq!(config(&answers[6])["settings"]["index_ids"], json!([3]), "{}", config(&answers[6]));
    assert_eq!(config(&answers[7])["settings"]["index_ids"], json!([3]), "{}", config(&answers[7]));
    let page = scraper::Html::parse_document(&raw(&answers[8]));
    assert!(page.select(&select("form[action$='/pick_buyable_asset/remove'] input[name=index_row][value='3']")).next().is_some(), "its × is still drawn: {}", raw(&answers[8]));
}

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_a_single_namespace_key_post_checks_the_grouped_venue() {
    use joins::*;
    let mut steps = begin();
    steps.extend([
        get(&format!("{ASSETS}?kind=index"), "modal_content"), top(), category("layer-1"), next(),   // 3-6
        get("/bots/dca_multi_assets/pick_exchange/new", "modal_content"), venue("4"),               // 7, 8
        with(post("/bots/dca_single_assets/add_api_key", json!({"api_key[key]": "k", "api_key[secret]": "s"})), "layer1_kraken_only"), // 9
    ]);
    let (_dir, answers) = walk("wizard_index_layer1_binance", steps).await;
    let (status, to) = went(&answers[9]);
    assert!(status == 302 && to.contains("pick_exchange"), "a venue the selection no longer admits: back to the venues, {status} {to}");
}

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_two_bounded_600_member_indexes_are_refused() {
    use joins::*;
    let mut steps = begin();
    steps.extend([
        with(get(&format!("{ASSETS}?kind=index"), "modal_content"), "big_indices"), category("big-a"), category("big-b"), next(), // 3-6
        get("/bots/dca_multi_assets/pick_exchange/new", "modal_content"), venue("4"),                                            // 7, 8
        get("/bots/dca_multi_assets/pick_spendable_asset/new", "modal_content"), quote("19", None),                               // 9, 10
    ]);
    let (dir, answers) = walk("wizard_index_layer1_binance", steps).await;
    assert_eq!(went(&answers[6]), (302, "/bots/dca_multi_assets/pick_exchange/new".into()), "{:?}", answers.iter().map(went).collect::<Vec<_>>());
    assert_eq!(answers[10]["status"], 422, "1200 members past the bound of 1000: {}", raw(&answers[10]));
    assert!(raw(&answers[10]).contains("1000"), "the settings writer's bound, named: {}", raw(&answers[10]));
    assert!(made(dir.path()).is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_market_data_is_connected_in_the_index_view() {
    let index_view = format!("{ASSETS}?kind=index");
    let widget = |answer: &Value| {
        let page = scraper::Html::parse_document(&raw(answer));
        let frame = page.select(&select("turbo-frame#market_data_settings")).next().unwrap_or_else(|| panic!("the market-data widget: {}", raw(answer)));
        let forms: Vec<_> = frame.select(&select("form")).collect();
        assert!(!forms.is_empty());
        for form in &forms { assert!(form.select(&select("input[type=hidden][name=wizard][value='1']")).next().is_some(), "wizard=1 in {}", form.html()); }
        assert!(frame.select(&select(".srow--heading")).next().is_none(), "no section heading");
        assert!(!frame.html().contains("/settings/disconnect_market_data") && !frame.html().contains("name=\"_method\" value=\"delete\""), "no Disconnect");
        frame.html()
    };
    let stays = |answer: &Value| { assert_eq!(answer["status"], 422, "{}", raw(answer)); widget(answer); };
    let redirected = |answer: &Value| assert_eq!(went(answer), (200, index_view.clone()), "{}", raw(answer));
    let card = |provider: &str| format!("{index_view}&provider={provider}");
    let patch = |fields: Value| { let mut form = json!({"_method": "patch"}); for (k, v) in fields.as_object().unwrap() { form[k] = v.clone(); } post("/settings/update_market_data", form) };
    let (_dir, answers) = walk("wizard_index_unconfigured", vec![
        get("/bots/new", "modal"),                                                                            // 0
        get("/bots/dca_single_assets/pick_exchange/new", "modal"),                                            // 1
        post("/bots/dca_single_assets/order", json!({"flow": "asset_first"})),                                // 2
        get(&index_view, "modal_content"),                                                                    // 3 the providers
        get(&card("coingecko"), "modal_content"),                                                             // 4 CoinGecko's card
        patch(json!({"market_data_provider": "coingecko", "coingecko_api_key": "CG-bad-key", "wizard": "1"})), // 5
        patch(json!({"market_data_provider": "coingecko", "wizard": "1"})),                                   // 6 no key: its card
        get(&card("deltabadger"), "modal_content"),                                                           // 7 Deltabadger's card
        post("/settings/platform_connection", json!({"claim_code": "dbc_bad", "wizard": "1"})),              // 8
        get(&card("coingecko"), "modal_content"),                                                             // 9
        patch(json!({"market_data_provider": "coingecko", "coingecko_api_key": "CG-good-key", "wizard": "1"})), // 10
        get("/bots/dca_indexes/pick_exchange/new", "modal_content"),                                          // 11 configured, no index: the view
        patch(json!({"market_data_provider": ""})),                                                           // 12 off again, as Settings
        get(&card("deltabadger"), "modal_content"),                                                           // 13
        post("/settings/platform_connection", json!({"claim_code": "dbc_ok", "wizard": "1"})),               // 14 a connect code
        patch(json!({"market_data_provider": ""})),                                                           // 15 off: the platform stays claimed
        get(&card("deltabadger"), "modal_content"),                                                           // 16 the claimed platform's Connect
        patch(json!({"market_data_provider": "deltabadger", "wizard": "1"})),                                 // 17
        patch(json!({"market_data_provider": "deltabadger"})),                                                // 18 without wizard=1: as before
    ]).await;
    in_sheet(&answers[3]);
    assert_eq!(switch(&answers[3]), switch_of("", true), "the switch above the providers");
    assert!(index_rows(&answers[3]).is_empty());
    let page = scraper::Html::parse_document(&raw(&answers[3]));
    let tiles: Vec<(String, String, String)> = page.select(&select(".exchange-group .exchange-grid a.exchange-grid__item")).map(|a| (a.value().attr("aria-label").unwrap().to_string(), a.text().collect::<String>().trim().to_string(), a.value().attr("href").unwrap().to_string())).collect();
    // CoinGecko's wordmark draws its name; deltabadger's logo sits beside the lowercase name.
    assert_eq!(tiles, [("CoinGecko".into(), String::new(), card("coingecko")), ("deltabadger".into(), "deltabadger".into(), card("deltabadger"))]);
    assert_eq!(page.select(&select(".exchange-group h3.label")).next().unwrap().text().collect::<String>().trim(), deltabadger::web::i18n::text("en", "bot.setup.market_data.providers", &[]));
    assert!(raw(&answers[3]).contains(&deltabadger::web::i18n::text("en", "bot.setup.market_data.intro", &[])));
    assert!(!raw(&answers[3]).contains("market_data_settings"), "no form before a provider is picked");
    // Each provider's card: the key card's layout, posting where Settings posts.
    for (at, field, action) in [(4, "coingecko_api_key", "/settings/update_market_data"), (7, "claim_code", "/settings/platform_connection")] {
        in_sheet(&answers[at]);
        let card = widget(&answers[at]);
        assert!(card.contains("set-api--connect") && card.contains(&format!("name=\"{field}\"")) && card.contains(&format!("action=\"{action}\"")), "{at}: {card}");
        // D-KEY-LOGO-BACK: the provider's logo and name are Back, to the providers.
        let brand = scraper::Html::parse_fragment(&card);
        assert_eq!(brand.select(&select("a.set-api__back[data-wizard-dir=back] .set-api__mark + h2.set-api__title")).count(), 1, "{at}: {card}");
    }
    // Deltabadger's card: the subscription's three perks under the Deltabadger API link, not Settings' line.
    let perks = widget(&answers[7]);
    assert!(perks.contains(">Deltabadger API</a>") && !perks.contains("Self-hosted"), "{perks}");
    for perk in ["indexes_title", "history_title", "ip_title"] {
        assert!(perks.contains(&format!("<p><b>{}</b><br>", deltabadger::web::i18n::text("en", &format!("bot.setup.market_data.subscription.{perk}"), &[]))), "{perk}");
    }
    // A refused key: its flash, the card left in place, as Settings answers; a missing key: its card again; a refused code: the
    // card again with the error under its field.
    assert_eq!(answers[5]["status"], 422);
    assert!(raw(&answers[5]).contains(&deltabadger::web::i18n::text("en", "setup.invalid_coingecko_api_key", &[])) && !raw(&answers[5]).contains("action=\"redirect\""));
    assert_eq!(answers[6]["status"], 200);
    assert!(widget(&answers[6]).contains("name=\"coingecko_api_key\""));
    stays(&answers[8]);
    assert!(widget(&answers[8]).contains("sform__error"));
    redirected(&answers[10]);
    assert_eq!(went(&answers[11]), (302, index_view.clone()), "an index step with no index chosen");
    assert!(!raw(&answers[12]).contains("turbo-stream action=\"redirect\""), "Settings' own write answers as before");
    redirected(&answers[14]);
    let claimed = widget(&answers[16]);
    assert!(!claimed.contains("claim_code") && claimed.contains("value=\"deltabadger\""), "the claimed platform: Connect alone: {claimed}");
    redirected(&answers[17]);
    assert!(!raw(&answers[18]).contains("turbo-stream action=\"redirect\""), "without wizard=1, as before");
}

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_a_member_is_told_who_connects_market_data() {
    let (_dir, answers) = walk("wizard_index_unconfigured_member", vec![
        get("/bots/new", "modal"), get("/bots/dca_single_assets/pick_exchange/new", "modal"),
        post("/bots/dca_single_assets/order", json!({"flow": "asset_first"})), get(&format!("{ASSETS}?kind=index"), "modal_content"),
    ]).await;
    in_sheet(&answers[3]);
    assert_eq!(switch(&answers[3]), switch_of("", true));
    assert!(raw(&answers[3]).contains(&deltabadger::web::i18n::text("en", "setup.coingecko_admin_only", &[])));
    assert!(!raw(&answers[3]).contains("market_data_settings"), "no widget: its writes are the admin's");
}

#[tokio::test(flavor = "current_thread")]
async fn index_in_wizard_market_data_lost_mid_flow_goes_back_to_the_index_view() {
    let top = json!({"index_type": "top", "index_category_id": "", "index_name": ""});
    // Walked to the quote step (its create not sent), then the market data removed: each index step, and a search on it, goes
    // to the Index view.
    let mut steps = index_bot_steps(true, "4", top, None, "19");
    steps.pop();
    let mut lost = json!({"method": "GET", "path": "/bots/dca_indexes/pick_spendable_asset/new?query=us", "headers": {"Turbo-Frame": "asset-picker"}, "raw": true});
    lost["before"] = json!("no_market_data");
    steps.extend([lost, get("/bots/dca_indexes/pick_exchange/new?query=bin", "exchange-picker"), get("/bots/dca_indexes/add_api_key/new", "modal_content")]);
    let (_dir, answers) = walk("wizard_index_layer1_binance", steps).await;
    for answer in &answers[answers.len() - 3..] { assert_eq!(went(answer), (302, format!("{ASSETS}?kind=index"))); }
}

/// D-ALPACA-IDENTITY-READ's own guard: a listed read that is missing, or this build's read sent before a recorded request,
/// fails; in place, this build's reads leave the recorded requests as they were. No listed scenario is one replay skips.
#[tokio::test(flavor = "current_thread")]
async fn alpaca_identity_reads_are_asserted_whole_and_in_place() {
    for (name, _, _) in ALPACA_POSTS { assert!(!RETIRED_INDEX_WIZARD.contains(name), "{name} is never replayed"); }
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::any()).respond_with(wiremock::ResponseTemplate::new(200)).mount(&server).await;
    let sent = |order: &'static [(&'static str, &'static str)]| { let uri = server.uri(); async move {
        let client = reqwest::Client::new();
        for (path, key) in order { client.get(format!("{uri}/paper-api.alpaca.markets{path}")).header("APCA-API-KEY-ID", *key).send().await.unwrap(); }
    } };
    let requests = || async { let r = server.received_requests().await.unwrap(); server.reset().await;
                              wiremock::Mock::given(wiremock::matchers::any()).respond_with(wiremock::ResponseTemplate::new(200)).mount(&server).await; r };
    let form = json!({"method": "POST", "path": "/tracker/add_api_key", "form": {"api_key[key]": "posted"}});
    let paths = |r: &[wiremock::Request]| r.iter().map(|r| r.url.path().to_string()).collect::<Vec<_>>();
    let filter = |reqs: Vec<wiremock::Request>, reads: Vec<Read>, step: Value| std::panic::catch_unwind(move || without_alpaca_identity_reads("t", 3, &step, Some(reads), Some("installed"), reqs).len());
    sent(&[("/v2/account", "posted"), ("/v2/positions", "posted"), ("/v2/account", "installed")]).await;
    let kept = without_alpaca_identity_reads("t", 3, &form, Some(vec![Posted, Installed]), Some("installed"), requests().await);
    assert_eq!(paths(&kept), ["/paper-api.alpaca.markets/v2/account", "/paper-api.alpaca.markets/v2/positions"], "in place: the recorded requests stay");
    sent(&[("/v2/account", "posted"), ("/v2/account", "installed"), ("/v2/positions", "posted")]).await;
    assert!(filter(requests().await, vec![Posted, Installed], form.clone()).is_err(), "the installed read before the positions read fails");
    sent(&[("/v2/account", "posted"), ("/v2/positions", "posted")]).await;
    assert!(filter(requests().await, vec![Posted, Installed], form.clone()).is_err(), "a missing installed read fails");
    let json_save = json!({"method": "POST", "path": "/api/api_keys", "json": "{\"api_key\":{\"key\":\"posted\"}}"});
    sent(&[("/v2/account", "installed")]).await;
    assert!(filter(requests().await, vec![Posted, Installed], json_save.clone()).is_err(), "a missing posted read fails");
    sent(&[("/v2/account", "posted"), ("/v2/account", "installed")]).await;
    assert_eq!(filter(requests().await, vec![Posted, Installed], json_save).unwrap(), 0, "the JSON save's reads are all this build's");
}
