//! Bots::Signal's writes (plan 8c-2): its rules (Bots::BotSignalsController), the Resolve of an order of unknown fate
//! (Bots::SignalResolutionsController), its settings (BotsController#update) and its own thin lifecycle (Bots::Signal#start,
//! #stop, #delete; Bot#archive, #unarchive; Automation::Executable#destroy), for the browser and for BotApi's services.
//! Each is one immediate transaction, judged by the engine's guard before it commits, as every other writer is.
use super::{action_params::ActionParams, action_view, draft::{Draft, FieldError}, page, signal, status, write::{self, Action, Failure, Outcome}, Bot, For, Kind};
use crate::engine::{eligibility, model::{self, Level, SIGNAL_TYPE}};
use crate::enums::BotStatus;
use crate::v2::BigDec;
use crate::web::bot_api::Shown;
use crate::web::{auth, bots, flash, i18n::{self, Arg}, layout::{self, Ctx}, turbo, App, WebError};
use axum::{extract::{Extension, Path, State}, http::{header, HeaderMap, StatusCode}, response::{IntoResponse, Response}};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Map, Value};

/// What a browser write answers, decided under its transaction.
enum Answer {
    /// Bots::Botable#set_bot: not this user's, or deleted.
    Missing,
    /// ActiveRecord::RecordNotFound below the bot (a rule that is not this bot's): 404.
    NotFound,
    /// ActionController::ParameterMissing: 400.
    BadRequest,
    /// ActiveRecord::RecordInvalid from `update!`: 422.
    RecordInvalid,
    Unported(&'static str),
    Done(Response),
}

fn flash_stream(style: &'static str, text: String) -> Result<String, WebError> {
    Ok(turbo::prepend_flash(flash::render(&[flash::Message { style, text }])?.trim_end()))
}

pub(crate) fn alert(text: String) -> Result<String, WebError> { flash_stream("danger", text) }

/// `head :ok` of a Turbo stream request: no body, and the format's type without a charset.
fn head_ok() -> Response { (StatusCode::OK, [(header::CONTENT_TYPE, "text/vnd.turbo-stream.html")]).into_response() }

/// `errors.messages.values.flatten.to_sentence`: each attribute's messages together, attributes in the order first named.
pub(crate) fn sentence(errors: &[FieldError]) -> String {
    let mut fields: Vec<&str> = vec![];
    for e in errors { if !fields.contains(&e.field.as_str()) { fields.push(&e.field); } }
    crate::v2::to_sentence(&fields.iter().flat_map(|f| errors.iter().filter(move |e| e.field == *f).map(|e| e.message.clone())).collect::<Vec<_>>())
}

/// An ActiveModel error's message, looked up as `errors.add(field, code)` looks it up for a Bots::Signal (a missing
/// translation is 2.x's own text for it).
pub(crate) fn model_message(locale: &str, field: &str, code: &str) -> String {
    let keys = [format!("activerecord.errors.models.bots/signal.attributes.{field}.{code}"), format!("activerecord.errors.models.bots/signal.{code}"),
                format!("activerecord.errors.models.bot.attributes.{field}.{code}"), format!("activerecord.errors.models.bot.{code}"),
                format!("activerecord.errors.messages.{code}"), format!("errors.attributes.{field}.{code}"), format!("errors.messages.{code}")];
    keys.iter().map(|key| i18n::text(locale, key, &[])).find(|found| !found.starts_with("Translation missing:"))
        .unwrap_or_else(|| format!("Translation missing. Options considered were:\n{}", keys.iter().map(|key| format!("- {locale}.{key}")).collect::<Vec<_>>().join("\n")))
}

fn error(field: &str, message: String) -> FieldError { FieldError { field: field.into(), message } }

/// Whether the bot is a signal bot of this user's (any status): the actions route to this module for it.
pub fn is_signal(c: &Connection, owner: i64, id: i64) -> Result<bool, WebError> {
    let class: Option<Option<String>> = c.query_row("SELECT type FROM bots WHERE id = ?1 AND user_id = ?2", [id, owner], |r| r.get(0)).optional()?;
    Ok(class.flatten().as_deref() == Some(SIGNAL_TYPE))
}

/// The signal writes whose parameters a JSON body carries, as 2.x parses one for any route: a rule's update and a Resolve.
pub fn reads_json(path: &str, method: &axum::http::Method) -> bool {
    let Some((bot, rest)) = path.strip_prefix("/bots/").and_then(|rest| rest.split_once('/')) else { return false };
    if super::id_from_path(bot).is_none() { return false; }
    match (method.as_str(), rest.split_once('/')) {
        ("PATCH", Some(("bot_signals", rule))) => super::id_from_path(rule).is_some(),
        ("POST", None) => rest == "signal_resolution",
        _ => false,
    }
}

/// Bots::Botable#set_bot for a signal bot, and `bot::refusal` for what this build serves.
fn owned(c: &Connection, app: &App, owner: i64, id: i64, locale: &str) -> Result<Result<Bot, Answer>, WebError> {
    let status: Option<i64> = c.query_row("SELECT status FROM bots WHERE id = ?1 AND user_id = ?2 AND type = ?3", (id, owner, SIGNAL_TYPE), |r| r.get(0)).optional()?;
    match status {
        None => return Ok(Err(Answer::Missing)),
        Some(3) => return Ok(Err(Answer::Missing)),
        Some(_) => {}
    }
    let (provider, _) = bots::market_data(c, app)?;
    if let Some(reason) = super::refusal(c, id, provider, For::Settings)? { return Ok(Err(Answer::Unported(reason))); }
    Ok(Bot::find(c, owner, id, For::Page, locale)?.ok_or(Answer::Missing))
}

/// What a write left for the pages to refuse: any refusal of the bot as it now is.
pub(crate) fn refused_after(c: &Connection, app: &App, id: i64) -> Result<Option<&'static str>, WebError> {
    let (provider, _) = bots::market_data(c, app)?;
    super::refusal(c, id, provider, For::Page)
}

/// bots/signals/_settings, as a stream replacing the column.
fn settings_stream(c: &Connection, ctx: &Ctx, csrf: &str, bot: &Bot, base_url: &str) -> Result<String, WebError> {
    let hide = ctx.user().is_some_and(|user| user.hide_balances);
    Ok(turbo::stream("replace", "settings", &format!("{}\n", signal::column(c, ctx, csrf, bot, hide, base_url)?)))
}

/// `request.base_url`, which a rule's webhook URL starts with.
fn base_url(app: &App, headers: &HeaderMap) -> String { app.config.request_origin(headers).unwrap_or_default() }

fn finish(ctx: &Ctx, answer: Result<Answer, WebError>) -> Result<Response, WebError> {
    match answer {
        Ok(Answer::Missing) => Ok(page::not_found(ctx)),
        Ok(Answer::NotFound) => Ok(layout::missing()),
        Ok(Answer::BadRequest) => Ok(layout::bad_request()),
        Ok(Answer::RecordInvalid) => Err(WebError::RecordInvalid),
        Ok(Answer::Unported(reason)) => Ok(layout::refused(ctx, reason)),
        Ok(Answer::Done(response)) => Ok(response),
        Err(e) => layout::or_refused(ctx, e),
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Rules: Bots::BotSignalsController.

/// The rule action, and the rule it names.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RuleOp { Create, Update(i64), Destroy(i64) }

/// SecureRandom.urlsafe_base64(32), drawn again while another rule holds it (BotSignal#generate_token).
pub(crate) fn new_token(c: &Connection) -> Result<String, WebError> { draw_token(c, rand::random) }

fn draw_token(c: &Connection, mut draw: impl FnMut() -> [u8; 32]) -> Result<String, WebError> {
    loop {
        let token = URL_SAFE_NO_PAD.encode(draw());
        let taken: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM bot_signals WHERE token = ?1)", [&token], |r| r.get(0))?;
        if !taken { return Ok(token); }
    }
}

/// ActiveModel::Type::Boolean#cast of a submitted value: nil for a blank text.
pub(crate) fn boolean(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(b) => Some(*b),
        Value::Null => None,
        Value::String(s) if s.is_empty() => None,
        Value::String(s) => Some(!["0", "f", "F", "false", "FALSE", "off", "OFF"].contains(&s.as_str())),
        Value::Number(n) => Some(n.as_f64() != Some(0.0)),
        _ => Some(true),
    }
}

