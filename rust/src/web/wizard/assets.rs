//! The DCA wizard's asset step (Bots::DcaSingleAssets::PickBuyableAssetsController): the basket is collected here, one asset
//! at a time, and leaves through `advance`. The URL stays in the single namespace; once anything is chosen the later steps
//! are the multi namespace's. Every GET but `new`'s `||= {}` leaves the session alone: Turbo prefetches on hover.
use super::{chips, chosen_ids, current_variant, exchange_id, expired, first_incomplete_after, fresh_start, grouped, index_chosen, steer,
            BotType, Chip, SentenceOf, Step, StepOrder, Variant, EXCHANGE_KEY};
use crate::web::bot::search::{self, AssetPage, Basket, Item, Side};
use crate::web::layout::{self, Ctx, Page};
use crate::web::shell::{self, Shell};
use crate::web::{auth, flash, i18n, App, WebError};
use askama::Template;
use axum::extract::{Extension, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use rusqlite::Connection;
use serde_json::{json, Value};

/// Bots::DcaMultiAsset::MAX_ASSETS.
pub const MAX_ASSETS: usize = 100;
const NEW: &str = "/bots/dca_single_assets/pick_buyable_asset/new";
const FIELD: &str = "bots_dca_single_asset[base_asset_id]";

/// The controller's step_path: the basket's steps are the multi namespace's; an empty basket's exchange and key steps come
/// before any asset, in the single one.
fn step_path(step: Step, basket_empty: bool) -> &'static str {
    match (step, basket_empty) {
        (Step::Currencies | Step::Assets, _) => NEW,
        (Step::Exchange, true) => "/bots/dca_single_assets/pick_exchange/new",
        (Step::Api, true) => "/bots/dca_single_assets/add_api_key/new",
        (Step::Exchange, false) => "/bots/dca_multi_assets/pick_exchange/new",
        (Step::Api, false) => "/bots/dca_multi_assets/add_api_key/new",
        (Step::Spendable, _) => "/bots/dca_multi_assets/pick_spendable_asset/new",
    }
}

/// What the step reads from the session: the chosen Assets in pick order, and the venue the search is narrowed to (none on an
/// asset-first fresh start, D-INDEX-FRESH-START, where a venue left behind is neither shown nor searched against).
struct Chosen { chips: Vec<Chip>, ids: Vec<i64>, variant: Variant, venue: Option<i64>, fresh_start: bool }

fn chosen(c: &Connection, config: Option<&Value>) -> Result<Chosen, WebError> {
    let chips = chips(c, &chosen_ids(config))?;
    let variant = current_variant(config);
    let fresh_start = fresh_start(config, chips.is_empty());
    let ids = chips.iter().map(|chip| chip.id).collect();
    Ok(Chosen { chips, ids, variant, venue: if fresh_start { None } else { exchange_id(config) }, fresh_start })
}

/// The venue in force on the Assets step: none on a fresh start (the Index view narrows by it too).
pub(super) fn venue_in_force(c: &Connection, config: Option<&Value>) -> Result<Option<i64>, WebError> { Ok(chosen(c, config)?.venue) }

impl Chosen {
    /// `search_scope`: before the first pick the blank one-asset bot, then the basket. Neither sees the session's quote.
    /// ponytail: the blank bot's scope is read as an empty basket's, which leaves out a retired venue 2.x's one-pair scope still
    /// lists (Exchange.available, not .tradeable) and a chosen venue no longer available; no install of this build has either.
    fn scope(&self) -> Basket { Basket { exchange_id: self.venue, quote_asset_id: None, base_asset_ids: self.ids.clone() } }
}

/// `eligible_exchanges_for(basket)`: the venues carrying every chosen asset, narrowed to the chosen venue.
fn eligible(c: &Connection, basket: &Basket) -> Result<Vec<crate::web::bot::Exchange>, WebError> {
    let venues = search::available_exchanges(c, &Basket { exchange_id: None, ..basket.clone() }, None)?;
    Ok(venues.into_iter().filter(|venue| basket.exchange_id.is_none_or(|id| id == venue.id)).collect())
}

