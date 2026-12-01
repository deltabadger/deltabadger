//! D-ADD-ASSETS: a basket's one "Add assets" sheet, drawn as the wizard's Assets step: the Asset / Index switch, then the
//! asset search (the bot's venue and quote, its members left out) or the Index view (the connect card or the providers with
//! no market data, the sync while the catalogue syncs, else the indexes offered at the bot's venue and quote, its own left
//! out). A pick adds the ingredient at 0 % through the settings writer (`add_asset_id`, `add_index`) and visits the bot; a
//! refusal answers inside the sheet.
use super::{index_groups, index_switch::{self, Switched}, search::{self, Side}, Bot};
use crate::web::{auth, i18n, layout::{self, Ctx, Page}, shell::{self, Shell}, turbo, wizard, App, WebError};
use askama::Template;
use axum::{extract::{Extension, Path, State}, http::{header, StatusCode}, response::{IntoResponse, Response}};
use rusqlite::Connection;

const FIELD: &str = "asset_id";

fn new_path(id: i64) -> String { format!("/bots/{id}/ingredients/new") }
/// The sheet's Index view, where a connect card started from it returns.
pub fn index_view(id: i64) -> String { format!("{}?kind=index", new_path(id)) }

#[derive(Template)]
#[template(path = "bots/ingredients/new.html")]
struct New<'a> {
    v: &'a Ctx, csrf: &'a str, error: Option<String>, switch: String, index: bool, action: String,
    // The Asset view.
    search_url: String, field_name: &'static str, items: Vec<search::Item>, next: Option<(String, String)>,
    // The Index view (wizard/index's partials).
    configured: bool, admin: bool, widget: Option<String>, providers: String, syncing: Option<wizard::index::Syncing>, stocks_url: Option<String>,
    resync_url: String, tiles: Vec<wizard::index::IndexTile>, empty: String,
}

/// What the sheet's GET answers: the sheet, or a lazy page of search results alone.
enum Drawn { Sheet(String), Page(String) }

fn draw(c: &Connection, app: &App, ctx: &Ctx, bot: &Bot, index: bool, error: Option<String>) -> Result<Drawn, WebError> {
    let csrf = ctx.csrf_token();
    let new = new_path(bot.id);
    let pane = wizard::index::pane(c, app, ctx, &csrf, &index_view(bot.id))?;
    let (mut items, mut next, mut tiles, mut empty) = (vec![], None, vec![], String::new());
    if index {
        if pane.configured && pane.syncing.is_none() {
            tiles = wizard::index::listable(c, ctx.locale, index_switch::offered_except(c, ctx, bot.id, &bot.group_ids())?)?;
        }
        let quote = bot.quote_asset.as_ref().and_then(|asset| asset.symbol.clone()).unwrap_or_default();
        empty = i18n::text(ctx.locale, "bot.index_switch.none", &[("exchange", i18n::Arg::Text(&bot.exchange.name)), ("quote", i18n::Arg::Text(&quote))]);
    } else {
        let basket = search::scope(bot);
        let params = &ctx.params;
        let offset = params.query("offset").map_or(0, search::to_i);
        let all = search::filtered_rows(c, &basket, Side::Base, params.query("query"))?;
        let next_offset = offset.saturating_add(search::PAGE_SIZE as i64);
        next = (all.len() as i64 > next_offset).then(|| {
            let query = params.fullpath.split_once('?').map_or("", |(_, query)| query);
            (format!("assets-page-{next_offset}"), format!("{}?{}", params.full_path, search::next_page_query(query, next_offset)))
        });
        let mut rows = search::page_of(all, offset);
        search::attach_exchanges(c, &basket, Side::Base, &mut rows)?;
        items = search::items(rows)?;
        if offset > 0 {
            return Ok(Drawn::Page(search::AssetPage { frame_id: format!("assets-page-{offset}"), field_name: FIELD.into(), items, next }.render()?));
        }
    }
    let wizard::index::Pane { configured, admin, widget, providers, syncing, stocks_url, resync_url } = pane;
    let content = New {
        v: ctx, csrf: &csrf, error, switch: wizard::kind_switch_to(ctx, index, &new)?, index, action: ctx.path(&format!("/bots/{}/ingredients", bot.id)),
        search_url: ctx.path(&new), field_name: FIELD, items, next,
        configured, admin, widget, providers, syncing, stocks_url, resync_url, tiles, empty,
    }.render()?;
    Ok(Drawn::Sheet(format!("<h3 class=\"label\">{}</h3>\n{content}", i18n::escape(&ctx.t("bot.dca_multi_asset.add_assets")))))
}