/// What `@signal.update!(signal_params)` assigns to an enum (ActiveRecord::Enum::EnumType#cast and #assert_valid_value): a
/// name, or a value its mapping holds (`has_value?` is `==`, so a JSON 1 or 1.0, never the text "1"); a blank (nil, false,
/// a blank text) is nil; anything else raises ArgumentError on assignment.
enum Cast { Absent, Value(i64), Blank, Raises }

fn enum_value(fields: &Map<String, Value>, key: &str, names: [&str; 2]) -> Cast {
    match fields.get(key) {
        None | Some(Value::Array(_) | Value::Object(_)) => Cast::Absent,
        Some(Value::Null | Value::Bool(false)) => Cast::Blank,
        Some(Value::String(s)) if s.trim().is_empty() => Cast::Blank,
        Some(Value::String(s)) => names.iter().position(|name| *name == s.as_str()).map_or(Cast::Raises, |i| Cast::Value(i as i64)),
        Some(Value::Number(n)) => match n.as_f64() { Some(v) if v == 0.0 || v == 1.0 => Cast::Value(v as i64), _ => Cast::Raises },
        Some(Value::Bool(true)) => Cast::Raises,
    }
}

fn rule_inner(c: &Connection, ctx: &Ctx, owner: i64, id: i64, op: RuleOp, params: &ActionParams, base_url: &str) -> Result<Answer, WebError> {
    let tx = model::immediate(c)?;
    let mut ctx = ctx.clone();
    ctx.now = ctx.app.now();
    let bot = match owned(&tx, &ctx.app, owner, id, ctx.locale)? { Ok(bot) => bot, Err(answer) => return Ok(answer) };
    let csrf = ctx.csrf_token();
    // refuse_while_running (2.x R8b): a stale tab's rule write on a running bot changes nothing.
    if bot.working() {
        let body = alert(i18n::text(ctx.locale, "errors.bots.signal_locked_while_running", &[]))? + &settings_stream(&tx, &ctx, &csrf, &bot, base_url)?;
        return Ok(Answer::Done(action_view::response(body, true)));
    }
    let now = crate::codec::format_time(ctx.now);
    let found = match op { RuleOp::Update(rule) | RuleOp::Destroy(rule) => bot.signals.iter().find(|r| r.id == rule).cloned(), RuleOp::Create => None };
    let mut changed = true;
    let mut settings_answer = true;
    match op {
        RuleOp::Create => {
            let token = new_token(&tx)?;
            tx.execute("INSERT INTO bot_signals (bot_id, direction, amount_type, amount, enabled, token, last_triggered_at, created_at, updated_at) \
                        VALUES (?1, 0, 0, '100.0', 1, ?2, NULL, ?3, ?3)", (id, &token, &now))?;
        }
        RuleOp::Update(_) => {
            let Some(current) = found.clone() else { return Ok(Answer::NotFound) };
            let Some(fields) = params.value().get("bot_signal").and_then(Value::as_object).filter(|f| !f.is_empty()).cloned() else { return Ok(Answer::BadRequest) };
            let mut sets: Vec<(&str, rusqlite::types::Value)> = vec![];
            let (mut sell, mut on) = (current.sell, current.enabled);
            let mut percentage = current.percentage;
            let mut amount = Some(current.amount.clone());
            let mut amount_text = None;
            let casts = [("direction", ["buy", "sell"]), ("amount_type", ["fixed", "percentage"])].map(|(key, names)| (key, enum_value(&fields, key, names)));
            // Every attribute is assigned before any is validated: an unknown value raises first.
            if let Some((key, _)) = casts.iter().find(|(_, cast)| matches!(cast, Cast::Raises)) {
                return Err(WebError::Config(format!("bot_signals {}: {key} is not one 2.x knows", current.id)));
            }
            let mut null_amount_type = false;
            for (key, cast) in casts {
                match cast {
                    Cast::Absent | Cast::Raises => {}
                    // validates :direction, presence.
                    Cast::Blank if key == "direction" => return Ok(Answer::RecordInvalid),
                    // No validation reads a nil amount_type (`percentage?` is false); its NOT NULL column refuses the save.
                    Cast::Blank => { percentage = false; null_amount_type = true; }
                    Cast::Value(v) => {
                        let old = if key == "direction" { &mut sell } else { &mut percentage };
                        if (v == 1) != *old { *old = v == 1; sets.push((key, v.into())); }
                    }
                }
            }
            if let Some(value) = fields.get("amount").filter(|v| !v.is_array() && !v.is_object()) {
                let text = match value { Value::String(s) => s.trim().to_string(), Value::Null => String::new(), other => other.to_string() };
                amount = BigDec::parse(&text).ok();
                amount_text = Some(text);
            }
            // validates :amount, presence, numericality > 0, and <= 100 for a percentage.
            let Some(new_amount) = amount.filter(|a| a.is_positive() && (!percentage || *a <= BigDec::from_i64(100))) else { return Ok(Answer::RecordInvalid) };
            if null_amount_type { return Err(WebError::Config(format!("bot_signals {}: amount_type may not be null", current.id))); }
            if amount_text.is_some() && new_amount != current.amount { sets.push(("amount", new_amount.to_s_f().into())); }
            if let Some(value) = fields.get("enabled").filter(|v| !v.is_array() && !v.is_object()) {
                let Some(enabled) = boolean(value) else { return Err(WebError::Config(format!("bot_signals {}: enabled may not be null", current.id))) };
                on = enabled;
                if enabled != current.enabled { sets.push(("enabled", enabled.into())); }
            } else { settings_answer = false; }
            // A page drawn before the bot moved to an exchange that only buys: no sell rule is made or switched on there.
            if bot.buys_only() && sell && (on || !current.sell) { return Ok(Answer::RecordInvalid); }
            changed = !sets.is_empty();
            if changed {
                let columns = sets.iter().enumerate().map(|(i, (column, _))| format!("{column} = ?{}", i + 1)).collect::<Vec<_>>().join(", ");
                let mut values: Vec<rusqlite::types::Value> = sets.into_iter().map(|(_, v)| v).collect();
                values.push(now.clone().into());
                values.push(current.id.into());
                let n = values.len();
                tx.execute(&format!("UPDATE bot_signals SET {columns}, updated_at = ?{} WHERE id = ?{n}", n - 1), rusqlite::params_from_iter(values))?;
            }
        }
        RuleOp::Destroy(_) => {
            let Some(current) = found.clone() else { return Ok(Answer::NotFound) };
            let hidden = current.sell && bot.buys_only();
            if bot.signals.len() <= 1 || !hidden && bot.shown_rules().count() <= 1 {
                return Ok(Answer::Done(action_view::response(alert(i18n::text(ctx.locale, "errors.bots.signal_minimum", &[]))?, true)));
            }
            tx.execute("DELETE FROM bot_signals WHERE id = ?1", [current.id])?;
        }
    }
    if changed {
        if let Err(refusal) = eligibility::guard(&tx, &ctx.app.cipher, Some(id)) {
            let body = alert(i18n::text(ctx.locale, "engine.write_refused", &[("reason", Arg::Text(&refusal.reason()))]))?;
            tx.rollback()?;
            return Ok(Answer::Done(action_view::response(body, true)));
        }
        if let Some(reason) = refused_after(&tx, &ctx.app, id)? { return Ok(Answer::Unported(reason)); }
    }
    // render_settings ends with wash_sale_prompt_stream; an update that sets no `enabled` answers with it alone, else `head :ok`.
    let prompt = super::wash::prompt_stream(&tx, &ctx, &csrf, owner, id)?;
    let response = if settings_answer {
        let bot = Bot::find(&tx, owner, id, For::Page, ctx.locale)?.ok_or(WebError::Config("the rule's bot disappeared".into()))?;
        action_view::response(settings_stream(&tx, &ctx, &csrf, &bot, base_url)? + &prompt.unwrap_or_default(), false)
    } else if let Some(prompt) = prompt { action_view::response(prompt, false) } else { head_ok() };
    // Nothing to wake the engine for: a call names its rule, and the engine reads the rule when it runs the call.
    tx.commit()?;
    Ok(Answer::Done(response))
}