/// Whether some venue could take the selection: one carrying every asset of `basket` (narrowed to its venue), and, with
/// indexes held (`rows`), admitting them too (grouped::eligible). What Next asks, and what the step warns about before.
fn common_venue(c: &Connection, app: &App, basket: &Basket, rows: &[i64]) -> Result<bool, WebError> {
    if !rows.is_empty() { return Ok(!grouped::admitting(c, app, basket.exchange_id, None, &basket.base_asset_ids, rows, false)?.is_empty()) }
    Ok(!eligible(c, basket)?.is_empty())
}

/// The step's warning: a selection holding something that no venue could take as a whole.
pub(super) fn no_common_warning(c: &Connection, app: &App, ctx: &Ctx, config: Option<&Value>) -> Result<Option<String>, WebError> {
    let chosen = chosen(c, config)?;
    let rows = grouped::mixed_rows(config);
    if chosen.chips.is_empty() && rows.is_empty() { return Ok(None) }
    // The basket Next judges: the session's venue as it is.
    let basket = Basket { exchange_id: exchange_id(config), quote_asset_id: None, base_asset_ids: chosen.ids };
    Ok((!common_venue(c, app, &basket, &rows)?).then(|| ctx.t("bot.dca_multi_asset.no_common_exchange")))
}

#[derive(Template)]
#[template(path = "wizard/pick_buyable_asset.html")]
struct New<'a> {
    v: &'a Ctx,
    csrf: &'a str,
    search: String,
    switch: String,
    next_url: String,
    next_label: String,
    more_label: String,
    chosen: Vec<Chip>,
    /// The selection's indexes (PLAN index-as-ingredient slice 6).
    held: Vec<grouped::Held>,
    remove_url: String,
    remove_title: String,
    no_common_exchange: Option<String>,
    /// Why the list is empty when nothing can join the selection.
    narrowed: Option<String>,
    max_reached: Option<String>,
    search_url: String,
    create_url: String,
    syncing: Option<String>,
    field_name: &'static str,
    items: Vec<Item>,
    next: Option<(String, String)>,
}

