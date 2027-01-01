//! An order whose reply was lost and which recovery did not find: the bot waits, and its page asks the owner what became of
//! it. The answer is only filed here, bound to the order the page showed (its client order id and account); the engine
//! carries it out between sends and checks both again (placement::settle_answered). No request to an exchange is made here.
use axum::{extract::{Extension, Path, State}, http::StatusCode, response::{IntoResponse, Response}};
use rusqlite::{Connection, OptionalExtension};
use crate::engine::{eligibility, model, placement::{self, Answer}};
use crate::web::{auth, flash, format, i18n::{self, escape, Arg}, layout::{self, Ctx}, turbo, App, WebError};
use super::Bot;

/// The element the question lives in; nothing at all is printed while nothing is asked.
const ID: &str = "unknown_order";

/// The question, or that its answer is being carried out; "" when the bot has no such order. `csrf`: the page's token, or
/// "" for a broadcast (Turbo sends the page's own in its header).
pub fn notice(c: &Connection, ctx: &Ctx, csrf: &str, bot: &Bot, zone: &str) -> Result<String, WebError> {
    let Some(raw) = bot.transient.get("rust_placement").filter(|v| v.is_object()) else { return Ok(String::new()) };
    let Some((order, waiting)) = placement::asked(c, &model::load_bot(c, bot.id)?, ctx.now)? else { return Ok(String::new()) };
    let exchange = bot.exchange.label().plain();
    let base: String = c.query_row("SELECT coalesce(a.symbol, t.base) FROM tickers t LEFT JOIN assets a ON a.id = t.base_asset_id WHERE t.id = ?1", [raw["ticker_id"].as_i64()], |r| r.get(0)).optional()?.unwrap_or_default();
    let at = crate::codec::optional_time(raw.get("at")).map_err(|e| super::data(format!("{e:?}")))?.unwrap_or(ctx.now);
    let time = format!("{} {}", format::table_date(at, zone), format::table_clock(at, zone, ctx.locale));
    let t = |key: &str| escape(&i18n::text(ctx.locale, &format!("bot.unknown_order.{key}"), &[("exchange", Arg::Text(&exchange)), ("base", Arg::Text(&base)), ("time", Arg::Text(&time))]));
    let question = t(if raw["side"] == "sell" { "sell" } else { "buy" });
    if waiting {
        return Ok(format!("<div id=\"{ID}\" class=\"widget redeploy-prompt\">\n<span class=\"text-error\">{question}</span>\n<span class=\"text-inactive\" role=\"status\">{}</span>\n</div>\n", t("checking")));
    }
    let action = escape(&ctx.path(&format!("/bots/{}/unknown_order", bot.id)));
    let token = if csrf.is_empty() { String::new() } else { format!("<input type=\"hidden\" name=\"authenticity_token\" value=\"{}\" />", escape(csrf)) };
    let bound = format!("<input type=\"hidden\" name=\"order\" value=\"{}\" /><input type=\"hidden\" name=\"account\" value=\"{}\" />{token}",
                        escape(&order.cl_ord_id), order.account_id.map(|id| id.to_string()).unwrap_or_default());
    Ok(format!("<div id=\"{ID}\" class=\"widget redeploy-prompt\">\n<span class=\"text-error\">{question}</span>\n\
        <form class=\"button_to\" style=\"display: flex; gap: 0.5rem\" method=\"post\" action=\"{action}\"><input class=\"rinput rinput--outline rinput--text\" type=\"text\" name=\"order_id\" required=\"required\" maxlength=\"100\" autocomplete=\"off\" placeholder=\"{id}\" aria-label=\"{id}\" />\
        <button class=\"rbutton rbutton--secondary\" type=\"submit\">{}</button>{bound}</form>\n\
        <form class=\"button_to\" data-turbo-confirm=\"{}\" method=\"post\" action=\"{action}\"><button class=\"rbutton rbutton--danger\" type=\"submit\">{}</button><input type=\"hidden\" name=\"not_placed\" value=\"1\" />{bound}</form>\n</div>\n",
        t("placed"), t("confirm"), t("not_placed"), id = t("order_id")))
}