async fn rule_write(app: App, ctx: Ctx, segment: String, rule: Option<String>, op: fn(i64) -> RuleOp, headers: HeaderMap) -> Result<Response, WebError> {
    let Some(user) = ctx.user().cloned() else { return Ok(auth::unauthenticated(&ctx)) };
    let Some(id) = super::id_from_path(&segment) else { return Ok(page::not_found(&ctx)) };
    let op = match rule { Some(text) => match super::id_from_path(&text) { Some(rule) => op(rule), None => return Ok(layout::missing()) }, None => op(0) };
    let params = match ActionParams::parse(&ctx.params) { Ok(p) => p, Err(e) => return Ok(e.status().into_response()) };
    let (view, url) = (ctx.clone(), base_url(&app, &headers));
    let answer = app.db(move |c| rule_inner(c, &view, user.id, id, op, &params, &url)).await;
    finish(&ctx, answer)
}

/// POST /bots/:bot_id/bot_signals: a buy rule for 100.
pub async fn create_rule(State(app): State<App>, Extension(ctx): Extension<Ctx>, Path(segment): Path<String>, headers: HeaderMap) -> Result<Response, WebError> {
    rule_write(app, ctx, segment, None, |_| RuleOp::Create, headers).await
}

/// PATCH /bots/:bot_id/bot_signals/:id.
pub async fn update_rule(State(app): State<App>, Extension(ctx): Extension<Ctx>, Path((segment, rule)): Path<(String, String)>, headers: HeaderMap) -> Result<Response, WebError> {
    rule_write(app, ctx, segment, Some(rule), RuleOp::Update, headers).await
}

/// DELETE /bots/:bot_id/bot_signals/:id: never the last rule.
pub async fn destroy_rule(State(app): State<App>, Extension(ctx): Extension<Ctx>, Path((segment, rule)): Path<(String, String)>, headers: HeaderMap) -> Result<Response, WebError> {
    rule_write(app, ctx, segment, Some(rule), RuleOp::Destroy, headers).await
}

// ---------------------------------------------------------------------------------------------------------------------
// Resolve: Bots::SignalResolutionsController and Bots::Signal#resolve_unresolved_placement!.

enum Resolved { Lifted(Vec<(String, String)>), Stale, Refused(String), Other(Answer) }