/// `prepare_step` and the page: the whole step, or (`render_asset_page`, a lazy frame asking for `offset`) one page of results.
/// D-KIND-IN-URL: `kind=index` (or, with no `kind`, an index in the session) is the Index view instead.
fn page(c: &Connection, app: &App, ctx: &Ctx, config: Option<&Value>, partial_allowed: bool) -> Result<(String, bool), WebError> {
    let index_view = match ctx.params.query("kind") { Some("index") => true, Some("asset") => false, _ => index_chosen(config) };
    if index_view { return Ok((super::index::assets_view(c, app, ctx, config, None)?, false)) }
    let chosen = chosen(c, config)?;
    let held = grouped::held(c, ctx, config)?;
    let full = chosen.chips.len() + held.len() >= MAX_ASSETS;
    let scope = chosen.scope();
    let params = &ctx.params;
    // With an index held, only the assets Next would take beside it (grouped::Room), on the venues it would run on.
    let joinable = if held.is_empty() || full { None } else { grouped::room(c, app, config)?.map(|room| room.assets(c, &chosen.ids)).transpose()? };
    let (rows, offset, next) = if full {
        // The lazy renderer expects an offset even though the capped list has no search page.
        (vec![], 0, None)
    } else {
        let offset = params.query("offset").map_or(0, search::to_i);
        let all = match &joinable {
            Some(joinable) => search::ranked_rows(c, "id IN (SELECT value FROM json_each(?1))", vec![json!(joinable.keys().collect::<Vec<_>>()).to_string().into()], params.query("query"))?,
            None => search::filtered_rows(c, &scope, Side::Base, params.query("query"))?,
        };
        let next_offset = offset.saturating_add(search::PAGE_SIZE as i64);
        let next = (all.len() as i64 > next_offset).then(|| {
            let query = params.fullpath.split_once('?').map_or("", |(_, query)| query);
            (format!("assets-page-{next_offset}"), format!("{}?{}", params.full_path, search::next_page_query(query, next_offset)))
        });
        let mut rows = search::page_of(all, offset);
        match &joinable { Some(joinable) => search::attach_listed(c, joinable, &mut rows)?, None => search::attach_exchanges(c, &scope, Side::Base, &mut rows)? }
        (rows, offset, next)
    };
    let items = search::items(rows)?;
    if partial_allowed && offset > 0 {
        return Ok((AssetPage { frame_id: format!("assets-page-{offset}"), field_name: FIELD.into(), items, next }.render()?, true));
    }
    let csrf = ctx.csrf_token();
    let no_common_exchange = no_common_warning(c, app, ctx, config)?;
    let syncing = (items.is_empty() && chosen.chips.is_empty() && held.is_empty() && chosen.venue.is_some() && params.query("query").is_none_or(crate::v2::blank))
        .then(|| ctx.t("bot.setup.assets_syncing"));
    let exchange = super::exchange_name(c, chosen.venue)?;
    // Nothing can join what is held: say so, and how to get more.
    let narrowed = joinable.as_ref().filter(|joinable| joinable.is_empty()).map(|_| match exchange.as_deref() {
        Some(name) => i18n::t(ctx.locale, "bot.setup.join.no_asset_on", &[("exchange", i18n::Arg::Text(name))]),
        None => ctx.t("bot.setup.join.no_asset"),
    });
    let order = StepOrder::new(BotType::Single, chosen.variant);
    let stacks = grouped::stacks(c, ctx, config)?;
    let steered = steer(ctx, &csrf, SentenceOf { order: &order, step: Step::Currencies, multi: !chosen.chips.is_empty() || !stacks.is_empty(), chips: chips(c, &chosen.ids)?, stacks, exchange }, true)?;
    let body = New {
        v: ctx, csrf: &csrf, search: steered.search, switch: super::kind_switch(ctx, false)?,
        next_url: ctx.path("/bots/dca_single_assets/pick_buyable_asset/advance"), next_label: ctx.t("button.next"), more_label: ctx.t("bot.setup.add_more_assets"),
        remove_url: ctx.path("/bots/dca_single_assets/pick_buyable_asset/remove"), remove_title: ctx.t("bot.dca_multi_asset.remove_asset"),
        no_common_exchange, narrowed,
        max_reached: full.then(|| i18n::t(ctx.locale, "bot.dca_multi_asset.max_assets_reached", &[("max", i18n::Arg::Text("100"))])),
        search_url: ctx.path(NEW), create_url: ctx.path("/bots/dca_single_assets/pick_buyable_asset"), syncing, field_name: FIELD, items, next,
        chosen: chosen.chips, held,
    }.render()?;
    Ok((super::assets_sheet(ctx, &steered.track, &body)?, false))
}

/// The step page, through the layout (or bare, for a lazy page of results).
async fn render(app: &App, ctx: &Ctx, status: StatusCode, partial_allowed: bool) -> Result<Response, WebError> {
    let user = ctx.user().cloned().ok_or_else(|| WebError::Config("the asset step without a user".into()))?;
    let config = ctx.session.lock().bot_config.clone();
    let (inner, view, owner) = (app.clone(), ctx.clone(), user.clone());
    let ((body, partial), shell) = app.db(move |c| Ok((page(c, &inner, &view, config.as_ref(), partial_allowed)?, Shell::load(c, &inner, &owner)?))).await?;
    if partial { return Ok(([(header::CONTENT_TYPE, "text/html; charset=utf-8")], body).into_response()) }
    shell::application(ctx, &ctx.csrf_token(), &user, &shell, Page { status, body, flash_now: vec![] })
}