/// EngineEvent::OrderAnswered on the bot's own page: the question goes, and comes back when its answer settled nothing.
pub fn streams(c: &Connection, ctx: &Ctx, bot: &Bot, zone: &str) -> Result<Vec<(String, String)>, WebError> {
    let page = super::page::page_stream(bot);
    let mut out = vec![(page.clone(), turbo::stream("remove", ID, ""))];
    let notice = notice(c, ctx, "", bot, zone)?;
    if !notice.is_empty() { out.push((page, turbo::stream("before", &bot.dom_id("columns"), &notice))); }
    Ok(out)
}

enum Filed { Missing, Blank, Stale, Refused(String), Queued }

/// POST /bots/:id/unknown_order with `order` and `account` (what the page showed) and `order_id`, or `not_placed=1`.
pub async fn answer(State(app): State<App>, Extension(ctx): Extension<Ctx>, Path(segment): Path<String>) -> Result<Response, WebError> {
    let Some(user) = ctx.user().map(|u| u.id) else { return Ok(auth::unauthenticated(&ctx)) };
    let Some(id) = super::id_from_path(&segment) else { return Ok(super::liquidation::missing(&ctx)) };
    let field = |name: &str| ctx.params.form(name).map(str::trim);
    let account_id = match field("account") { Some("") => None, Some(a) => match a.parse() { Ok(a) => Some(a), Err(_) => return Ok(StatusCode::BAD_REQUEST.into_response()) }, None => return Ok(StatusCode::BAD_REQUEST.into_response()) };
    let order_id = match (field("order_id"), field("not_placed")) { (Some(typed), None) => Some(typed.to_string()), (None, Some("1")) => None, _ => return Ok(StatusCode::BAD_REQUEST.into_response()) };
    let Some(cl_ord_id) = field("order").filter(|o| !o.is_empty()).map(str::to_string) else { return Ok(StatusCode::BAD_REQUEST.into_response()) };
    let blank = order_id.as_ref().is_some_and(|typed| typed.is_empty() || typed.len() > 100);
    let given = Answer { cl_ord_id, account_id, order_id };
    let (inner, now) = (app.clone(), ctx.now);
    let filed = app.db(move |c| -> Result<(String, Filed), WebError> {
        let tx = model::immediate(c)?;
        let venue: Option<String> = crate::identity::with_bot_account("b", |account| tx.query_row(
            &format!("SELECT coalesce({}, '') FROM bots b LEFT JOIN exchanges e ON e.id = b.exchange_id WHERE b.id = ?1 AND b.user_id = ?2 AND b.status <> 3", crate::identity::plain_label_sql("e.name", account)),
            (id, user), |r| r.get(0)).optional())?;
        let Some(venue) = venue else { return Ok((String::new(), Filed::Missing)) };
        if blank { return Ok((venue, Filed::Blank)); }
        if !placement::queue_answer(&tx, id, &given, now)? { return Ok((venue, Filed::Stale)); }
        if let Err(refusal) = eligibility::guard_user(&tx, &inner.cipher, user) { return Ok((venue, Filed::Refused(refusal.reason()))); }
        tx.commit()?;
        Ok((venue, Filed::Queued))
    }).await;
    let (style, text) = match filed {
        Err(e) => return layout::or_refused(&ctx, e),
        Ok((_, Filed::Missing)) => return Ok(super::liquidation::missing(&ctx)),
        Ok((venue, Filed::Blank)) => (flash::ALERT, i18n::text(ctx.locale, "bot.unknown_order.invalid", &[("exchange", Arg::Text(&venue))])),
        Ok((_, Filed::Queued)) => { app.wake_engine(); (flash::NOTICE, i18n::text(ctx.locale, "bot.unknown_order.checking", &[])) }
        Ok((_, Filed::Stale)) => (flash::ALERT, i18n::text(ctx.locale, "bot_activity.events.order_answer_stale", &[])),
        Ok((_, Filed::Refused(reason))) => (flash::ALERT, i18n::text(ctx.locale, "engine.write_refused", &[("reason", Arg::Text(&reason))])),
    };
    flash::set(&ctx.session, style, text);
    Ok(layout::redirect(StatusCode::FOUND, &ctx.path(&format!("/bots/{id}"))))
}