/// POST /bots/:bot_id/signal_resolution with `marker_id`: the user says they checked the venue. The marker it names is
/// lifted, with its activity line, and nothing is written to the ledger (plan §R12, the rows 2.x has). A marker this
/// build's engine left beside its own unsettled order is the engine's recovery to settle, so that Resolve changes nothing
/// either (named divergence: the placed / not-placed choice of §R12's last rows has no form yet).
pub async fn resolve(State(app): State<App>, Extension(ctx): Extension<Ctx>, Path(segment): Path<String>, headers: HeaderMap) -> Result<Response, WebError> {
    let Some(user) = ctx.user().cloned() else { return Ok(auth::unauthenticated(&ctx)) };
    let Some(id) = super::id_from_path(&segment) else { return Ok(layout::missing()) };
    let params = match ActionParams::parse(&ctx.params) { Ok(p) => p, Err(e) => return Ok(e.status().into_response()) };
    // `params[:marker_id].to_s`.
    let marker_id = match params.value().get("marker_id") { None | Some(Value::Null) => String::new(), Some(Value::String(s)) => s.clone(), Some(other) => other.to_string() };
    let inner = app.clone();
    let owner = user.clone();
    let outcome = app.db(move |c| -> Result<Resolved, WebError> {
        let tx = model::immediate(c)?;
        let transient: Option<String> = tx.query_row("SELECT transient_data FROM bots WHERE id = ?1 AND user_id = ?2 AND type = ?3", (id, owner.id, SIGNAL_TYPE), |r| r.get(0)).optional()?;
        let Some(transient) = transient else { return Ok(Resolved::Other(Answer::NotFound)) };
        let (provider, _) = bots::market_data(&tx, &inner)?;
        if let Some(reason) = super::refusal(&tx, id, provider, For::Settings)? { return Ok(Resolved::Other(Answer::Unported(reason))); }
        let transient: Value = serde_json::from_str(&transient).unwrap_or(Value::Null);
        let marker = transient.get(crate::engine::signal::MARKER_KEY).and_then(Value::as_object);
        let engine_owns = transient.get("rust_placement").is_some_and(|v| !v.is_null());
        if marker_id.is_empty() || engine_owns || marker.and_then(|m| m.get("id")).and_then(Value::as_str) != Some(marker_id.as_str()) { return Ok(Resolved::Stale); }
        tx.execute(&format!("UPDATE bots SET transient_data = json_remove(transient_data, '$.{}') WHERE id = ?1", crate::engine::signal::MARKER_KEY), [id])?;
        model::log_activity(&tx, id, "signal_placement_resolved", Level::Info, json!({ "user_id": owner.id, "marker_id": marker_id }), inner.now())?;
        if let Err(refusal) = eligibility::guard(&tx, &inner.cipher, Some(id)) {
            tx.rollback()?;
            return Ok(Resolved::Refused(refusal.reason()));
        }
        // Bots::Signal#broadcast_unresolved_placement, in the owner's language, without a form token.
        let seen = super::live::owner_ctx(&inner, owner.clone());
        let broadcast = Bot::find(&tx, owner.id, id, For::Page, seen.locale)?
            .map(|bot| signal::unresolved_broadcast(&tx, &seen, &bot).map(|html| (page::page_stream(&bot), html))).transpose()?;
        tx.commit()?;
        Ok(Resolved::Lifted(broadcast.into_iter().collect()))
    }).await;
    let fallback = ctx.path(&format!("/bots/{id}"));
    let back = |kind: &str, text: String| {
        flash::set(&ctx.session, kind, text);
        layout::redirect(StatusCode::FOUND, &layout::back(&app.config, &headers).unwrap_or(fallback.clone()))
    };
    match outcome {
        Ok(Resolved::Lifted(broadcasts)) => {
            app.wake_engine();
            for (stream, html) in broadcasts { app.hub.broadcast(&stream, &html); }
            Ok(back(flash::NOTICE, i18n::text(ctx.locale, "bot.signal.resolved", &[])))
        }
        Ok(Resolved::Stale) => Ok(back(flash::ALERT, i18n::text(ctx.locale, "bot.signal.resolution_stale", &[]))),
        Ok(Resolved::Refused(reason)) => Ok(back(flash::ALERT, i18n::text(ctx.locale, "engine.write_refused", &[("reason", Arg::Text(&reason))]))),
        Ok(Resolved::Other(answer)) => finish(&ctx, Ok(answer)),
        Err(e) => layout::or_refused(&ctx, e),
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Settings: BotsController#update through Bot::SettingsForm.save.

/// bots/update.turbo_stream: the name, the settings column, the venue menu, both status widgets and the flash.
fn update_streams(c: &Connection, ctx: &Ctx, csrf: &str, bot: &Bot, flash: &str, base_url: &str, owner: i64) -> Result<String, WebError> {
    let (_, configured) = bots::market_data(c, &ctx.app)?;
    let state = status::render(c, ctx, csrf, bot, configured)?;
    Ok(turbo::stream("update", &bot.dom_id("label"), &i18n::escape(&bot.label))
        + "\n" + &settings_stream(c, ctx, csrf, bot, base_url)?
        + "\n" + &turbo::stream("replace", "exchange_select", page::exchange_select(c, ctx, csrf, bot, owner)?.trim_end())
        + "\n" + &action_view::bar_streams(bot, &state)
        + "\n" + &action_view::button_streams(bot, &state)
        + "\n" + flash + "\n"
        // bots/update.turbo_stream.erb ends with wash_sale_prompt_stream (a signal bot's question is its rules', which a settings
        // save does not write).
        + &super::wash::prompt_stream(c, ctx, csrf, owner, bot.id)?.map(|stream| stream + "\n").unwrap_or_default())
}

/// What the settings writer decided. Its rows are written in the caller's transaction, which commits only `Saved`.
enum Core {
    Answer(Answer),
    /// The model's errors, and the bot to draw: as assigned (from the rows the write would leave), or as stored.
    Invalid { errors: Vec<FieldError>, shown: Bot },
    /// The engine's guard refused the save: its reason, and the bot as assigned.
    Refused { reason: String, shown: Bot },
    Saved { bot: Bot, changed: bool },
    /// Another exchange posted alone with 2+ live accounts (§4.2): which one.
    Ambiguous(String),
}

/// The settings a signal bot's rules keep in its row: the PATCH writes these keys only.
fn rule_key(key: &str) -> bool { key.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') }

/// Bot::SettingsForm.save on a signal bot, for the page (`fields`: what its forms post) and for BotApi (what it turns its
/// dialect into): `label.presence`, `exchange_id`, Bots::Signal#parse_params (`presence&.to_i`, nils dropped), and the rules
/// this build runs on it (D-SIG-CONDITIONS, D-SIG-CAP) through the settings form's parser and its save callbacks
/// (draft::parse_fields, Draft::save_effects). `zone`: the caller's, which the rules' *_enabled_at are stamped in (UTC on
/// the web).
fn settings_core(tx: &Connection, ctx: &Ctx, owner: i64, bot: &Bot, fields: &Map<String, Value>, zone: Option<&str>) -> Result<Core, WebError> {
    let id = bot.id;
    let text = |key: &str| fields.get(key).map(|v| match v { Value::String(s) => s.clone(), Value::Null => String::new(), other => other.to_string() });
    let label = text("label").filter(|l| !l.trim().is_empty());
    let exchange_id = match text("exchange_id") {
        None => None,
        Some(t) => match t.trim().parse::<i64>() { Ok(e) => Some(e), Err(_) => return Ok(Core::Answer(Answer::Unported("an exchange id this build does not read"))) },
    };
    // A null account_id is no account, as on the DCA and index path.
    let posted_account = match fields.get("account_id").filter(|v| !v.is_null()).and(text("account_id")) {
        None => None,
        Some(t) => match t.trim().parse::<i64>() { Ok(a) => Some(a), Err(_) => return Ok(Core::Answer(Answer::Unported("an exchange that does not exist"))) },
    };
    // #710 (PLAN-710-6 §4.3): one resolver before anything is written; a foreign, removed or mismatched account is a 404.
    let switch = crate::identity::pick_switch(tx, owner, id, exchange_id, posted_account)?;
    let account = match &switch {
        crate::identity::Switch::NotFound => return Ok(Core::Answer(Answer::NotFound)),
        crate::identity::Switch::Ambiguous(list) => {
            let name: String = tx.query_row("SELECT coalesce(name, '') FROM exchanges WHERE id = ?1", [exchange_id.unwrap_or(0)], |r| r.get(0)).optional()?.unwrap_or_default();
            return Ok(Core::Ambiguous(crate::identity::Pick::required(&name, list)));
        }
        crate::identity::Switch::To(a) => Some(*a),
        crate::identity::Switch::Keep => None,
    };
    let exchange_id = account.map(|a| a.exchange_id).or(exchange_id);
    let account_changed = match account { Some(a) => crate::identity::Account::of_bot(tx, id)? != Some(a), None => false };
    let mut assets = Map::new();
    for key in ["base_asset_id", "quote_asset_id"] {
        if let Some(value) = fields.get(key).filter(|v| crate::web::bot_api::present(v)) {
            let Some(n) = crate::web::bot_api::to_i(value) else { return Ok(Core::Answer(Answer::Unported("an asset id this build does not read"))) };
            assets.insert(key.into(), json!(n));
        }
    }
    let new_exchange = match exchange_id {
        Some(e) if e != bot.exchange.id => {
            let name: Option<Option<String>> = tx.query_row("SELECT name FROM exchanges WHERE id = ?1", [e], |r| r.get(0)).optional()?;
            let Some(name) = name else { return Ok(Core::Answer(Answer::Unported("an exchange that does not exist"))) };
            Some((e, name.unwrap_or_default()))
        }
        _ => None,
    };
    let asset_changed = |key: &str| assets.get(key).is_some_and(|v| bot.settings.get(key) != Some(v));
    let assets_changed = asset_changed("base_asset_id") || asset_changed("quote_asset_id");
    let label_changed = label.as_ref().is_some_and(|l| *l != bot.label || bot.label_unsaved);
    let id_of = |key: &str| assets.get(key).or(bot.settings.get(key)).and_then(Value::as_i64);
    let exchange = new_exchange.as_ref().map_or((bot.exchange.id, bot.exchange.label().plain()), |e| e.clone());
    // The :update validations, in 2.x's order.
    let mut errors = vec![];
    if !matches!(bot.status, BotStatus::Stopped | BotStatus::Deleted | BotStatus::Archived) && (new_exchange.is_some() || assets_changed) && !listed(tx, exchange.0, id_of("base_asset_id"), id_of("quote_asset_id"))? {
        errors.push(error("exchange", i18n::text(ctx.locale, "errors.bots.exchange_asset_mismatch", &[("exchange_name", Arg::Text(&exchange.1))])));
    }
    let mut unknown_quote = false;
    for key in ["base_asset_id", "quote_asset_id"] {
        let exists: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM assets WHERE id IS ?1)", [id_of(key)], |r| r.get(0))?;
        if !exists { errors.push(error(key, model_message(ctx.locale, key, "invalid"))); if key == "quote_asset_id" { unknown_quote = true; } }
    }
    if assets_changed && bot.has_orders {
        for key in ["base_asset_id", "quote_asset_id"].into_iter().filter(|key| asset_changed(key)) { errors.push(error(key, model_message(ctx.locale, key, "unchangeable"))); }
    }
    // A move cancels the orders it leaves in the bot (below); a reversal's cancels go out through the bot's own account.
    if (new_exchange.is_some() || account_changed) && crate::engine::reversal::barred(&crate::engine::model::load_bot(tx, id)?) {
        errors.push(error("exchange", i18n::text(ctx.locale, "errors.bots.exchange_change_busy", &[])));
    }
    // D-SIG-CONDITIONS / D-SIG-CAP: the rules, parsed, validated and called back as a basket's are.
    let (raw, raw_transient): (String, String) = tx.query_row("SELECT settings, transient_data FROM bots WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let mut draft = Draft::from_bot(bot.clone());
    draft.raw_settings = super::object(&raw, "bots.settings")?;
    draft.raw_transient = super::object(&raw_transient, "bots.transient_data")?;
    draft.candidate.settings.clone_from(&draft.raw_settings);
    draft.callback_zone = zone.map(str::to_string);
    draft.parse_signal(fields, ctx.now)?;
    if let Some((e, _)) = &new_exchange { draft.candidate.exchange.class = tx.query_row("SELECT coalesce(type, '') FROM exchanges WHERE id = ?1", [e], |r| r.get(0))?; }
    draft.switch_off_unsupported(fields);
    let buys_only = draft.candidate.buys_only();
    draft.validate_signal(tx, ctx.locale)?;
    errors.extend(draft.errors.iter().cloned());
    let effects = draft.save_effects(tx, ctx.now)?;
    let settings_changed = assets_changed || !effects.settings.set.is_empty() || !effects.settings.remove.is_empty();
    let transient_changed = !effects.transient.set.is_empty() || !effects.transient.remove.is_empty();
    let now = crate::codec::format_time(ctx.now);
    let write = |tx: &Connection| -> Result<(), WebError> {
        if let Some(label) = label.as_ref().filter(|_| label_changed) { tx.execute("UPDATE bots SET label = ?1 WHERE id = ?2", (label, id))?; }
        if let Some((e, _)) = &new_exchange {
            tx.execute("UPDATE bots SET exchange_id = ?1 WHERE id = ?2", (e, id))?;
            // Its page shows no sell rule there, and the engine refuses one that is on.
            if buys_only { tx.execute("UPDATE bot_signals SET enabled = 0, updated_at = ?1 WHERE bot_id = ?2 AND direction = 1 AND enabled = 1", (&now, id))?; }
        }
        // #710: on the posted account, or its new exchange's number 1; what it placed keeps its own account, and its waiting
        // orders there are cancelled in the bot (engine::polling::left_orders).
        if new_exchange.is_some() || account_changed {
            let dest = match account { Some(a) => a, None => crate::identity::Account::first(tx, owner, exchange.0)? };
            crate::engine::polling::left_orders(tx, &[id], dest, ctx.now)?;
            crate::identity::place_bot(tx, id, owner, exchange.0, account, ctx.now)?;
        }
        for (key, value) in assets.iter().filter(|(key, _)| asset_changed(key)) {
            tx.execute("UPDATE bots SET settings = json_set(settings, ?1, json(?2)) WHERE id = ?3", (format!("$.{key}"), value.to_string(), id))?;
        }
        for (column, changes) in [("settings", &effects.settings), ("transient_data", &effects.transient)] {
            for (key, value) in changes.set.iter().filter(|(key, _)| rule_key(key)) {
                tx.execute(&format!("UPDATE bots SET {column} = json_set({column}, ?1, json(?2)) WHERE id = ?3"), (format!("$.{key}"), value.to_string(), id))?;
            }
            for key in changes.remove.iter().filter(|key| rule_key(key)) {
                tx.execute(&format!("UPDATE bots SET {column} = json_remove({column}, ?1) WHERE id = ?2"), (format!("$.{key}"), id))?;
            }
        }
        // D-INFO-SIDE: refresh the status line of each rule and side whose inputs changed.
        for (rule, fields) in [
            ("price_limit", &["", "_value_condition", "_range_lower_bound", "_range_upper_bound"][..]),
            ("price_drop_limit", &["", "_time_window_condition"][..]),
            ("moving_average_limit", &["_value_condition", "_in_ma_type", "_in_timeframe", "_in_period"][..]),
            ("indicator_limit", &["ed", "_value_condition", "_in_indicator", "_in_timeframe"][..]),
        ] {
            for selling in [false, true] {
                let prefix = format!("{}{rule}", if selling { "sell_" } else { "" });
                if effects.settings.set.keys().any(|key| key.strip_prefix(&prefix).is_some_and(|rest| fields.contains(&rest))) {
                    crate::engine::conditions::forget_info(tx, id, rule, crate::engine::conditions::side_of(selling))?;
                }
            }
        }
        if settings_changed { tx.execute("UPDATE bots SET settings_changed_at = ?1 WHERE id = ?2", (&now, id))?; }
        if label_changed || new_exchange.is_some() || account_changed || settings_changed || transient_changed { tx.execute("UPDATE bots SET updated_at = ?1 WHERE id = ?2", (&now, id))?; }
        Ok(())
    };
    let shown = |tx: &Connection| -> Result<Bot, WebError> {
        let mut bot = Bot::find(tx, owner, id, For::Page, ctx.locale)?.ok_or(WebError::Config("the bot disappeared".into()))?;
        if let Some(label) = &label { bot.label = label.clone(); }
        Ok(bot)
    };
    if !errors.is_empty() {
        // An exchange or quote that does not exist cannot be drawn: the bot as stored, with the refusal in the flash.
        // Otherwise the bot as assigned, drawn from the rows the write would have left (rolled back).
        let shown = if unknown_quote { bot.clone() } else { write(tx)?; shown(tx)? };
        return Ok(Core::Invalid { errors, shown });
    }
    write(tx)?;
    let changed = label_changed || new_exchange.is_some() || account_changed || settings_changed || transient_changed;
    if changed {
        if let Err(refusal) = eligibility::guard(tx, &ctx.app.cipher, Some(id)) { return Ok(Core::Refused { reason: refusal.reason(), shown: shown(tx)? }); }
        if let Some(reason) = refused_after(tx, &ctx.app, id)? { return Ok(Core::Answer(Answer::Unported(reason))); }
    }
    Ok(Core::Saved { bot: shown(tx)?, changed })
}

fn settings_inner(c: &Connection, ctx: &Ctx, owner: i64, id: i64, params: &ActionParams, base_url: &str) -> Result<Answer, WebError> {
    let tx = model::immediate(c)?;
    let mut ctx = ctx.clone();
    ctx.now = ctx.app.now();
    let bot = match owned(&tx, &ctx.app, owner, id, ctx.locale)? { Ok(bot) => bot, Err(answer) => return Ok(answer) };
    let Ok(Value::Object(fields)) = params.permitted(Kind::Signal) else { return Ok(Answer::BadRequest) };
    let csrf = ctx.csrf_token();
    let refused = |tx: rusqlite::Transaction<'_>, shown: &Bot, flash: String| -> Result<Answer, WebError> {
        let body = update_streams(&tx, &ctx, &csrf, shown, &flash, base_url, owner)?;
        tx.rollback()?;
        Ok(Answer::Done(action_view::response(body, true)))
    };
    match settings_core(&tx, &ctx, owner, &bot, &fields, None)? {
        Core::Answer(answer) => Ok(answer),
        Core::Invalid { errors, shown } => refused(tx, &shown, alert(sentence(&errors))?),
        Core::Ambiguous(message) => refused(tx, &bot, alert(message)?),
        Core::Refused { reason, shown } => refused(tx, &shown, alert(i18n::text(ctx.locale, "engine.write_refused", &[("reason", Arg::Text(&reason))]))?),
        Core::Saved { bot, changed } => {
            let body = update_streams(&tx, &ctx, &csrf, &bot, &turbo::prepend_flash(flash::render(&[])?.trim_end()), base_url, owner)?;
            tx.commit()?;
            if changed { ctx.app.wake_engine(); }
            Ok(Answer::Done(action_view::response(body, false)))
        }
    }
}

/// BotApi::Bots::UpdateSettings on a signal bot (MCP's update_bot_settings, REST's PATCH): its dialect turned into what the
/// page posts (mcp_input::posted), then the page's own writer (settings_core). 2.x's signal bot takes its name and its
/// venue; here also the rules this build runs on it.
pub fn settings_service(c: &Connection, ctx: &Ctx, owner: i64, id: i64, submitted: &ActionParams) -> Result<Outcome<Shown>, WebError> {
    let tx = model::immediate(c)?;
    let mut ctx = ctx.clone();
    ctx.now = ctx.app.now();
    let failed = |failure: Failure| Ok(Outcome::Invalid(Shown { data: Value::Null, text: failure.message.clone() }, failure));
    let (provider, _) = bots::market_data(&tx, &ctx.app)?;
    if let Some(reason) = super::refusal(&tx, id, provider, For::Settings)? { return Ok(Outcome::Unported(reason)); }
    let Some(bot) = Bot::find(&tx, owner, id, For::Page, ctx.locale)? else { return Ok(Outcome::Missing) };
    let zone: String = tx.query_row("SELECT time_zone FROM users WHERE id = ?1", [owner], |r| r.get(0))?;
    let Ok(arguments) = submitted.permitted(Kind::Signal) else { return Ok(Outcome::Missing) };
    let mut draft = super::draft::Draft::from_bot(bot.clone());
    let form = match super::mcp_input::posted(&mut draft, &arguments) {
        Ok(form) => form,
        Err(super::mcp_input::InputOutcome::Refused(failure)) => return failed(failure),
        Err(_) => return failed(Failure::invalid("bot_save_failed", super::mcp_input::full_messages(&draft.errors))),
    };
    let updated: Vec<String> = form.keys().cloned().collect();
    match settings_core(&tx, &ctx, owner, &bot, &form, Some(&zone))? {
        Core::Answer(Answer::Unported(reason)) => Ok(Outcome::Unported(reason)),
        Core::Answer(_) => Ok(Outcome::Missing),
        Core::Invalid { errors, .. } => {
            tx.rollback()?;
            let message = format!("Failed to update bot: {}", super::mcp_input::full_messages(&errors));
            let text = if errors.first().is_some_and(|e| e.field == "base") { super::mcp_input::full_messages(&errors) } else { message.clone() };
            Ok(Outcome::Invalid(Shown { data: Value::Null, text }, Failure::invalid("bot_save_failed", message)))
        }
        Core::Ambiguous(message) => { tx.rollback()?; failed(Failure::invalid("account_required", message)) }
        Core::Refused { reason, .. } => { tx.rollback()?; Ok(Outcome::GuardRefused(Shown { data: Value::Null, text: crate::web::bot_api::refused(&reason) })) }
        Core::Saved { bot, changed } => {
            let shown = Shown { data: json!({ "id": id, "label": bot.label, "updated": updated }), text: format!("Bot '{}' settings updated: {}.", bot.label, updated.join(", ")) };
            tx.commit()?;
            if !changed { return Ok(Outcome::NoChange(shown)); }
            ctx.app.wake_engine();
            Ok(Outcome::Committed(shown))
        }
    }
}

/// `exchange.tickers.available.trading_enabled.exists?(base_asset:, quote_asset:)`.
fn listed(c: &Connection, exchange: i64, base: Option<i64>, quote: Option<i64>) -> Result<bool, WebError> {
    Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM tickers WHERE exchange_id = ?1 AND available = 1 AND trading_enabled = 1 AND base_asset_id IS ?2 AND quote_asset_id IS ?3)",
                   (exchange, base, quote), |r| r.get(0))?)
}