/// GET .../pick_buyable_asset/new: the one wizard GET that writes (`session[:bot_config] ||= {}`). An earlier step that is not
/// complete (a stale page, a direct URL) sends the browser back to it.
pub async fn new(State(app): State<App>, Extension(ctx): Extension<Ctx>) -> Result<Response, WebError> {
    let Some(user) = ctx.user().cloned() else { return Ok(auth::unauthenticated(&ctx)) };
    let config = ctx.session.lock().bot_config.get_or_insert_with(|| json!({})).clone();
    let back = app.db(move |c| {
        let order = StepOrder::new(BotType::Single, current_variant(Some(&config)));
        let Some(step) = super::prerequisite(c, user.id, Some(&config), &order, Step::Currencies)? else { return Ok(None) };
        Ok(Some(step_path(step, chips(c, &chosen_ids(Some(&config)))?.is_empty())))
    }).await?;
    if let Some(path) = back { return Ok(layout::redirect(StatusCode::FOUND, &ctx.path(path))) }
    render(&app, &ctx, StatusCode::OK, true).await
}

/// `params.require(:bots_dca_single_asset)`: no such field at all is ActionController::ParameterMissing.
fn asset_param(ctx: &Ctx) -> Option<i64> {
    ctx.params.form(FIELD).or_else(|| ctx.params.query(FIELD)).map(search::to_i)
}

/// POST .../pick_buyable_asset: adds one asset and stays. Only an asset the current search scope offers may join; a
/// duplicate and the hundred-and-first are ignored. A first pick needs no session (`||= {}`).
pub async fn create(State(app): State<App>, Extension(ctx): Extension<Ctx>) -> Result<Response, WebError> {
    if ctx.user().is_none() { return Ok(auth::unauthenticated(&ctx)) }
    let Some(id) = asset_param(&ctx) else { return Ok(layout::bad_request()) };
    let config = ctx.session.lock().bot_config.get_or_insert_with(|| json!({})).clone();
    if id == 0 { return render(&app, &ctx, StatusCode::UNPROCESSABLE_ENTITY, false).await }
    let (session, inner) = (ctx.session.clone(), app.clone());
    app.db(move |c| {
        let chosen = chosen(c, Some(&config))?;
        // D-INDEX-JOINS-BASKET: the indexes held stay beside the assets, and count toward the hundred.
        let rows = grouped::held_rows(c, &inner, Some(&config))?;
        if chosen.ids.contains(&id) || chosen.ids.len() + rows.len() >= MAX_ASSETS { return Ok(()) }
        // With an index held, the list's own rule (grouped::Room); else the search scope's.
        let offered = if rows.is_empty() { search::offers(c, &chosen.scope(), Side::Base, id)? }
                      else { grouped::room(c, &inner, Some(&config))?.map(|room| room.assets(c, &chosen.ids)).transpose()?.is_some_and(|joinable| joinable.contains_key(&id)) };
        if offered {
            let mut data = session.lock();
            let config = data.bot_config.get_or_insert_with(|| json!({}));
            // Read before the index settings go: the first asset after an index keeps the venue.
            if chosen.fresh_start {
                if let Some(entries) = config.as_object_mut() { entries.remove(EXCHANGE_KEY[0]); }
            }
            grouped::write_selection(c, config, &[chosen.ids.as_slice(), &[id]].concat(), &rows)?;
        }
        Ok(())
    }).await?;
    Ok(layout::redirect(StatusCode::FOUND, &ctx.path(NEW)))
}

/// POST .../pick_buyable_asset/remove: the basket table comes back open, the user was working in it. `index_row` removes that
/// index (PLAN index-as-ingredient slice 6), one whose catalogue row is gone included; else the asset posted.
pub async fn remove(State(app): State<App>, Extension(ctx): Extension<Ctx>) -> Result<Response, WebError> {
    if ctx.user().is_none() { return Ok(auth::unauthenticated(&ctx)) }
    if let Some(answer) = expired(&ctx) { return Ok(answer) }
    let row = ctx.params.form("index_row").or_else(|| ctx.params.query("index_row")).map(search::to_i);
    let asset = asset_param(&ctx);
    if row.is_none() && asset.is_none() { return Ok(layout::bad_request()) }
    let (session, inner) = (ctx.session.clone(), app.clone());
    app.db(move |c| {
        let config = session.lock().bot_config.clone();
        let (mut ids, mut rows) = (chosen(c, config.as_ref())?.ids, grouped::held_rows(c, &inner, config.as_ref())?);
        match row { Some(row) => rows.retain(|held| *held != row), None => ids.retain(|chosen| Some(*chosen) != asset) }
        let mut data = session.lock();
        grouped::write_selection(c, data.bot_config.get_or_insert_with(|| json!({})), &ids, &rows)
    }).await?;
    Ok(layout::redirect(StatusCode::FOUND, &format!("{}?basket=open", ctx.path(NEW))))
}

