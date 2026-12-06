//! The preference writes of SettingsController: the menu's display currency
//! and balance switch, the tracker's cash switch, the account page's advanced-bots switch, and the admin's registration
//! and email-notification settings; and the menu's screen saver (a cookie, D-SCREEN-SAVER).
use super::view;
use crate::{
    codec::format_time,
    sync::wire,
    web::{
        auth::{self, User},
        flash,
        i18n::escape,
        layout::{self, Ctx},
        turbo, App, WebError,
    },
};
use axum::{
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use rusqlite::{Connection, Transaction, TransactionBehavior};

/// The PATCH actions this module answers.
pub const ACTIONS: [&str; 8] = [
    "update_display_currency",
    "update_hide_balances",
    "update_show_cash",
    "update_advanced_bots",
    "update_email_alerts",
    "update_registration",
    "update_email_notifications",
    "update_screen_saver",
];

/// SettingsController::REDACTED: a stored secret as the page shows it; submitted back, it keeps what is stored.
pub(super) const REDACTED: &str = "[redacted]";

fn stream(body: String) -> Response {
    ([(header::CONTENT_TYPE, turbo::CONTENT_TYPE)], body).into_response()
}

/// `redirect_back fallback_location: …, status: :see_other`.
fn back(app: &App, ctx: &Ctx, headers: &HeaderMap, fallback: &str) -> Response {
    let destination = layout::back(&app.config, headers).unwrap_or_else(|| ctx.path(fallback));
    layout::redirect(StatusCode::SEE_OTHER, &destination)
}

/// A save of the user's row as ActiveRecord runs it: `write` changes the candidate (and writes nothing when the value is
/// unchanged), then User#valid? runs on it even when nothing changed. An invalid user is rolled back, and its messages
/// (i18n keys, in the model's order) returned.
fn save(c: &Connection, owner: i64, write: impl FnOnce(&Connection) -> Result<(), WebError>) -> Result<Vec<&'static str>, WebError> {
    let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
    write(&tx)?;
    let errors = crate::web::user::save_errors(&tx, owner)?;
    if errors.is_empty() { tx.commit()?; } else { tx.rollback()?; }
    Ok(errors)
}

/// `update!` of a column: written only when it changes; an invalid user raises ActiveRecord::RecordInvalid.
fn update_bang(c: &Connection, app: &App, user: i64, column: &str, value: &dyn rusqlite::ToSql) -> Result<(), WebError> {
    let errors = save(c, user, |tx| {
        tx.execute(
            &format!("UPDATE users SET {column}=?1,updated_at=?2 WHERE id=?3 AND {column} IS NOT ?1"),
            (value, format_time(app.now()), user),
        )?;
        Ok(())
    })?;
    if errors.is_empty() { Ok(()) } else { Err(WebError::RecordInvalid) }
}

pub async fn write(app: App, ctx: Ctx, headers: HeaderMap) -> Result<Response, WebError> {
    let Some(user) = ctx.user().cloned() else {
        return Ok(auth::unauthenticated(&ctx));
    };
    let action = ctx.params.route_path.rsplit('/').next().unwrap_or("").to_string();
    // AdminOnly#require_admin!: `head :forbidden`.
    if matches!(action.as_str(), "update_registration" | "update_email_notifications") && !user.admin {
        return Ok((StatusCode::FORBIDDEN, [(header::CONTENT_TYPE, "text/html")]).into_response());
    }
    match action.as_str() {
        "update_display_currency" => display_currency(app, ctx, headers, user).await,
        "update_hide_balances" => hide_balances(app, ctx, headers, user).await,
        "update_show_cash" => show_cash(app, ctx, headers, user).await,
        "update_advanced_bots" => advanced_bots(app, ctx, user).await,
        "update_email_alerts" => email_alerts(app, ctx, user).await,
        "update_registration" => registration(app, ctx).await,
        "update_screen_saver" => Ok(screen_saver(&ctx)),
        _ => email_notifications(app, ctx).await,
    }
}