/// GET /bots/:id/ingredients/new: the sheet over the bot's page (`kind=asset`, the default, or `kind=index`).
pub async fn new(State(app): State<App>, Extension(ctx): Extension<Ctx>, Path(segment): Path<String>) -> Result<Response, WebError> {
    let Some(user) = ctx.user().cloned() else { return Ok(auth::unauthenticated(&ctx)) };
    let Some(id) = super::id_from_path(&segment) else { return Ok(super::page::not_found(&ctx)) };
    let (inner, mut view, owner) = (app.clone(), ctx.clone(), user.clone());
    let result = app.db(move |c| {
        let tx = c.unchecked_transaction()?;
        view.now = inner.now();
        let Some(bot) = index_groups::basket(&tx, owner.id, id, view.locale)? else { return Ok(None) };
        let drawn = match draw(&tx, &inner, &view, &bot, view.params.query("kind") == Some("index"), None)? {
            Drawn::Page(page) => Drawn::Page(page),
            Drawn::Sheet(content) => Drawn::Sheet(wizard::sheet_to(&view, &format!("/bots/{id}"), "", &content)?),
        };
        let shell = Shell::load(&tx, &inner, &owner)?;
        tx.commit()?;
        Ok(Some((drawn, view.csrf_token(), shell)))
    }).await;
    match result {
        Ok(Some((Drawn::Page(page), _, _))) => Ok(([(header::CONTENT_TYPE, "text/html; charset=utf-8")], page).into_response()),
        Ok(Some((Drawn::Sheet(body), csrf, shell))) => shell::application(&ctx, &csrf, &user, &shell, Page { status: StatusCode::OK, body, flash_now: vec![] }),
        Ok(None) => Ok(super::page::not_found(&ctx)),
        Err(e) => layout::or_refused(&ctx, e),
    }
}

/// POST /bots/:id/ingredients: `asset_id` (one the search offers) or `index_category_id` joins the basket at 0 %; done, the
/// bot's page; refused, the sheet again (422) with the reason.
pub async fn create(State(app): State<App>, Extension(ctx): Extension<Ctx>, Path(segment): Path<String>) -> Result<Response, WebError> {
    let Some(user) = ctx.user().cloned() else { return Ok(auth::unauthenticated(&ctx)) };
    let Some(id) = super::id_from_path(&segment) else { return Ok(super::page::not_found(&ctx)) };
    let form = |key: &str| ctx.params.form(key).map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
    let (op, value, asset) = match (form(FIELD), form("index_category_id")) {
        (Some(asset), _) => ("add_asset_id", asset.clone(), Some(search::to_i(&asset))),
        (None, Some(category)) => ("add_index", category, None),
        _ => return Ok(StatusCode::BAD_REQUEST.into_response()),
    };
    let (inner, view) = (app.clone(), ctx.clone());
    let result = app.db(move |c| {
        let Some(bot) = index_groups::basket(c, user.id, id, view.locale)? else { return Ok(None) };
        // The writer adds any asset id: only one the sheet's search offers may join.
        // A member is added by buying it, which a selling basket does not do.
        let switched = if asset.is_some_and(|asset| bot.selling() || !search::offers(c, &search::scope(&bot), Side::Base, asset).unwrap_or(false)) {
            Switched::Refused(i18n::text(view.locale, "errors.bots.index_switch.not_offered", &[]))
        } else {
            index_switch::grouped_ops(c, &view, user.id, id, &[(op, &value)])?
        };
        Ok(Some(match switched {
            Switched::Done => {
                inner.wake_engine();
                inner.figure_service.mark(id);
                super::action_view::response(turbo::redirect(&view.path(&format!("/bots/{id}"))), false)
            }
            Switched::Refused(text) => {
                let Some(bot) = index_groups::basket(c, user.id, id, view.locale)? else { return Ok(None) };
                let Drawn::Sheet(content) = draw(c, &inner, &view, &bot, op == "add_index", Some(text))? else { return Ok(None) };
                super::action_view::response(index_groups::in_sheet(&wizard::sheet_frame("", &content)?), true)
            }
            Switched::Unported(reason) => layout::refused(&view, reason),
            Switched::Missing | Switched::NotIndex => return Ok(None),
        }))
    }).await;
    match result {
        Ok(Some(response)) => Ok(response),
        Ok(None) => Ok(super::page::not_found(&ctx)),
        Err(e) => layout::or_refused(&ctx, e),
    }
}