/// Where `advance` goes, decided with the session as it stood.
enum Exit { To(&'static str), NoCommonExchange, Broker(Option<(i64, Option<i64>, super::Picked)>, &'static str) }

/// POST .../pick_buyable_asset/advance: the one way out of the step, committing the selection in its canonical shape first. The
/// exchange chip (`to=exchange`) goes to the exchange step; Next to the first step of the order still missing input, a stock
/// basket picked asset-first by way of its broker. A lone index goes on in the index wizard, as its pick used to; a mixed
/// selection the basket's way, its venues those `grouped::eligible` admits (PLAN index-as-ingredient slice 6).
pub async fn advance(State(app): State<App>, Extension(ctx): Extension<Ctx>) -> Result<Response, WebError> {
    let Some(user) = ctx.user().cloned() else { return Ok(auth::unauthenticated(&ctx)) };
    if let Some(answer) = expired(&ctx) { return Ok(answer) }
    let to_exchange = ctx.params.form("to").or_else(|| ctx.params.query("to")) == Some("exchange");
    let (session, inner) = (ctx.session.clone(), app.clone());
    let exit = app.db(move |c| {
        let config = session.lock().bot_config.clone();
        let chosen = chosen(c, config.as_ref())?;
        let rows = grouped::mixed_rows(config.as_ref());
        if chosen.ids.is_empty() && rows.is_empty() && index_chosen(config.as_ref()) {
            return Ok(Exit::To(if to_exchange { "/bots/dca_indexes/pick_exchange/new" } else { "/bots/dca_indexes/add_api_key/new" }));
        }
        let empty = chosen.ids.is_empty() && rows.is_empty();
        if to_exchange {
            grouped::write_selection(c, session.lock().bot_config.get_or_insert_with(|| json!({})), &chosen.ids, &rows)?;
            return Ok(Exit::To(step_path(Step::Exchange, empty)));
        }
        if empty { return Ok(Exit::To(NEW)) }
        // `basket`: the session's venue as it is, fresh start or not.
        let basket = Basket { exchange_id: exchange_id(config.as_ref()), quote_asset_id: None, base_asset_ids: chosen.ids.clone() };
        if !common_venue(c, &inner, &basket, &rows)? { return Ok(Exit::NoCommonExchange) }
        let mut config = config.unwrap_or_else(|| json!({}));
        grouped::write_selection(c, &mut config, &chosen.ids, &rows)?;
        session.lock().bot_config = Some(config.clone());
        if chosen.variant == Variant::AssetFirst && stock_basket(c, &chosen.ids)? {
            let usd = super::usd_asset(c)?;
            // A mixed selection: the brokers `admitting` finds (the lists' rule); else every broker listing the stocks.
            let mut brokers = vec![];
            if rows.is_empty() { brokers = stock_brokers(c, &basket, usd)? } else {
                for market in grouped::admitting(c, &inner, None, None, &chosen.ids, &rows, true)? { if !brokers.contains(&market.exchange) { brokers.push(market.exchange); } }
            }
            if !basket.exchange_id.is_some_and(|id| brokers.contains(&id)) {
                return Ok(match brokers.as_slice() {
                    // #710 7a §2: the shortcut only while the broker has one usable account (its tile then names it, if numbered).
                    [one] => match super::brokers::tiles(c, user.id, *one)?.as_slice() {
                        [(account, _)] => Exit::Broker(Some((*one, usd, account.map_or(super::Picked::Legacy, super::Picked::Account))), "/bots/dca_multi_assets/add_api_key/new"),
                        _ => Exit::Broker(None, "/bots/dca_multi_assets/pick_stock_broker/new"),
                    },
                    [] => Exit::Broker(None, NEW),
                    _ => Exit::Broker(None, "/bots/dca_multi_assets/pick_stock_broker/new"),
                });
            }
        }
        let order = StepOrder::new(BotType::Multi, chosen.variant);
        Ok(Exit::To(step_path(first_incomplete_after(c, user.id, Some(&config), &order, Step::Assets)?, false)))
    }).await?;
    let path = match exit {
        Exit::To(path) => path,
        Exit::NoCommonExchange => {
            flash::set(&ctx.session, flash::ALERT, i18n::text(ctx.locale, "bot.dca_multi_asset.no_common_exchange", &[]));
            NEW
        }
        Exit::Broker(chosen, path) => {
            let mut data = ctx.session.lock();
            let config = data.bot_config.get_or_insert_with(|| json!({}));
            match chosen {
                // finalize_stock_broker!: the one broker and the USD quote default.
                Some((broker, usd, picked)) => super::brokers::finalize(config, broker, usd, picked),
                None => if let Some(entries) = config.as_object_mut() { entries.remove(EXCHANGE_KEY[0]); },
            }
            drop(data);
            // The routing is silent when no broker qualifies; the user needs the reason they stayed.
            if path == NEW { flash::set(&ctx.session, flash::ALERT, i18n::text(ctx.locale, "bot.dca_multi_asset.no_common_exchange", &[])); }
            path
        }
    };
    Ok(layout::redirect(StatusCode::FOUND, &ctx.path(path)))
}