// ---------------------------------------------------------------------------------------------------------------------
// Lifecycle: Bots::Signal#start, #stop, #delete; Bot#archive, #unarchive; Automation::Executable#destroy.

/// `valid?(:start)` with the status assigned `scheduled`: Bot's archived and key checks, Bot::AssetConfigurable's venue
/// check (always run in the :start context) and Bots::Signal's ticker check, in 2.x's order.
fn start_errors(c: &Connection, locale: &str, bot: &Bot) -> Result<Vec<FieldError>, WebError> {
    let mut errors = vec![];
    if bot.status == BotStatus::Archived { errors.push(error("status", i18n::text(locale, "errors.bots.archived", &[]))); }
    if !bot.api_key_correct() { errors.push(error("base", i18n::text(locale, "engine.api_key_not_ready", &[]))); }
    let id = |key: &str| bot.settings.get(key).and_then(Value::as_i64);
    if !listed(c, bot.exchange.id, id("base_asset_id"), id("quote_asset_id"))? {
        errors.push(error("exchange", i18n::text(locale, "errors.bots.exchange_asset_mismatch", &[("exchange_name", Arg::Text(&bot.exchange.label().plain()))])));
    }
    if signal::start_blocked(bot) {
        // On Bot::AssetConfigurable's `base_asset` and `quote_asset` (full_messages: "Base asset is invalid").
        for (attribute, key) in [("base_asset", "base_asset_id"), ("quote_asset", "quote_asset_id")] { errors.push(error(attribute, model_message(locale, key, "invalid"))); }
    }
    // D-SIG-CAP: Bot::QuoteAmountLimitable#validate_quote_amount_limit_not_reached, as a basket's start runs it.
    match super::start::amount_limit(c, bot)? {
        Some(limit) if limit.left.is_none() => errors.push(error("settings", model_message(locale, "settings", "quote_amount_spent_unknown"))),
        Some(limit) if limit.reached => errors.push(error("settings", model_message(locale, "settings", "quote_amount_limit_reached"))),
        _ => {}
    }
    Ok(errors)
}