/// `current_user.update(params.require(:user).permit(:display_currency))`: blank is USD, the code is upcased, and it
/// must be one of the five. 3.0: written only with its rate held, then 204 (no notice, no redirect): the page redraws its
/// currency regions itself.
async fn display_currency(app: App, ctx: Ctx, headers: HeaderMap, user: User) -> Result<Response, WebError> {
    if !ctx.params.form.iter().any(|(name, _)| name.starts_with("user[")) {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    }
    // Without the field, permit leaves an empty hash, and `update({})` still validates the user.
    let code = ctx
        .params
        .form("user[display_currency]")
        .map(|value| if crate::v2::blank(value) { "USD".to_string() } else { value.to_uppercase() });
    // A currency the picker offers is written only with its rate held (D-CURRENCY-RATE-FIRST, 3.0): asked now when it is
    // not, so the page drawn next is in it. Without a provider, or without an answer, nothing is written.
    let offered = code.as_deref().filter(|code| crate::web::shell::CURRENCIES.iter().any(|(c, _)| c == code)).map(str::to_string);
    let rate = match &offered { Some(code) => Some(crate::web::tracker::fx::rate_now(&app, code, RATE_WAIT).await?), None => None };
    use crate::web::tracker::fx::Rate;
    let refusal = match &rate { Some(Rate::NoProvider) => Some(false), Some(Rate::Unavailable) => Some(true), _ => None };
    let held_for = match &rate { Some(Rate::Held { identity }) => Some(identity.clone()), _ => None };
    let inner = app.clone();
    let (errors, refused) = app
        .db(move |c| {
            // The provider the rate was held for must still be the one configured when the choice is written.
            let moved = held_for.as_ref().is_some_and(|identity| crate::web::tracker::fx::provider(c).map(|(now, _)| now != *identity).unwrap_or(true));
            let refused = refusal.or(moved.then_some(true));
            let errors = save(c, user.id, |tx| {
                if let Some(code) = code.as_ref().filter(|_| refused.is_none()) {
                    tx.execute(
                        "UPDATE users SET display_currency=?1,updated_at=?2 WHERE id=?3 AND display_currency IS NOT ?1",
                        (code, format_time(inner.now()), user.id),
                    )?;
                }
                Ok(())
            })?;
            Ok((errors, refused))
        })
        .await?;
    if !errors.is_empty() {
        // render_preference_error: `errors.messages.values.flatten.to_sentence`.
        let messages: Vec<String> = errors.iter().map(|key| ctx.t(key)).collect();
        let text = crate::web::bot::draft::sentence(&messages.iter().map(String::as_str).collect::<Vec<_>>(), ctx.locale);
        let markup = flash::render(&flash::take(&ctx.session, &[(flash::ALERT, text)]))?;
        let mut response = stream(turbo::prepend_flash(markup.trim_end()));
        *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
        return Ok(response);
    }
    if let Some(unavailable) = refused {
        // D-CURRENCY-NEEDS-MARKET-DATA: the picker's chip goes back to the stored currency and the toast says why: with
        // the way to connect a provider, or (a provider that gave no rate) to try again later.
        let toast = if unavailable {
            let text = ctx.t("settings.language_and_timezone.currency_rate_unavailable");
            flash::render(&flash::take(&ctx.session, &[(flash::ALERT, text)]))?.trim_end().to_string()
        } else {
            flash::with_action("primary", &ctx.t("settings.language_and_timezone.currency_needs_market_data"), &ctx.t("button.connect"), &ctx.path("/tracker/connect_market_data"))
        };
        let mut response = stream(turbo::prepend_flash(&toast));
        *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
        return Ok(response);
    }
    // A reconnecting page must not be replayed figures drawn in the old currency.
    app.figure_service.forget_latest(user.id);
    // No notice and no redirect (3.0): the page asks for its own currency regions again (currency_switch.js); every
    // other tab of the account redraws.
    app.hub.broadcast(&format!("user_{}:preferences", user.id), &format!("<turbo-stream{} action=\"refresh\"></turbo-stream>", request_id(&headers)));
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// How long a currency switch waits for a rate the install does not hold yet.
const RATE_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// `turbo_stream_refresh_tag(request_id: Turbo.current_request_id)`: the X-Turbo-Request-Id header, when present.
fn request_id(headers: &HeaderMap) -> String {
    headers
        .get("x-turbo-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|id| !crate::v2::blank(id))
        .map_or_else(String::new, |id| format!(" request-id=\"{}\"", escape(id)))
}

/// Stores the submitted state, then `broadcast_refresh_to("user_<id>", :preferences)` — with the submitting page's
/// Turbo request id, so that page does not refresh twice — and back.
async fn hide_balances(app: App, ctx: Ctx, headers: HeaderMap, user: User) -> Result<Response, WebError> {
    let on = ctx.params.form("hide_balances") == Some("1");
    let inner = app.clone();
    app.db(move |c| update_bang(c, &inner, user.id, "hide_balances", &on)).await?;
    app.hub.broadcast(
        &format!("user_{}:preferences", user.id),
        &format!("<turbo-stream{} action=\"refresh\"></turbo-stream>", request_id(&headers)),
    );
    Ok(back(&app, &ctx, &headers, "/bots"))
}

/// D-SCREEN-SAVER: after how many idle minutes the bots list's screen saver starts, or "never". The browser's own choice,
/// like the colour scheme: a `screen_saver` cookie, read by the page's script and by the menu that shows it. Answered by
/// an empty stream, so nothing on the page is drawn again and the menu stays open; anything not offered is a 400.
fn screen_saver(ctx: &Ctx) -> Response {
    let Some(value) = ctx.params.form("screen_saver").filter(|v| layout::SCREEN_SAVER.contains(v)) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let cookie = format!("screen_saver={value}; path=/; max-age=31536000; samesite=lax");
    ([(header::CONTENT_TYPE, turbo::CONTENT_TYPE.to_string()), (header::SET_COOKIE, cookie)], "").into_response()
}

/// `tracker_settings` merged with `show_cash` as submitted; back to the tracker.
async fn show_cash(app: App, ctx: Ctx, headers: HeaderMap, user: User) -> Result<Response, WebError> {
    let on = if ctx.params.form("show_cash") == Some("1") { "true" } else { "false" };
    let inner = app.clone();
    app.db(move |c| {
        let stored: Option<String> = c.query_row("SELECT tracker_settings FROM users WHERE id=?1", [user.id], |r| r.get(0))?;
        let parsed = match stored.as_deref() {
            None => wire::Node::Object(vec![]),
            Some(text) => wire::read(text, &mut wire::Budget(usize::MAX), None)
                .map_err(|_| WebError::Config("users.tracker_settings is not JSON".into()))?,
        };
        let mut members = match parsed {
            wire::Node::Object(members) => members,
            wire::Node::Scalar(s) if s == "null" => vec![],
            // `Array#merge` and friends: 2.x raises.
            _ => return Err(WebError::Config("users.tracker_settings is not an object".into())),
        };
        let value = wire::Node::Scalar(on.into());
        let changed = match members.iter_mut().find(|(key, _)| key == "show_cash") {
            Some((_, old)) if *old == value => false,
            Some((_, old)) => { *old = value; true }
            None => { members.push(("show_cash".into(), value)); true }
        };
        let stored = wire::Node::Object(members).stored();
        let errors = save(c, user.id, |tx| {
            if changed { tx.execute("UPDATE users SET tracker_settings=?1,updated_at=?2 WHERE id=?3", (&stored, format_time(inner.now()), user.id))?; }
            Ok(())
        })?;
        // update!: an invalid user raises.
        if errors.is_empty() { Ok(()) } else { Err(WebError::RecordInvalid) }
    })
    .await?;
    Ok(back(&app, &ctx, &headers, "/tracker"))
}

async fn advanced_bots(app: App, ctx: Ctx, user: User) -> Result<Response, WebError> {
    let on = ctx.params.form("enabled") == Some("1");
    let (inner, v, csrf) = (app.clone(), ctx.clone(), ctx.csrf_token());
    let widget = app
        .db(move |c| {
            update_bang(c, &inner, user.id, "advanced_bots_enabled", &on)?;
            view::advanced(&v, &csrf, on)
        })
        .await?;
    Ok(stream(turbo::stream("replace", "advanced_bots", widget.trim_end())))
}

/// #878: one bot alert email switched on (its opt-out row deleted) or off (written). Anything but a known alert and
/// `enabled` 0 or 1 is a 400 that changes nothing.
async fn email_alerts(app: App, ctx: Ctx, user: User) -> Result<Response, WebError> {
    let alert = ctx.params.form("alert").and_then(|a| crate::engine::notice::ALERTS.into_iter().find(|known| *known == a));
    let on = match ctx.params.form("enabled") { Some("1") => true, Some("0") => false, _ => return Ok(StatusCode::BAD_REQUEST.into_response()) };
    let Some(alert) = alert else { return Ok(StatusCode::BAD_REQUEST.into_response()) };
    let (v, csrf) = (ctx.clone(), ctx.csrf_token());
    let widget = app
        .db(move |c| {
            let sql = if on { "DELETE FROM rust_email_alert_opt_outs WHERE user_id = ?1 AND alert = ?2" } else { "INSERT OR IGNORE INTO rust_email_alert_opt_outs (user_id, alert) VALUES (?1, ?2)" };
            c.execute(sql, rusqlite::params![user.id, alert])?;
            Ok(super::sections::email_alert(&v, &csrf, alert, on))
        })
        .await?;
    Ok(stream(turbo::stream("replace", &format!("email_alert_{alert}"), widget.trim_end())))
}

/// A widget replaced in its frame, and the flash prepended (`flash.now`, when there is a notice).
fn widget_and_flash(ctx: &Ctx, target: &str, widget: &str, notice: Option<&str>) -> Result<Response, WebError> {
    let now: Vec<(&str, String)> = notice.map(|key| (flash::NOTICE, ctx.t(key))).into_iter().collect();
    let markup = flash::render(&flash::take(&ctx.session, &now))?;
    Ok(stream(turbo::stream("replace", target, widget.trim_end()) + &turbo::prepend_flash(markup.trim_end())))
}

async fn registration(app: App, ctx: Ctx) -> Result<Response, WebError> {
    let on = ctx.params.form("registration_open") == Some("1");
    let (inner, v, csrf) = (app.clone(), ctx.clone(), ctx.csrf_token());
    let widget = app
        .db(move |c| {
            crate::app_config::set(c, &inner.cipher, "registration_open", if on { "true" } else { "false" }, inner.now())
                .map_err(WebError::Config)?;
            view::registration(&v, &csrf, on, super::mail::set_up(&inner, c)?)
        })
        .await?;
    widget_and_flash(&ctx, "registration_settings", &widget, Some("settings.registration.updated"))
}

/// A blank provider switches mail off and keeps the credentials; Custom SMTP without a user name and a password opens
/// its form instead; the platform's server needs nothing more. Anything else changes nothing.
async fn email_notifications(app: App, ctx: Ctx) -> Result<Response, WebError> {
    let (inner, v, csrf) = (app.clone(), ctx.clone(), ctx.csrf_token());
    let (widget, notice, registration_row) = app
        .db(move |c| {
            let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
            let (cipher, now) = (&inner.cipher, inner.now());
            let form = |name: &str| v.params.form(name).map(str::to_string);
            let config = |result: Result<(), String>| result.map_err(WebError::Config);
            let mut show_form = false;
            let provider = form("smtp_provider");
            let blank = provider.as_deref().is_none_or(crate::v2::blank);
            let notice = match provider.as_deref() {
                _ if blank => {
                    config(crate::app_config::delete(&tx, "smtp_provider"))?;
                    Some("settings.email_notifications.disabled")
                }
                Some("custom_smtp") => {
                    let kept = |name: &str| -> Result<Option<String>, WebError> {
                        match form(name) {
                            Some(submitted) if submitted == REDACTED => auth::app_config(&tx, cipher, name),
                            submitted => Ok(submitted),
                        }
                    };
                    let (username, password) = (kept("smtp_username")?, kept("smtp_password")?);
                    let present = |value: &Option<String>| value.as_deref().is_some_and(|s| !crate::v2::blank(s));
                    if present(&username) && present(&password) {
                        config(crate::app_config::set(&tx, cipher, "smtp_provider", "custom_smtp", now))?;
                        for (key, value) in [
                            ("smtp_host", form("smtp_host")),
                            ("smtp_port", form("smtp_port")),
                            ("smtp_username", username),
                            ("smtp_password", password),
                        ] {
                            config(crate::app_config::set_nullable(&tx, cipher, key, value.as_deref(), now))?;
                        }
                        Some("settings.email_notifications.updated")
                    } else {
                        config(crate::app_config::delete(&tx, "smtp_provider"))?;
                        show_form = true;
                        None
                    }
                }
                Some("env_smtp") => {
                    config(crate::app_config::set(&tx, cipher, "smtp_provider", "env_smtp", now))?;
                    Some("settings.email_notifications.updated")
                }
                _ => None,
            };
            let widget = view::email(&tx, &inner, &v, &csrf, show_form)?;
            let registration = registration_row(&tx, &inner, &v, &csrf)?;
            tx.commit()?;
            Ok((widget, notice, registration))
        })
        .await?;
    email_answer(&ctx, &widget, notice, registration_row)
}

/// D-NO-MAIL-SAYS-SO: an open registration's row says whether confirmation mail can arrive, so it is redrawn with the mail
/// it depends on. Closed, the row cannot change, and the answer is 2.x's.
fn registration_row(tx: &Connection, app: &App, ctx: &Ctx, csrf: &str) -> Result<Option<String>, WebError> {
    Ok(match auth::app_config(tx, &app.cipher, "registration_open")?.as_deref() {
        Some("true") => Some(view::registration(ctx, csrf, true, super::mail::set_up(app, tx)?)?),
        _ => None,
    })
}

/// SettingsController#disconnect_email (admin only): AppConfig.clear_smtp_settings!, then the mail widget and the notice.
pub async fn disconnect_email(app: App, ctx: Ctx) -> Result<Response, WebError> {
    let Some(user) = ctx.user() else { return Ok(auth::unauthenticated(&ctx)) };
    if !user.admin { return Ok((StatusCode::FORBIDDEN, [(header::CONTENT_TYPE, "text/html")]).into_response()) }
    let (inner, v, csrf) = (app.clone(), ctx.clone(), ctx.csrf_token());
    let (widget, registration) = app
        .db(move |c| {
            let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
            for key in ["smtp_provider", "smtp_username", "smtp_password", "smtp_host", "smtp_port"] {
                crate::app_config::delete(&tx, key).map_err(WebError::Config)?;
            }
            let widget = view::email(&tx, &inner, &v, &csrf, false)?;
            let registration = registration_row(&tx, &inner, &v, &csrf)?;
            tx.commit()?;
            Ok((widget, registration))
        })
        .await?;
    email_answer(&ctx, &widget, Some("settings.email_notifications.disconnected"), registration)
}

/// The mail widget and the flash, with the registration row when it is open (registration_row).
fn email_answer(ctx: &Ctx, widget: &str, notice: Option<&str>, registration_row: Option<String>) -> Result<Response, WebError> {
    let Some(registration) = registration_row else { return widget_and_flash(ctx, "email_notifications", widget, notice) };
    let now: Vec<(&str, String)> = notice.map(|key| (flash::NOTICE, ctx.t(key))).into_iter().collect();
    let markup = flash::render(&flash::take(&ctx.session, &now))?;
    Ok(stream(turbo::stream("replace", "email_notifications", widget.trim_end())
        + &turbo::stream("replace", "registration_settings", registration.trim_end())
        + &turbo::prepend_flash(markup.trim_end())))
}