/// `chosen_assets.any? { |asset| asset.category == 'Stock' }`.
pub(super) fn stock_basket(c: &Connection, ids: &[i64]) -> Result<bool, WebError> {
    Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM assets WHERE category = 'Stock' AND id IN (SELECT value FROM json_each(?1)))", [json!(ids).to_string()], |r| r.get(0))?)
}

/// A stock broker, as Bots::StockBrokerRoutable names them: the exchange step lists these apart (D-WIZARD-VENUE-GROUPS).
pub fn broker(class: &str) -> bool { matches!(class, "Exchanges::Alpaca" | "Exchanges::Ibkr") }

/// Bots::StockBrokerRoutable#available_stock_brokers: the stock venues listing every member, quoted in USD (the quote set only
/// in memory).
pub fn stock_brokers(c: &Connection, basket: &Basket, usd: Option<i64>) -> Result<Vec<i64>, WebError> {
    let priced = Basket { quote_asset_id: basket.quote_asset_id.or(usd), ..basket.clone() };
    Ok(search::available_exchanges(c, &priced, None)?.into_iter().filter(|venue| broker(&venue.class))
        .map(|venue| venue.id).collect())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn an_asset_after_an_index_keeps_it_as_a_pick() {
        // D-INDEX-JOINS-BASKET: an index chosen, its save refused (the index defaults merged), then an asset: the refused save's
        // keys go as before, the index stays as a pick (its `indices` row) beside the asset.
        let c = rusqlite::Connection::open_in_memory().unwrap();
        let mut config = json!({"flow": "asset_first", "exchange_id": "3", "settings": {"index_type": "category", "index_category_id": "layer-1", "index_name": "Layer 1",
                                "index_name_prefix": null, "quote_asset_id": 18, "quote_amount": 100, "interval": "week", "allocation_flattening": 0.0}});
        super::grouped::write_selection(&c, &mut config, &[7], &[3]).unwrap();
        assert_eq!(config, json!({"flow": "asset_first", "exchange_id": "3", "settings": {"quote_amount": 100, "interval": "week", "base_asset_ids": [7], "index_ids": [3]}}));
    }
}