/// One lifecycle write, as the model makes it: refused with the model's errors, refused by the engine's guard, or
/// written (with the broadcasts each status change sends, Bot's after_update_commit callbacks).
enum Life { Invalid(Vec<FieldError>), Refused(String), Written { broadcasts: Vec<(String, String)>, changed: bool } }

/// `update(...)` of the status columns: only what differs is written, and updated_at with it; a status change is
/// broadcast as Bot's callbacks broadcast it (`heard`: the context the owner's pages hear it in).
fn save(c: &Connection, heard: &Ctx, owner: i64, id: i64, status: BotStatus, stopped_at: bool, out: &mut Vec<(String, String)>) -> Result<bool, WebError> {
    let now = crate::codec::format_time(heard.now);
    let (old, old_stopped, old_key): (i64, Option<String>, Option<String>) = c.query_row("SELECT status, stopped_at, stop_message_key FROM bots WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let moved = old != status as i64;
    let changed = moved || (stopped_at && (old_stopped.as_deref() != Some(now.as_str()) || old_key.is_some()));
    if !changed { return Ok(false); }
    c.execute("UPDATE bots SET status = ?1, updated_at = ?2 WHERE id = ?3", (status as i64, &now, id))?;
    if stopped_at { c.execute("UPDATE bots SET stopped_at = ?1, stop_message_key = NULL WHERE id = ?2", (&now, id))?; }
    if moved {
        let bot = Bot::find(c, owner, id, For::Page, heard.locale)?.ok_or(WebError::Config("the bot disappeared".into()))?;
        let (_, configured) = bots::market_data(c, &heard.app)?;
        let state = status::broadcast(c, heard, &bot, configured)?;
        let stream = format!("user_{owner}:bot_updates");
        out.extend(action_view::bar_broadcasts(&stream, &bot, &state));
        out.extend(action_view::button_broadcasts(&stream, &bot, &state));
    }
    Ok(true)
}

/// Bots::Signal#stop: nothing on an archived bot; otherwise stopped now, with its line. Whether it wrote.
fn stop(c: &Connection, heard: &Ctx, owner: i64, bot: &Bot, out: &mut Vec<(String, String)>) -> Result<bool, WebError> {
    if bot.status == BotStatus::Archived { return Ok(false); }
    save(c, heard, owner, bot.id, BotStatus::Stopped, true, out)?;
    model::log_activity(c, bot.id, "stopped", Level::Info, json!({}), heard.now)?;
    Ok(true)
}

/// `service`: BotApi's (Bots::Signal#delete stamps stopped_at; the page's destroy does not). `locale`: the answer's, in which
/// the model's errors are worded; `heard`: the owner's, in which the broadcasts are (Bot#with_user_locale).
fn lifecycle_write(c: &Connection, locale: &str, heard: &Ctx, bot: &Bot, action: Action, fresh: bool, service: bool) -> Result<Life, WebError> {
    let owner = heard.user().ok_or(WebError::Config("a lifecycle write has no owner".into()))?.id;
    let mut out = vec![];
    let now = heard.now;
    let changed = match action {
        Action::Start => {
            let errors = start_errors(c, locale, bot)?;
            if !errors.is_empty() { return Ok(Life::Invalid(errors)); }
            let stamp = crate::codec::format_time(now);
            let (started, key): (Option<String>, Option<String>) = c.query_row("SELECT started_at, stop_message_key FROM bots WHERE id = ?1", [bot.id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            if fresh && started.as_deref() != Some(stamp.as_str()) || key.is_some() {
                // A start also ends a takeover's set-aside (engine::set_aside::KEY).
                c.execute("UPDATE bots SET started_at = CASE WHEN ?1 THEN ?2 ELSE started_at END, stop_message_key = NULL, \
                           transient_data = json_remove(transient_data, '$.rust_set_aside'), updated_at = ?2 WHERE id = ?3", (fresh, &stamp, bot.id))?;
            }
            save(c, heard, owner, bot.id, BotStatus::Scheduled, false, &mut out)?;
            model::log_activity(c, bot.id, "started", Level::Info, json!({ "start_fresh": fresh }), now)?;
            true
        }
        Action::Stop => stop(c, heard, owner, bot, &mut out)?,
        Action::Archive => {
            if bot.status != BotStatus::Archived {
                // valid_as_archived?: the :update validations; only the asset ids can fail on a bot whose settings are not changing.
                let mut errors = vec![];
                for key in ["base_asset_id", "quote_asset_id"] {
                    let exists: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM assets WHERE id IS ?1)", [bot.settings.get(key).and_then(Value::as_i64)], |r| r.get(0))?;
                    if !exists { errors.push(error(key, model_message(locale, key, "invalid"))); }
                }
                if !errors.is_empty() { return Ok(Life::Invalid(errors)); }
                stop(c, heard, owner, bot, &mut out)? | save(c, heard, owner, bot.id, BotStatus::Archived, false, &mut out)?
            } else { false }
        }
        Action::Unarchive => bot.status == BotStatus::Archived && save(c, heard, owner, bot.id, BotStatus::Stopped, false, &mut out)?,
        Action::Delete => {
            save(c, heard, owner, bot.id, BotStatus::Deleted, false, &mut out)?;
            if service { c.execute("UPDATE bots SET stopped_at = ?1 WHERE id = ?2", (crate::codec::format_time(now), bot.id))?; }
            true
        }
    };
    // STOP only reduces activity (as for every bot): the guard judges the others.
    if action != Action::Stop {
        if let Err(refusal) = eligibility::guard(c, &heard.app.cipher, Some(bot.id)) { return Ok(Life::Refused(refusal.reason())); }
    }
    Ok(Life::Written { broadcasts: out, changed })
}

/// The insert of a new Bots::Signal and its rules (each with a token of its own), on `c` inside the caller's write transaction,
/// in `created`: Automation::Labelable's name (the given one, else the base's name, else "New bot"), Bot#assign_position.
/// The wizard saves its session's rules; the API none. Returns the new bot's id.
#[allow(clippy::too_many_arguments)]
pub fn insert_created(c: &Connection, owner: i64, exchange: i64, account: Option<crate::identity::Account>, settings: &Value, label: Option<&str>, rules: &[NewRule], locale: &str, now: chrono::DateTime<chrono::Utc>) -> Result<i64, WebError> {
    let at = crate::codec::format_time(now);
    let base = settings.get("base_asset_id").and_then(Value::as_i64);
    let label = match label.filter(|l| !crate::v2::blank(l)) {
        Some(label) => label.to_string(),
        None => {
            let name: Option<String> = c.query_row("SELECT name FROM assets WHERE id = ?1", [base], |r| r.get(0)).optional()?.flatten();
            name.filter(|n| !crate::v2::blank(n)).unwrap_or_else(|| i18n::text(locale, "bot.new", &[]))
        }
    };
    let position: i64 = c.query_row("SELECT COALESCE(MAX(position), 0) + 1 FROM bots WHERE user_id = ?1", [owner], |r| r.get(0))?;
    c.execute("INSERT INTO bots (user_id, exchange_id, type, status, label, position, settings, transient_data, settings_changed_at, created_at, updated_at) \
               VALUES (?1, ?2, ?3, 0, ?4, ?5, ?6, '{}', ?7, ?7, ?7)",
              rusqlite::params![owner, exchange, model::SIGNAL_TYPE, label, position, settings.to_string(), at])?;
    let id = c.last_insert_rowid();
    // #710: on its exchange's number 1 (the wizard, REST and MCP name no other account before slice 7).
    crate::identity::place_bot(c, id, owner, exchange, account, now)?;
    for rule in rules {
        c.execute("INSERT INTO bot_signals (bot_id, direction, amount_type, amount, enabled, token, last_triggered_at, created_at, updated_at) \
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?7)",
                  rusqlite::params![id, rule.sell as i64, rule.percentage as i64, rule.amount, rule.enabled, new_token(c)?, at])?;
    }
    Ok(id)
}

/// A rule `insert_created` saves: validated already, its amount as 2.x stores it.
pub struct NewRule { pub sell: bool, pub percentage: bool, pub amount: String, pub enabled: bool }

/// What starting a bot the wizard has just saved came to (Bots::Wizard::CreatesController#create: `save && start(start_fresh: true)`).
pub enum Started {
    /// Started: what the owner's open pages hear once the caller commits.
    Yes(Vec<(String, String)>),
    /// The model refused the start (its errors, in the order they were added): the wizard keeps the saved bot, not
    /// started, and says them as a sentence; the API keeps nothing and says them as full messages.
    Invalid(Vec<FieldError>),
    /// The engine's guard refused the start: nothing of the save may stay.
    Refused(String),
}

/// Bots::Signal#start(start_fresh: true) on the bot `id` the caller saved in its own transaction `c`, in `ctx`'s language;
/// the broadcasts are in the owner's (Bot#with_user_locale).
pub fn start_created(c: &Connection, ctx: &Ctx, owner: i64, id: i64) -> Result<Started, WebError> {
    let bot = Bot::find(c, owner, id, For::Page, ctx.locale)?.ok_or(WebError::Config("the saved bot disappeared".into()))?;
    let mut heard = super::live::owner_ctx(&ctx.app, ctx.user().cloned().ok_or(WebError::Config("a wizard save has no user".into()))?);
    heard.now = ctx.now;
    Ok(match lifecycle_write(c, ctx.locale, &heard, &bot, Action::Start, true, false)? {
        Life::Invalid(errors) => Started::Invalid(errors),
        Life::Refused(reason) => Started::Refused(i18n::text(ctx.locale, "engine.write_refused", &[("reason", Arg::Text(&reason))])),
        Life::Written { broadcasts, .. } => Started::Yes(broadcasts),
    })
}

fn web_lifecycle(c: &Connection, ctx: &Ctx, owner: i64, id: i64, action: Action, params: &ActionParams, base_url: &str) -> Result<Answer, WebError> {
    let tx = if matches!(action, Action::Stop | Action::Archive | Action::Delete) { model::immediate_retry_busy(c)? } else { model::immediate(c)? };
    let mut ctx = ctx.clone();
    ctx.now = ctx.app.now();
    let bot = match owned(&tx, &ctx.app, owner, id, ctx.locale)? { Ok(bot) => bot, Err(answer) => return Ok(answer) };
    let refuse = |text: String| -> Result<Answer, WebError> { Ok(Answer::Done(action_view::response(alert(text)?, true))) };
    // Bots::StartsController reads the flag before Bot#start (the wash-sale question is `bot::refusal`'s).
    let fresh = if action == Action::Start {
        match params.start_fresh() { Ok(fresh) => fresh, Err(_) => return refuse(i18n::text(ctx.locale, "engine.invalid_start_fresh", &[])) }
    } else { true };
    // Bot#with_user_locale: the owner's open pages hear the change in the owner's language; the answer keeps the request's.
    let mut heard = super::live::owner_ctx(&ctx.app, ctx.user().cloned().ok_or(WebError::Config("a lifecycle write has no user".into()))?);
    heard.now = ctx.now;
    let (written, changed) = match lifecycle_write(&tx, ctx.locale, &heard, &bot, action, fresh, false)? {
        Life::Invalid(errors) => return refuse(sentence(&errors)),
        Life::Refused(reason) => return refuse(i18n::text(ctx.locale, "engine.write_refused", &[("reason", Arg::Text(&reason))])),
        Life::Written { broadcasts, changed } => (broadcasts, changed),
    };
    let csrf = ctx.csrf_token();
    let (_, configured) = bots::market_data(&tx, &ctx.app)?;
    let after = Bot::find(&tx, owner, id, For::Page, ctx.locale)?.ok_or(WebError::Config("the bot disappeared".into()))?;
    let body = match action {
        Action::Delete => {
            let label = after.label.clone();
            flash::set(&ctx.session, flash::NOTICE, i18n::text(ctx.locale, "errors.bots.destroy_success", &[("bot_label", Arg::Text(&label))]));
            turbo::redirect(&ctx.path("/bots"))
        }
        Action::Unarchive => turbo::refresh().into(),
        Action::Archive => action_view::archived_streams(&tx, &ctx, &csrf, &after, configured, owner)? + "\n",
        Action::Start | Action::Stop => {
            // A Stop always commits (as action_view::lifecycle_response): a fragment that cannot be drawn, this bot's or another
            // bot's button, becomes a refresh, never an error that rolls the Stop back.
            let drawn = (|| -> Result<Option<String>, WebError> {
                let body = settings_stream(&tx, &ctx, &csrf, &after, base_url)? + "\n"
                    + &turbo::stream("replace", "exchange_select", page::exchange_select(&tx, &ctx, &csrf, &after, owner)?.trim_end());
                if action == Action::Stop { return Ok(action_view::all_buttons(&tx, &ctx, &csrf, owner, configured)?.map(|buttons| body + &buttons)); }
                Ok(Some(body))
            })();
            let body: String = match drawn {
                Ok(Some(body)) => body,
                Ok(None) => turbo::refresh().into(),
                Err(_) if action == Action::Stop => turbo::refresh().into(),
                Err(e) => return Err(e),
            };
            body + "\n"
        }
    };
    tx.commit()?;
    if changed { ctx.app.wake_engine(); }
    for (stream, html) in written { ctx.app.hub.broadcast(&stream, &html); }
    Ok(Answer::Done(action_view::response(body, false)))
}

/// A signal bot's settings (`action` None) or lifecycle write from the page (bot::actions).
pub async fn web_action(app: App, ctx: Ctx, owner: i64, id: i64, action: Option<Action>, params: ActionParams, headers: &HeaderMap) -> Result<Response, WebError> {
    let (view, url) = (ctx.clone(), base_url(&app, headers));
    let answer = app.db(move |c| match action {
        Some(action) => web_lifecycle(c, &view, owner, id, action, &params, &url),
        None => settings_inner(c, &view, owner, id, &params, &url),
    }).await;
    finish(&ctx, answer)
}

/// BotApi's Start, Stop, Archive, Unarchive and Delete on a signal bot: its refusals, then the model's write. `heard`:
/// the owner's language, in which their open pages hear the change.
pub fn service(c: &Connection, ctx: &Ctx, heard: &Ctx, owner: i64, id: i64, action: Action, submitted: &ActionParams) -> Result<Outcome<Shown>, WebError> {
    let tx = if matches!(action, Action::Stop | Action::Archive | Action::Delete) { model::immediate_retry_busy(c)? } else { model::immediate(c)? };
    let row: Option<(String, i64)> = tx.query_row("SELECT COALESCE(label, ''), status FROM bots WHERE id = ?1 AND user_id = ?2 AND status <> 3 AND type = ?3", (id, owner, SIGNAL_TYPE),
                                                  |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    let Some((label, status)) = row else { return Ok(Outcome::Missing) };
    let status = BotStatus::from_i64(status).ok_or(WebError::Config(format!("bot {id}: status {status}")))?;
    let name = crate::web::mcp::tools::STATUSES.get(status as usize).copied().unwrap_or("");
    let failed = |failure: Failure| Ok(Outcome::Invalid(Shown { data: Value::Null, text: failure.message.clone() }, failure));
    let working = matches!(status, BotStatus::Scheduled | BotStatus::Executing | BotStatus::Retrying | BotStatus::Waiting);
    let mut fresh = true;
    if action == Action::Start {
        // BotApi::Bots::Start.wash_sale_question_owed?: an unanswered question and a rule that sells (Bots::Signal#sell_capable?).
        if super::wash::due(&tx, owner, id, ctx.now)? == Some(super::wash::Due::Question) {
            return failed(Failure::invalid("wash_sale_question_owed", i18n::text(ctx.locale, "engine.wash_sale_question_owed", &[("label", Arg::Text(&label))])));
        }
        match submitted.start_fresh() { Ok(f) => fresh = f, Err(_) => return failed(Failure::invalid("invalid_start_fresh", i18n::text(ctx.locale, "engine.invalid_start_fresh", &[]))) }
    }
    let conflict = match action {
        Action::Stop if !working => Some(("bot_not_running", format!("Bot '{label}' is not running ({name})."))),
        Action::Start if working => Some(("bot_already_running", format!("Bot '{label}' is already running ({name})."))),
        Action::Archive if status == BotStatus::Archived => Some(("bot_archived", format!("Bot '{label}' is already archived."))),
        Action::Unarchive if status != BotStatus::Archived => Some(("bot_not_archived", format!("Bot '{label}' is not archived."))),
        _ => None,
    };
    if let Some((code, message)) = conflict { return failed(Failure::conflict(code, message)); }
    let (provider, _) = bots::market_data(&tx, &ctx.app)?;
    if let Some(reason) = super::refusal(&tx, id, provider, For::Settings)? { return Ok(Outcome::Unported(reason)); }
    let Some(bot) = Bot::find(&tx, owner, id, For::Page, ctx.locale)? else { return Ok(Outcome::Missing) };
    let mut heard = heard.clone();
    heard.now = ctx.now;
    let broadcasts = match lifecycle_write(&tx, ctx.locale, &heard, &bot, action, fresh, true)? {
        Life::Invalid(errors) => return failed(write::model_failure(action, &label, &errors)),
        Life::Refused(reason) => return Ok(Outcome::GuardRefused(Shown { data: Value::Null, text: crate::web::bot_api::refused(&reason) })),
        Life::Written { broadcasts, .. } => broadcasts,
    };
    let text = match action {
        Action::Stop => format!("Bot '{label}' stopped.{}", if write::orders_may_execute(&tx, id)? { " Orders already sent to the exchange may still execute." } else { "" }),
        Action::Archive => format!("Bot '{label}' archived."),
        Action::Unarchive => format!("Bot '{label}' reactivated (stopped)."),
        Action::Delete => format!("Bot '{label}' deleted."),
        Action::Start => format!("Bot '{label}' started successfully."),
    };
    let status: usize = tx.query_row("SELECT status FROM bots WHERE id = ?1", [id], |r| r.get(0))?;
    let data = json!({"id": id, "label": label, "status": crate::web::mcp::tools::STATUSES.get(status).copied().unwrap_or("")});
    tx.commit()?;
    ctx.app.wake_engine();
    for (stream, html) in broadcasts { ctx.app.hub.broadcast(&stream, &html); }
    Ok(Outcome::Committed(Shown { data, text }))
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;

    /// A drawn token another rule holds is drawn again; each is 43 URL-safe characters (32 bytes, unpadded).
    #[test]
    fn a_taken_token_is_drawn_again() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE bot_signals (token TEXT)").unwrap();
        let taken = super::URL_SAFE_NO_PAD.encode([7u8; 32]);
        c.execute("INSERT INTO bot_signals VALUES (?1)", [&taken]).unwrap();
        let mut draws = vec![[9u8; 32], [7u8; 32]];
        let token = super::draw_token(&c, || draws.pop().unwrap()).unwrap();
        assert_eq!(token, super::URL_SAFE_NO_PAD.encode([9u8; 32]));
        assert!(draws.is_empty(), "the taken token was drawn first");
        assert_eq!(token.len(), 43);
    }

    /// EnumType#cast and #assert_valid_value: a name or a mapped value (2.x's `==`: 1 and 1.0) assigns, a blank (nil,
    /// false, "  ") is nil, and anything else raises, the text "1" and `true` among them.
    #[test]
    fn a_rule_enum_takes_a_name_or_a_mapped_number() {
        use super::Cast;
        let cast = |value: serde_json::Value| match super::enum_value(&serde_json::json!({ "direction": value }).as_object().unwrap().clone(), "direction", ["buy", "sell"]) {
            Cast::Absent => "absent".to_string(), Cast::Value(v) => v.to_string(), Cast::Blank => "blank".into(), Cast::Raises => "raises".into(),
        };
        use serde_json::json;
        for (value, expected) in [(json!("buy"), "0"), (json!("sell"), "1"), (json!(0), "0"), (json!(1), "1"), (json!(1.0), "1"), (json!(-0.0), "0"),
                                  (json!(null), "blank"), (json!(false), "blank"), (json!(""), "blank"), (json!("  "), "blank"),
                                  (json!("1"), "raises"), (json!("0"), "raises"), (json!("Buy"), "raises"), (json!(2), "raises"), (json!(0.5), "raises"),
                                  (json!(true), "raises"), (json!([1]), "absent"), (json!({}), "absent")] {
            assert_eq!(cast(value.clone()), expected, "{value}");
        }
    }
}
