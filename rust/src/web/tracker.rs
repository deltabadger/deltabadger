//! Tracker writes under the existing authenticated, CSRF-checked web pipeline.
use super::{auth, bot::action_params::ActionParams, layout::{self, Ctx}, App, WebError};
use crate::{codec, engine::{eligibility, model}};
use axum::{extract::{Extension, State}, http::{header, HeaderMap, StatusCode}, response::{IntoResponse, Response}};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Map, Value};

pub mod fx;
pub mod read;
pub mod index;
pub mod first_sync;
pub mod holdings;
pub mod populated;
pub mod record;
pub mod row;
pub mod transaction;
pub mod modal;
pub mod classifications;
pub mod import;
pub mod gap;
pub mod prices_notice;
pub mod scope;
pub mod api;
pub mod report;
pub mod window;

struct Prepared {
    response: Response,
    jobs: Vec<(&'static str, String)>,
}

/// What a guarded change asks for: commit (then wake the engine and these jobs), or roll back and answer as it is (a
/// refusal found inside the transaction: no guard, no commit, no wake).
pub(crate) enum Step<T> { Commit(T, Vec<(&'static str, String)>), Abort(T) }
/// A guarded write's end: done (committed or aborted), the owner gone, or the engine's guard refused it (rolled back).
pub(crate) enum Guarded<T> { Done(T), NoOwner, Refused(String) }

/// All D5 database writes share the same immediate transaction and the engine's guard (the web forms and the API alike).
/// Run inside App::db: cancellation of the HTTP awaiter cannot lose the post-commit wake.
pub(crate) fn guarded<T>(c: &Connection, app: &App, owner: i64,
    change: impl FnOnce(&Connection, i64, &str) -> Result<Step<T>, WebError>,
) -> Result<Guarded<T>, WebError> {
    let tx = model::immediate(c)?;
    let owned = tx.query_row("SELECT id FROM users WHERE id=?1", [owner], |r| r.get::<_, i64>(0)).optional()?;
    if owned.is_none() { return Ok(Guarded::NoOwner); }
    let (value, jobs) = match change(&tx, owner, &codec::format_time(app.now()))? {
        Step::Abort(value) => { tx.rollback()?; return Ok(Guarded::Done(value)); }
        Step::Commit(value, jobs) => (value, jobs),
    };
    if let Err(refusal) = eligibility::guard(&tx, &app.cipher, None) {
        tx.rollback()?;
        return Ok(Guarded::Refused(refusal.reason().to_string()));
    }
    // 2.x permits valid classification rows to survive another row's validation error.
    // Database errors above instead unwind the whole transaction and propagate to the 500.
    tx.commit()?;
    app.wake_engine();
    for (name,scope) in jobs { app.wake_job(name,&scope); }
    Ok(Guarded::Done(value))
}

fn write(c: &Connection, ctx: &Ctx, owner: i64,
    change: impl FnOnce(&Connection, i64, &str) -> Result<Prepared, WebError>,
) -> Result<Response, WebError> {
    Ok(answer(ctx, guarded(c, &ctx.app, owner, |c, owner, now| change(c, owner, now).map(|p| Step::Commit(p.response, p.jobs)))?))
}

fn answer(ctx: &Ctx, out: Guarded<Response>) -> Response {
    match out {
        Guarded::Done(response) => response,
        Guarded::NoOwner => StatusCode::NOT_FOUND.into_response(),
        Guarded::Refused(reason) => {
            let message = super::i18n::text(ctx.locale, "engine.write_refused", &[("reason",super::i18n::Arg::Text(&reason))]);
            (StatusCode::UNPROCESSABLE_ENTITY, [(header::CONTENT_TYPE,"text/plain; charset=utf-8")], message).into_response()
        }
    }
}

fn blank(value: &Value) -> bool {
    match value { Value::Null | Value::Bool(false) => true, Value::String(s) => s.trim().is_empty(),
        Value::Array(v) => v.is_empty(), Value::Object(v) => v.is_empty(), _ => false }
}

fn save_settings(c: &Connection, owner: i64, now: &str, params: &Value) -> Result<StatusCode, WebError> {
    let stored: Option<String> = c.query_row("SELECT tracker_settings FROM users WHERE id=?1", [owner], |r| r.get(0))?;
    let was_null = stored.is_none();
    let original: Value = match stored {
        Some(text) => serde_json::from_str(&text).map_err(|_| WebError::Config("invalid stored tracker settings".into()))?,
        None => Value::Object(Map::new()),
    };
    let mut settings = original.as_object().cloned().ok_or_else(|| WebError::Config("invalid stored tracker settings".into()))?;
    for name in ["export_type", "country", "year", "report_scope"] {
        if let Some(value) = params.get(name).filter(|v| !v.is_array() && !v.is_object() && !blank(v)) {
            settings.insert(name.into(),value.clone());
        }
    }
    let updated = Value::Object(settings);
    // D-TRACKER-SETTINGS-422: a refused save answers 422, as fund_classifications does (2.x ignores update's false
    // return and still answers head :ok).
    if !super::user::validate_save(c, owner)? { return Ok(StatusCode::UNPROCESSABLE_ENTITY); }
    if was_null || updated != original {
        c.execute("UPDATE users SET tracker_settings=?1, updated_at=?2 WHERE id=?3", (updated.to_string(),now,owner))?;
    }
    Ok(StatusCode::OK)
}

fn classifications(c: &Connection, owner: i64, now: &str, params: &Value) -> Result<StatusCode, WebError> {
    let Some(rows) = params.get("classifications").and_then(Value::as_array) else { return Ok(StatusCode::OK); };
    let mut invalid = false;
    for row in rows {
        let Some(symbol) = row.get("symbol").filter(|v| !blank(v)) else { continue };
        let Some(symbol) = super::string_column::cast(symbol) else { continue };
        let kind = match row.get("kind").and_then(Value::as_str) {
            Some("share") => 0, Some("fund") => 1, Some("other_security") => 2, _ => continue,
        };
        let category = if kind == 1 {
            ["equity_fund","mixed_fund","real_estate_fund","foreign_real_estate_fund","other_fund"].iter()
                .position(|name| Some(*name) == row.get("fund_category").and_then(Value::as_str)).map(|n| n as i64)
        } else { None };
        let old: Option<(i64, i64, Option<i64>)> = c.query_row("SELECT id,kind,fund_category FROM fund_classifications WHERE user_id=?1 AND symbol=?2",
            (owner,&symbol), |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
        if !classifications::validate_save(c, owner, old.map(|r| r.0), &symbol, kind, category)? { invalid = true; continue; }
        match old {
            Some((_,old_kind,old_category)) if (old_kind,old_category) == (kind,category) => {},
            Some(_) => { c.execute("UPDATE fund_classifications SET kind=?1, fund_category=?2, updated_at=?3 WHERE user_id=?4 AND symbol=?5",
                (kind,category,now,owner,&symbol))?; },
            None => { c.execute("INSERT INTO fund_classifications(user_id,symbol,kind,fund_category,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?5)",
                (owner,&symbol,kind,category,now))?; },
        }
    }
    Ok(if invalid { StatusCode::UNPROCESSABLE_ENTITY } else { StatusCode::OK })
}

async fn mutate(app: App, ctx: Ctx, funds: bool, headers: HeaderMap) -> Result<Response, WebError> {
    let Some(owner) = ctx.user().map(|u| u.id) else { return Ok(auth::unauthenticated(&ctx)); };
    let params = match ActionParams::parse_v2(&ctx.params) { Ok(p) => p, Err(e) => return Ok(e.status().into_response()) };
    let stream = headers.get(header::ACCEPT).and_then(|h| h.to_str().ok()).is_some_and(|s| s.contains("text/vnd.turbo-stream.html"));
    app.db(move |c| write(c,&ctx,owner,|c,owner,now| {
        let status = if funds { classifications(c,owner,now,params.value())? } else { save_settings(c,owner,now,params.value())? };
        Ok(Prepared { response:(status, [(header::CONTENT_TYPE,if stream { "text/vnd.turbo-stream.html" } else { "text/html" })], "").into_response(), jobs:vec![] })
    })).await
}

pub async fn save_export_settings(State(app): State<App>, Extension(ctx): Extension<Ctx>, headers: HeaderMap) -> Result<Response, WebError> {
    mutate(app,ctx,false,headers).await
}
pub async fn fund_classifications(State(app): State<App>, Extension(ctx): Extension<Ctx>, headers: HeaderMap) -> Result<Response, WebError> {
    mutate(app,ctx,true,headers).await
}

/// What a sync reads (TrackerController#sync, BotApi::Tracker::Sync): refused when a reading key is on a venue whose ledger
/// this build does not read (its venues' names); else the venues and the two jobs per reading key.
pub(crate) enum SyncPlan { Unsupported(Vec<String>), Keys { names: Vec<String>, keys: Vec<i64> } }

/// 2.x's sync jobs were `limits_concurrency to: 1, on_conflict: :discard`: a press while one ran started nothing. Of the
/// ledger and balance syncs a press asks for (per key, in that order), the ones whose slot was not running when the press
/// arrived (`seen`) and has not begun a run since, checked again here inside the press's transaction. They are woken after
/// the commit (`App::wake_claimed`), which drops one that began a run in between: that run reads the committed press.
pub(crate) fn claims(app: &App, seen: &crate::jobs::Snapshot, keys: &[i64]) -> Vec<(i64, &'static str, crate::jobs::Claim)> {
    keys.iter().flat_map(|key| [crate::sync::jobs::LEDGER_SYNC, crate::sync::jobs::BALANCE_SYNC].map(|job| (*key, job)))
        .filter_map(|(key, job)| seen.claim(job, Some(&key.to_string())).filter(|claim| app.claim_holds(claim)).map(|claim| (key, job, claim)))
        .collect()
}

pub(crate) fn sync_plan(c: &Connection, owner: i64) -> Result<SyncPlan, WebError> {
    // This build syncs the ledger of the venues whose registry row has one (`sync::ledger_venues`) only. Never announce
    // a sync for a venue whose sync implementation is not available.
    let venues=crate::sync::ledger_venues();
    let mut statement = c.prepare(&format!("SELECT e.name FROM api_keys k JOIN exchanges e ON e.id=k.exchange_id WHERE k.user_id=?1 AND k.status=1 AND k.key_type<>1 AND e.type NOT IN ({}) ORDER BY k.id",
        vec!["?";venues.len()].join(",")))?;
    let mut unsupported: Vec<String> = vec![];
    for name in statement.query_map(rusqlite::params_from_iter(std::iter::once(rusqlite::types::Value::Integer(owner)).chain(venues.iter().map(|v|rusqlite::types::Value::Text(v.to_string())))),|r|r.get::<_,Option<String>>(0))? {
        let name = name?.unwrap_or_default();
        if !unsupported.contains(&name) { unsupported.push(name); }
    }
    if !unsupported.is_empty() { return Ok(SyncPlan::Unsupported(unsupported)); }
    let keys = crate::sync::ledger_reading_keys(c).map_err(|_| WebError::Config("tracker reading keys unavailable".into()))?;
    let (mut names, mut owned) = (vec![], vec![]);
    for key in keys {
        // Named by its account (#710 slice 6).
        let name: Option<String> = crate::identity::with_key_account("k",|account|c.query_row(&format!("SELECT {} FROM api_keys k JOIN exchanges e ON e.id=k.exchange_id WHERE k.id=?1 AND k.user_id=?2",crate::identity::plain_label_sql("e.name",account)),(key,owner),|r|r.get(0)).optional())?;
        let Some(name) = name else { continue };
        names.push(name);
        owned.push(key);
    }
    Ok(SyncPlan::Keys { names, keys: owned })
}

pub async fn sync(State(app): State<App>, Extension(ctx): Extension<Ctx>) -> Result<Response, WebError> {
    let Some(owner) = ctx.user().map(|u| u.id) else { return Ok(auth::unauthenticated(&ctx)); };
    let seen = app.job_snapshot();
    app.db(move |c| {
        let mut claimed = vec![];
        let out = guarded(c, &ctx.app, owner, |c, owner, _| {
            let (names, keys) = match sync_plan(c, owner)? {
                SyncPlan::Unsupported(_) => return Ok(Step::Commit(layout::refused(&ctx,"tracker sync for a venue other than Alpaca, Kraken, Binance, Binance.US, KuCoin, Bitvavo, Gemini, Bitget, MEXC, Hyperliquid, Bybit, Bitrue, Coinbase and BingX"),vec![])),
                SyncPlan::Keys { names, keys } => (names, keys),
            };
            claimed = claims(&ctx.app, &seen, &keys);
            // A key whose import is running (or began since this press) is neither announced nor waited on: that import ends as it would have.
            let (names, keys): (Vec<String>, Vec<i64>) = names.into_iter().zip(keys).filter(|(_, key)| claimed.iter().any(|(k, job, _)| k == key && *job == crate::sync::jobs::LEDGER_SYNC)).unzip();
            if names.is_empty() { return Ok(Step::Commit(StatusCode::NO_CONTENT.into_response(),vec![])); }
            // D-SYNC-DONE-TOAST: what the toast waits on (sync::jobs::progress).
            crate::sync::jobs::progress::started(c,owner,&keys,ctx.now).map_err(|e| WebError::Engine(crate::engine::EngineError::Data(e)))?;
            let exchange = [("exchange",super::i18n::Arg::Text(&names.join(", ")))];
            let text = super::i18n::t(ctx.locale,"tracker.importing_from",&exchange);
            // D-SYNC-DONE-TOAST: what the toast turns into once the import succeeds (Notifications::sync_done, flash_stack_controller.js).
            let done = super::i18n::t(ctx.locale,"tracker.imported_from",&exchange);
            let content = format!("  <div id=\"sync-progress\" class=\"flash__message salert salert--syncing\" data-done=\"{done}\">\n    {text}\n  </div>\n");
            Ok(Step::Commit(([(header::CONTENT_TYPE,super::turbo::CONTENT_TYPE)],super::turbo::stream("append","flash",&content)).into_response(),vec![]))
        })?;
        if matches!(out, Guarded::Done(_)) { for (_, _, claim) in claimed { ctx.app.wake_claimed(claim); } }
        Ok(answer(&ctx, out))
    }).await
}

/// TrackerController#export. 2.x saves `export_type` before it reads, so this GET writes: the same write as
/// save_export_settings, committed in its own immediate transaction before the read, which runs with writes disabled.
pub async fn export(State(app): State<App>, Extension(ctx): Extension<Ctx>) -> Result<Response, WebError> {
    let Some(owner) = ctx.user().map(|u| u.id) else { return Ok(auth::unauthenticated(&ctx)); };
    app.db(move |c| {
        let saved = write(c, &ctx, owner, |c, owner, now| {
            save_settings(c, owner, now, &serde_json::json!({ "export_type": "transactions" }))?;
            Ok(Prepared { response: StatusCode::OK.into_response(), jobs: vec![] })
        })?;
        if saved.status() != StatusCode::OK { return Ok(saved); }
        read::only(c, |c| transactions_csv(c, &ctx, owner))
    }).await
}

/// AccountTransaction.csv_headers: the export's columns, and the columns the Deltabadger import reads back.
/// D-CSV-ACCOUNT-COLUMN (#710): a 13th, `account`, the row's account number on its exchange (an import without it reads 1).
pub const CSV_HEADERS: [&str; 13] = ["date","type","base_currency","base_amount","quote_currency","quote_amount","fee_currency","fee_amount","exchange","tx_id","group_id","description","account"];

/// `filtered_transactions` (exchange, then the window `from`..`to`, `window::read`) through `AccountTransaction.to_csv`.
fn transactions_csv(c: &Connection, ctx: &Ctx, owner: i64) -> Result<Response, WebError> {
    use rusqlite::types::Value as Sql;
    // 2.x's own query, so that rows at the same instant come out in the same order.
    let mut sql = format!("SELECT {} FROM account_transactions WHERE user_id=?1", csv_columns(c)?);
    let mut binds = vec![Sql::Integer(owner)];
    // #710 slice 5: the page's scope (an account; an old `exchange_id` link, its number 1): that account's rows.
    match scope::read(c, ctx, owner)? {
        Err(missing) => return Ok(missing),
        // #710: a duplicate account's rows are its survivor's, listed once.
        Ok(crate::tracker::Scope::All) => sql.push_str(&format!(" AND {}", crate::identity::counted(c, owner, &crate::venue_ids::Scope::install(c)?.member_sql("account_transactions"))?)),
        Ok(scope) => sql.push_str(&format!(" AND {}", scope.rows("account_transactions"))),
    }
    if let Some(answer) = window::structured_exchange(c, ctx)? { return Ok(answer); }
    // The page's window, read the same way (PLAN-A19: the user's days, ISO only, 400 otherwise).
    let Ok(window) = window::read(ctx, window::zone(ctx)) else { return Ok(layout::bad_request()) };
    window.push(&mut sql, &mut binds);
    sql.push_str(" ORDER BY transacted_at ASC");
    let out = csv_rows(c, &sql, binds)?;
    let name = format!("deltabadger-transactions-{}.csv", ctx.now.date_naive());
    Ok(([(header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
         (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\"; filename*=UTF-8''{name}")),
         (header::HeaderName::from_static("content-transfer-encoding"), "binary".to_string())], out).into_response())
}

/// The columns `csv_rows` reads, in its order, over unaliased `account_transactions`: the venue id wherever the row's
/// account keeps it, and that account's number (#710).
pub fn csv_columns(c: &Connection) -> rusqlite::Result<String> {
    let any = crate::venue_ids::Scope::install(c)?;
    let t = "account_transactions";
    // An install without the account tables has one account per exchange: number 1.
    let number = if crate::venue_ids::ready(c)? { format!("COALESCE((SELECT n.number FROM exchange_accounts n WHERE n.id = {}), 1)", any.row_account(t)) } else { "1".into() };
    Ok(format!("transacted_at,entry_type,base_currency,base_amount,quote_currency,quote_amount,fee_currency,fee_amount,exchange_id,{},group_id,description,{number}", any.row_id(t)))
}

/// AccountTransaction.to_csv over the rows `sql` selects (`csv_columns`, in the order the query gives): the web export's
/// and the API's one writer.
pub fn csv_rows(c: &Connection, sql: &str, binds: Vec<rusqlite::types::Value>) -> Result<String, WebError> {
    use crate::tax::{line, Cell};
    let mut out = String::new();
    line(&mut out, &CSV_HEADERS.map(|h| Cell::Text(h.into())));
    let mut venues: std::collections::HashMap<i64, String> = std::collections::HashMap::new();
    let mut statement = c.prepare(sql)?;
    let mut rows = statement.query(rusqlite::params_from_iter(binds))?;
    while let Some(r) = rows.next()? {
        let text = |i: usize| -> Result<Cell, WebError> { Ok(r.get::<_, Option<String>>(i)?.map_or(Cell::Nil, Cell::Text)) };
        let amount = |i: usize| -> Result<Cell, WebError> { Ok(crate::v2::from_sql(r.get_ref(i)?).map_err(|_| row::invalid())?.map_or(Cell::Nil, |d| Cell::Raw(d.to_s_f()))) };
        let at = codec::parse_time(&r.get::<_, String>(0)?).map_err(|_| row::invalid())?;
        let kind = r.get::<_, i64>(1)?;
        let exchange = r.get::<_, i64>(8)?;
        if let std::collections::hash_map::Entry::Vacant(slot) = venues.entry(exchange) {
            let kind: Option<Option<String>> = c.query_row("SELECT type FROM exchanges WHERE id=?1", [exchange], |r| r.get(0)).optional()?;
            // A row whose venue is gone: 2.x fails on nil.name_id.
            let kind = kind.ok_or_else(row::invalid)?;
            slot.insert(crate::tracker::rows::name_id(kind.as_deref().unwrap_or("Exchange")));
        }
        line(&mut out, &[Cell::Text(at.format("%Y-%m-%dT%H:%M:%SZ").to_string()),
            usize::try_from(kind).ok().and_then(|k| row::TYPES.get(k)).map_or(Cell::Nil, |k| Cell::Text((*k).into())),
            text(2)?, amount(3)?, text(4)?, amount(5)?, text(6)?, amount(7)?, Cell::Text(venues[&exchange].clone()), text(9)?, text(10)?, text(11)?,
            Cell::Raw(r.get::<_, i64>(12)?.to_string())]);
    }
    Ok(out)
}
