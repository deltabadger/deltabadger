//! The index wizard (Bots::DcaIndexes::*). D-INDEX-IN-ASSETS: an index is picked on the DCA wizard's Assets step (its Index view,
//! `assets_view`, which connects market data in place when none is), posted to `pick_create`; the venue (PickExchangesController),
//! the key (keys.rs, `Namespace::Index`) and the quote (PickSpendableAssetsController), whose POST saves the bot (index_create),
//! are drawn in the sheet with the index track. Every index step sends the browser to the Index view while no market data is
//! configured or no index is chosen; the old CoinGecko and index steps' URLs go there too.
//!
//! What this engine runs is an index bot on Alpaca, Kraken or Binance on a data-api install (eligibility::admission and index_reasons);
//! the steps offer what 2.x offers, and the key and quote steps refuse, by name, an index bot this build would not run.
use super::index_create::{self as create, count_named, display_index_name, index_row};
use super::{chips, chosen_ids, exchange_id, exchange_name, expired, fresh_start, index_chosen, index_track, search_box, step_complete, At, Step,
            BASE_IDS_KEY, BASE_KEY, EXCHANGE_KEY, INDEX_VIEW, QUOTE_KEY};
use crate::engine::{eligibility, model};
use crate::web::bot::search::{self, Item};
use crate::web::layout::{self, Ctx, Page};
use crate::web::shell::{self, Shell};
use crate::web::{auth, colors, flash, i18n, App, WebError};
use askama::Template;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::Response;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Map, Value};

const PICK: &str = "/bots/dca_indexes/pick_index";
const EXCHANGE: &str = "/bots/dca_indexes/pick_exchange";
const KEY_NEW: &str = "/bots/dca_indexes/add_api_key/new";
const QUOTE: &str = "/bots/dca_indexes/pick_spendable_asset";
const QUOTE_NEW: &str = "/bots/dca_indexes/pick_spendable_asset/new";
const EXCHANGE_FIELD: &str = "bots_dca_index[exchange_id]";
const QUOTE_FIELD: &str = "bots_dca_index[quote_asset_id]";

/// Index::ExchangeAvailability::DISPLAY_COINS_COUNT and MINIMUM_SUPPORTED_COINS; the quote rows show six.
const TILE_PILLS: usize = 5;
const ROW_PILLS: usize = 6;
const MINIMUM_SUPPORTED_COINS: i64 = 3;

fn settings_of(config: Option<&Value>) -> Map<String, Value> {
    config.and_then(|config| config.get("settings")).and_then(Value::as_object).cloned().unwrap_or_default()
}

/// MarketData.configured?
fn configured(c: &Connection, app: &App) -> Result<bool, WebError> { Ok(crate::web::bots::market_data(c, app)?.1) }

/// Why this engine would not run an index bot on a venue of `class`, if it would not: a venue the engine admits index bots
/// on (eligibility::admission), on the deltabadger provider or with a provider that ranks indices (eligibility::index_data:
/// a CoinGecko key ranks Top Coins and categories; D-IDX-COINGECKO now refuses only an install with no provider).
pub fn refusal(c: &Connection, app: &App, class: &str) -> Result<Option<&'static str>, WebError> {
    if let Some(why) = eligibility::admission(Some(class), true, false) { return Ok(Some(why)) }
    if !crate::web::bots::market_data(c, app)?.0 && !eligibility::index_data(c)? { return Ok(Some("an index bot whose market data comes from CoinGecko")) }
    Ok(None)
}

/// The index a bot's settings follow, as the engine names it (Bot#index_external_id): a category's id, else Top Coins.
pub fn followed(settings: Option<&Map<String, Value>>) -> String {
    let Some(settings) = settings else { return "top-coins".to_string() };
    match (settings.get("index_type").and_then(Value::as_str), settings.get("index_category_id").and_then(Value::as_str)) {
        (Some("category"), Some(id)) if !id.trim().is_empty() => id.to_string(),
        _ => "top-coins".to_string(),
    }
}

/// `session[:bot_config] ||= {}`.
fn begin(ctx: &Ctx) {
    let mut data = ctx.session.lock();
    if matches!(data.bot_config, None | Some(Value::Null) | Some(Value::Bool(false))) { data.bot_config = Some(json!({})); }
}

/// A step page in the sheet, its track and content made on the database thread.
async fn render<F>(app: &App, ctx: &Ctx, status: StatusCode, flash_now: Vec<(&'static str, String)>, content: F) -> Result<Response, WebError>
where F: FnOnce(&Connection, &Ctx, &str) -> Result<(String, String), WebError> + Send + 'static {
    let user = ctx.user().cloned().ok_or_else(|| WebError::Config("an index step without a user".into()))?;
    let (inner, view, owner) = (app.clone(), ctx.clone(), user.clone());
    let (body, shell) = app.db(move |c| {
        let csrf = view.csrf_token();
        let (track, content) = content(c, &view, &csrf)?;
        Ok((super::sheet(&view, &track, &content)?, Shell::load(c, &inner, &owner)?))
    }).await?;
    shell::application(ctx, &ctx.csrf_token(), &user, &shell, Page { status, body, flash_now })
}

fn redirect(ctx: &Ctx, path: &str) -> Response { layout::redirect(StatusCode::FOUND, &ctx.path(path)) }

/// GET .../setup_coingecko/new and .../pick_index/new: the old CoinGecko and index steps (a stale tab, a bookmark). The index is
/// picked on the Assets step's Index view, which connects market data when none is.
pub async fn setup_new(Extension(ctx): Extension<Ctx>) -> Response {
    if ctx.user().is_none() { return auth::unauthenticated(&ctx) }
    redirect(&ctx, INDEX_VIEW)
}

/// POST .../setup_coingecko (SetupCoingeckosController#create), which no form posts to now: admin only; a key CoinGecko refuses
/// is answered with the alert, else it is saved, the setup runs, and the wizard (begun) goes on to the Index view.
pub async fn setup_create(State(app): State<App>, Extension(ctx): Extension<Ctx>) -> Result<Response, WebError> {
    use crate::web::settings::market_data as md;
    let Some(user) = ctx.user() else { return Ok(auth::unauthenticated(&ctx)) };
    if !user.admin { return Ok(md::head(StatusCode::FORBIDDEN)) }
    let key = ctx.params.form("api_key").unwrap_or_default().to_string();
    if crate::v2::blank(&key) || !md::key_valid(&app, &key).await { return md::invalid_key(&ctx) }
    md::save_key(&app, key).await?;
    begin(&ctx);
    Ok(redirect(&ctx, INDEX_VIEW))
}

pub struct Pill { pub id: i64, pub symbol: String, pub color: String }

/// One tile of the picker; `stored_name` is the `indices` row's name, for the bot menu's switch.
pub(crate) struct IndexTile { pub(crate) row_id: i64, pub(crate) stored_name: Option<String>, pub(crate) index_type: &'static str,
    pub(crate) top: bool, pub(crate) name: String, pub(crate) external_id: String, pub(crate) description: String, pub(crate) summary: String,
    pub(crate) has_coins: bool, pub(crate) pills: Vec<Pill>, pub(crate) more: i64,
    /// The venue types its `available_exchanges` names (none: every venue).
    pub(crate) venues: Vec<String> }

impl IndexTile {
    /// The page that explains the index, for its row's "More" link.
    pub(crate) fn page(&self) -> Option<&'static str> { (self.external_id == create::SOVEREIGN_10).then_some("https://hq.sovereignoptimist.com/sovereign-10") }
}

/// Index.followable_on(exchange, quote_asset_id): the indices of which at least MINIMUM_SUPPORTED_COINS members exported for the
/// venue's class trade there at the quote; `current` (an index bot's own index) is left out, as Bots::IndicesController does.
pub(crate) struct Followable<'a> { pub exchange_id: i64, pub class: &'a str, pub quote: Option<i64>, pub current: Option<i64>,
                                   /// External ids left out whatever their row (a grouped basket's held indexes).
                                   pub exclude: &'a [String] }

/// `truncate(text, length: 150)`: past 150 characters, the first 147 and "...".
fn truncate(text: &str) -> String {
    if text.chars().count() <= 150 { return text.to_string() }
    format!("{}...", text.chars().take(147).collect::<String>())
}

fn ids_of(value: Option<String>) -> Vec<String> {
    match value.and_then(|text| serde_json::from_str::<Value>(&text).ok()) {
        Some(Value::Array(ids)) => ids.iter().filter_map(|id| id.as_str().map(str::to_string)).collect(),
        _ => vec![],
    }
}

/// Index.for_picker and the tiles: data-api indices first (shown only on a data-api install), then the internal Top Coins,
/// then CoinGecko categories; by weight, then market cap. `followable` narrows them to what a bot could follow.
pub(crate) fn tiles(c: &Connection, app: &App, followable: Option<&Followable>) -> Result<Vec<IndexTile>, WebError> {
    let deltabadger = crate::web::bots::market_data(c, app)?.0;
    let mut statement = c.prepare("SELECT external_id, source, name, description, top_coins, available_exchanges, id, top_coins_by_exchange FROM indices WHERE ?1 OR source != 'deltabadger' \
                                   ORDER BY CASE source WHEN 'deltabadger' THEN 0 WHEN 'internal' THEN 1 ELSE 2 END, weight DESC, market_cap DESC, id")?;
    type IndexColumns = (Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, i64, Option<String>);
    let mut rows = statement.query_map([deltabadger], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))?
        .collect::<Result<Vec<IndexColumns>, _>>()?;
    if let Some(f) = followable {
        let mut s = c.prepare("SELECT external_id FROM assets WHERE external_id IS NOT NULL AND id IN (SELECT base_asset_id FROM tickers \
                               WHERE exchange_id = ?1 AND available = 1 AND trading_enabled = 1 AND quote_asset_id IS ?2)")?;
        let traded: std::collections::HashSet<String> = s.query_map(rusqlite::params![f.exchange_id, f.quote], |r| r.get(0))?.collect::<Result<_, _>>()?;
        rows.retain(|row| {
            let index = create::IndexRow { source: None, top_coins: ids_of(row.4.clone()), available_exchanges: Map::new(),
                by_exchange: row.7.as_deref().and_then(|text| serde_json::from_str::<Value>(text).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default() };
            Some(row.6) != f.current && !f.exclude.iter().any(|id| row.0.as_deref() == Some(id.as_str())) && index.top_coins_for_exchange(f.class).iter().filter(|coin| traded.contains(*coin)).count() as i64 >= MINIMUM_SUPPORTED_COINS
        });
    }
    // `Asset.where(external_id: ...).index_by(&:external_id)`: the last row of an id wins.
    let wanted: Vec<String> = rows.iter().flat_map(|row| ids_of(row.4.clone())).collect();
    let mut assets: std::collections::HashMap<String, (i64, String, Option<String>)> = Default::default();
    let mut find = c.prepare("SELECT external_id, id, symbol, color FROM assets WHERE external_id IN (SELECT value FROM json_each(?1)) ORDER BY id")?;
    for row in find.query_map([json!(wanted).to_string()], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?)))? {
        let (external, id, symbol, color) = row?;
        assets.insert(external, (id, symbol.unwrap_or_default(), color));
    }
    rows.into_iter().map(|(external_id, source, name, description, top_coins, available, row_id, _)| {
        let external_id = external_id.unwrap_or_default();
        let coins = ids_of(top_coins);
        let mut pills = vec![];
        for coin in &coins {
            if pills.len() >= TILE_PILLS { break }
            let Some((id, symbol, color)) = assets.get(coin) else { continue };
            pills.push(Pill { id: *id, symbol: symbol.clone(), color: colors::pill_color(color.as_deref()).ok_or_else(|| WebError::Config("an asset colour 2.x cannot read".into()))? });
        }
        let available = available.and_then(|text| serde_json::from_str::<Value>(&text).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default();
        let most = available.values().filter_map(|count| count.as_i64().or_else(|| count.as_f64().map(|f| f as i64))).max().unwrap_or(0);
        let top = source.as_deref() == Some("internal");
        let description = description.unwrap_or_default();
        Ok(IndexTile {
            row_id, stored_name: name.clone(), index_type: if top { "top" } else { "category" }, top,
            name: count_named(Some(&external_id)).map_or_else(|| name.unwrap_or_default(), |(_, named)| named.to_string()),
            summary: truncate(&description), description, has_coins: !coins.is_empty(), more: most - pills.len() as i64, pills, external_id,
            venues: available.keys().cloned().collect(),
        })
    }).collect()
}

/// Whether the `indices` row `id` passes `tiles`' offer rule for `f` (MINIMUM_SUPPORTED_COINS of its members for the
/// venue trade there at the quote), the bot menu's check of the row the engine selected (index::ranked_row).
pub(crate) fn row_offered(c: &Connection, id: i64, f: &Followable) -> Result<bool, WebError> {
    use rusqlite::OptionalExtension;
    let Some((top, by_exchange)) = c.query_row("SELECT top_coins, top_coins_by_exchange FROM indices WHERE id = ?1", [id], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?))).optional()? else { return Ok(false) };
    let mut s = c.prepare("SELECT external_id, category FROM assets WHERE external_id IS NOT NULL AND id IN (SELECT base_asset_id FROM tickers \
                           WHERE exchange_id = ?1 AND available = 1 AND trading_enabled = 1 AND quote_asset_id IS ?2)")?;
    // Only members the engine would seat: never a stablecoin (engine::index::top_coins' rule).
    let traded: std::collections::HashSet<String> = s.query_map(rusqlite::params![f.exchange_id, f.quote], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?
        .filter_map(|row| row.map(|(id, category)| (!crate::engine::index::stablecoin(category.as_deref(), &id)).then_some(id)).transpose()).collect::<Result<_, _>>()?;
    let index = create::IndexRow { source: None, top_coins: ids_of(top), available_exchanges: Map::new(),
        by_exchange: by_exchange.as_deref().and_then(|text| serde_json::from_str::<Value>(text).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default() };
    Ok(index.top_coins_for_exchange(f.class).iter().filter(|coin| traded.contains(*coin)).count() as i64 >= MINIMUM_SUPPORTED_COINS)
}

/// The Index view's list: `tiles` narrowed by the venue in force on the Assets step (none on a fresh start): Top Coins and the
/// indices naming no venue always, a category when it names the venue's type; nothing on a venue `refusal` refuses.
/// PLAN index-as-ingredient slice 6: the indexes the selection holds are left out (D-INDEX-JOINS-BASKET: each is held once).
/// D-INDEX-SYNC-FIRST: only the rows the provider configured now ranked (none before its catalogue is `ready`).
/// With anything held, only an index Next would take beside it (grouped::Room).
fn offered(c: &Connection, app: &App, config: Option<&Value>) -> Result<Vec<IndexTile>, WebError> { Ok(offer(c, app, "en", config)?.0) }

/// Why `offer` lists nothing: the venue offers no index, every one is held, or none can join the selection.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Empty { None, AllHeld, NoneJoins }

/// `offered`, and why it would be empty (the empty list's line).
fn offer(c: &Connection, app: &App, locale: &str, config: Option<&Value>) -> Result<(Vec<IndexTile>, Empty), WebError> {
    let held = super::grouped::held_external_ids(c, app, config)?;
    let mut all = listable(c, locale, tiles(c, app, None)?)?;
    if let Some(venue) = super::keys::venue(c, super::assets::venue_in_force(c, config)?)? {
        if refusal(c, app, &venue.class)?.is_some() { return Ok((vec![], Empty::None)) }
        all.retain(|tile| tile.top || tile.venues.is_empty() || tile.venues.contains(&venue.class));
    }
    if all.is_empty() { return Ok((vec![], Empty::None)) }
    all.retain(|tile| !held.contains(&tile.external_id));
    if all.is_empty() { return Ok((vec![], Empty::AllHeld)) }
    if let Some(room) = super::grouped::room(c, app, config)? {
        let mut joins = vec![];
        // ponytail: each tile's row, retirement and ranking read one by one (a few queries per index); load them in bulk if a catalogue of thousands makes this view slow.
        for tile in all { if room.takes_index(c, tile.row_id)? { joins.push(tile); } }
        all = joins;
    }
    Ok((all, Empty::NoneJoins))
}

fn engine(e: crate::engine::EngineError) -> WebError { WebError::Config(format!("{e:?}")) }

/// D-INDEX-SYNC-FIRST: of `tiles`, the ones an Index view may list: none before the provider's catalogue is `ready`, then
/// the rows it ranked; Top Coins (whose ranking writes no description) described by the engine's rule in `locale`.
pub(crate) fn listable(c: &Connection, locale: &str, tiles: Vec<IndexTile>) -> Result<Vec<IndexTile>, WebError> {
    if !crate::jobs::categories::ready(c).map_err(engine)? { return Ok(vec![]) }
    let attested = attested(c)?;
    Ok(described(locale, tiles.into_iter().filter(|tile| attested.contains(&tile.row_id)).collect()))
}

/// `tiles` with Top Coins described (its row has no description of its own).
pub(crate) fn described(locale: &str, mut tiles: Vec<IndexTile>) -> Vec<IndexTile> {
    for tile in tiles.iter_mut().filter(|tile| tile.top && tile.description.is_empty()) {
        tile.description = i18n::text(locale, "bot.setup.top_coins_description", &[]);
        tile.summary = tile.description.clone();
    }
    tiles
}

/// The `indices` rows ranked by the provider configured now, under its fingerprint (engine::index::ranked_row's rule).
fn attested(c: &Connection) -> Result<std::collections::HashSet<i64>, WebError> {
    let (Some(provider), Some(fingerprint)) = (crate::engine::provider::ranking_provider(c).map_err(engine)?, crate::engine::provider::fingerprint(c).map_err(engine)?) else { return Ok(Default::default()) };
    let mut s = c.prepare("SELECT index_id FROM rust_index_rankings WHERE provider = ?1 AND fingerprint = ?2")?;
    let ids = s.query_map([provider, fingerprint.as_str()], |r| r.get(0))?.collect::<Result<_, _>>()?;
    Ok(ids)
}

/// D-INDEX-SYNC-FIRST: the Index view while the provider's catalogue is not `ready`: the provider's mark, "Syncing…" and a
/// bar (jobs::progress), or the line saying the sync stopped and when it tries again. The view polls itself meanwhile.
pub(crate) struct Syncing { pub(crate) mark: String, pub(crate) bar: Option<(String, String)>, pub(crate) line: String, pub(crate) stopped: bool, pub(crate) url: String }

fn syncing(c: &Connection, app: &App, ctx: &Ctx, view: &str) -> Result<Option<Syncing>, WebError> {
    use crate::jobs::{progress, reference, setup_sync};
    let status = crate::app_config::get(c, &app.cipher, "setup_sync_status").map_err(WebError::Config)?;
    let listed = app.job_wakers().map(|w| w.listing()).unwrap_or_default();
    let busy = listed.iter().any(|l| [setup_sync::NAME, reference::TICKERS, reference::ASSETS, reference::INDICES].contains(&l.name) && (l.running || l.woken));
    // A request just made (the save that connected the provider), before the runner lists its wake.
    let asked: bool = c.query_row("SELECT EXISTS (SELECT 1 FROM app_configs WHERE key = ?1 AND updated_at >= ?2)",
        rusqlite::params![setup_sync::REQUEST, crate::codec::format_time(ctx.now - chrono::Duration::minutes(2))], |r| r.get(0))?;
    let snapshot = progress::snapshot();
    // In step with the "syncing" toast (shown while in_progress, removed when the run ends): a resync of a ready catalogue
    // keeps the view syncing until the toast goes, while a run is live (a status a timed-out run left never hides the list).
    let resyncing = status.as_deref() == Some("in_progress") && (snapshot.is_some() || busy || asked);
    if !resyncing && crate::jobs::categories::ready(c).map_err(engine)? { return Ok(None) }
    let deltabadger = crate::web::bots::market_data(c, app)?.0;
    let mark = if deltabadger { format!("{}<span>deltabadger</span>", include_str!("../../../templates/svg/_40x30_logo.html")) }
               else { include_str!("../../../templates/svg/_coingecko_wordmark.html").to_string() };
    let url = ctx.path(view);
    let at = |t: chrono::DateTime<chrono::Utc>| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    if let Some(p) = snapshot {
        // The bar's controller runs linearly from start to end: start is where `fraction` of the run lies behind now.
        let done = if p.fraction > 0.0 { p.remaining * p.fraction / (1.0 - p.fraction) } else { 0.0 };
        let (start, end) = (ctx.now - chrono::Duration::milliseconds((done * 1000.0) as i64), ctx.now + chrono::Duration::milliseconds((p.remaining * 1000.0) as i64));
        let line = if p.late { ctx.t("bot.setup.index_sync.late") }
                   else if p.remaining < 60.0 { ctx.t("bot.setup.index_sync.under_a_minute") }
                   else { i18n::t(ctx.locale, "bot.setup.index_sync.minutes_left", &[("minutes", i18n::Arg::Text(&((p.remaining / 60.0).ceil() as i64).to_string()))]) };
        return Ok(Some(Syncing { mark, bar: Some((at(start), at(end))), line, stopped: false, url }));
    }
    let pending = matches!(status.as_deref(), Some("pending" | "in_progress"));
    if busy || pending || asked { return Ok(Some(Syncing { mark, bar: None, line: ctx.t("bot.setup.index_sync.syncing"), stopped: false, url })) }
    let next = listed.iter().find(|l| l.name == reference::INDICES && l.scope.is_none()).and_then(|l| l.retry_at.or(l.scheduled));
    let zone = ctx.user().map_or("UTC", |user| user.time_zone.as_str());
    let line = match next {
        Some(next) => i18n::t(ctx.locale, "bot.setup.index_sync.next_try", &[("time", i18n::Arg::Text(&crate::web::timezone::local(next, zone).format("%H:%M").to_string()))]),
        None => ctx.t("bot.setup.index_sync.stopped"),
    };
    Ok(Some(Syncing { mark, bar: None, line, stopped: true, url }))
}

#[derive(Template)]
#[template(path = "wizard/index/assets.html")]
struct AssetsView<'a> { v: &'a Ctx, switch: String, error: Option<String>, configured: bool, admin: bool, widget: Option<String>, providers: String,
    action: String, csrf: &'a str, tiles: Vec<IndexTile>, syncing: Option<Syncing>, resync_url: String,
    /// The line of an empty list with no search typed (every index held, or none for the venue).
    empty: String,
    /// The hundredth ingredient held: the cap's line, in place of the list, the connect card and the search.
    full: Option<String>,
    /// On CoinGecko, for an admin: the Deltabadger API's connect card in this view (stock indexes).
    stocks_url: Option<String>,
    /// The selection (wizard/_chosen.html): its assets, its indexes, the × and Next.
    chosen: Vec<super::Chip>, held: Vec<super::grouped::Held>, remove_url: String, remove_title: String, next_url: String, next_label: String }

/// What an Index view draws besides its list, wherever it is (the wizard's Assets step, a bot's Add assets sheet), `view`
/// being its own URL (`?kind=index`): with no market data the connect card of the `provider` asked (an admin), else the
/// providers' tiles; while the provider's catalogue syncs, that (polling `view`); on CoinGecko, for an admin, the way to the
/// Deltabadger API's card (stock indexes). `configured`: the list is drawn (market data, and no card in its place).
pub(crate) struct Pane { pub(crate) configured: bool, pub(crate) admin: bool, pub(crate) widget: Option<String>, pub(crate) providers: String,
                         pub(crate) syncing: Option<Syncing>, pub(crate) stocks_url: Option<String>, pub(crate) resync_url: String }

pub(crate) fn pane(c: &Connection, app: &App, ctx: &Ctx, csrf: &str, view: &str) -> Result<Pane, WebError> {
    let admin = ctx.user().is_some_and(|user| user.admin);
    let configured = configured(c, app)?;
    let deltabadger = crate::web::bots::market_data(c, app)?.0;
    // D-INDEX-CONNECT-IN-VIEW: no market data: the providers as the exchange step's tiles, each opening its connect card.
    // On CoinGecko (crypto only) an admin may open the Deltabadger API's card too, for stock indexes.
    let provider = ctx.params.query("provider").filter(|p| matches!(*p, "coingecko" | "deltabadger"));
    let upgrade = configured && !deltabadger && admin;
    let widget = match provider {
        Some(provider) if admin && (!configured || (upgrade && provider == "deltabadger")) => Some(crate::web::settings::keys::market_data(c, app, ctx, csrf, false, None, Some(provider))?),
        _ => None,
    };
    // The card stands in for the list, as it does before any provider is configured.
    let configured = configured && widget.is_none();
    let stocks_url = upgrade.then(|| ctx.path(&format!("{view}&provider=deltabadger")));
    let providers = crate::web::settings::sections::market_data_providers(ctx, "modal_content", |key| ctx.path(&format!("{view}&provider={key}")));
    let syncing = if configured { syncing(c, app, ctx, view)? } else { None };
    Ok(Pane { configured, admin, widget, providers, syncing, stocks_url, resync_url: ctx.path("/settings/resync_assets") })
}

/// D-INDEX-IN-ASSETS: the Assets step's Index view, as the sheet: the Asset / Index switch, then the index list (market data
/// configured), Settings' market-data widget (an admin), or who to ask. The track is the DCA one until an index is chosen.
pub fn assets_view(c: &Connection, app: &App, ctx: &Ctx, config: Option<&Value>, error: Option<String>) -> Result<String, WebError> {
    let csrf = ctx.csrf_token();
    let Pane { configured, admin, widget, providers, syncing, stocks_url, resync_url } = pane(c, app, ctx, &csrf, INDEX_VIEW)?;
    let chosen = chips(c, &chosen_ids(config))?;
    let held = super::grouped::held(c, ctx, config)?;
    // The hundredth ingredient: the Asset view's line in place of the list, the provider's card and the search (pick_create refuses the next).
    let full = chosen.len() + held.len() >= super::assets::MAX_ASSETS;
    let (tiles, why) = if configured && syncing.is_none() && !full { offer(c, app, ctx.locale, config)? } else { (vec![], Empty::None) };
    let exchange = exchange_name(c, super::assets::venue_in_force(c, config)?)?;
    let key = match why { Empty::None => "bot.setup.index_sync.none", Empty::AllHeld => "bot.setup.index_sync.all_held", Empty::NoneJoins => "bot.setup.join.no_index" };
    let empty = match exchange.as_deref() {
        Some(name) => i18n::t(ctx.locale, &format!("{key}_on"), &[("exchange", i18n::Arg::Text(name))]),
        None => ctx.t(key),
    };
    let full = full.then(|| i18n::t(ctx.locale, "bot.dca_multi_asset.max_assets_reached", &[("max", i18n::Arg::Text("100"))]));
    // Next here posts what the Asset view's does: the same warning when it would go nowhere.
    let error = match error { Some(error) => Some(error), None => super::assets::no_common_warning(c, app, ctx, config)? };
    let content = AssetsView { v: ctx, switch: super::kind_switch(ctx, true)?, error, configured, full, admin, widget, providers, action: ctx.path(PICK), csrf: &csrf, tiles,
                               syncing, resync_url, empty, stocks_url,
                               chosen, held, remove_url: ctx.path("/bots/dca_single_assets/pick_buyable_asset/remove"), remove_title: ctx.t("bot.dca_multi_asset.remove_asset"),
                               next_url: ctx.path("/bots/dca_single_assets/pick_buyable_asset/advance"), next_label: ctx.t("button.next") }.render()?;
    let venue = super::assets::venue_in_force(c, config)?;
    let track = if index_chosen(config) {
        index_track(c, ctx, &csrf, config, At::Assets, exchange_name(c, venue)?)?
    } else {
        let order = super::StepOrder::new(super::BotType::Single, super::current_variant(config));
        let ids = chosen_ids(config);
        let stacks = super::grouped::stacks(c, ctx, config)?;
        super::steer(ctx, &csrf, super::SentenceOf { order: &order, step: Step::Currencies, multi: !ids.is_empty() || !stacks.is_empty(), chips: chips(c, &ids)?, stacks, exchange: exchange_name(c, venue)? }, true)?.track
    };
    super::assets_sheet(ctx, &track, &content)
}

/// POST .../pick_index: an index the Index view offers (Top Coins, or a category with its id) joins the session's selection
/// (D-INDEX-JOINS-BASKET, PLAN index-as-ingredient slice 6): the first pick of an empty selection as the lone index's keys,
/// exactly as before, any later one beside what is held (wizard::grouped). The step stays (Next goes on). One it does not
/// offer (a held one among them), or a hundred-and-first ingredient, re-renders the view (422) with the reason.
pub async fn pick_create(State(app): State<App>, Extension(ctx): Extension<Ctx>) -> Result<Response, WebError> {
    let Some(user) = ctx.user().cloned() else { return Ok(auth::unauthenticated(&ctx)) };
    let param = |name: &str| ctx.params.form(name).or_else(|| ctx.params.query(name)).map(str::to_string);
    let (index_type, category, name) = (param("index_type"), param("index_category_id").filter(|id| !crate::v2::blank(id)), param("index_name"));
    let config = ctx.session.lock().bot_config.clone();
    if !app.db({ let inner = app.clone(); move |c| configured(c, &inner) }).await? { return Ok(redirect(&ctx, INDEX_VIEW)) }
    let (inner, view, session, wanted, id) = (app.clone(), ctx.clone(), ctx.session.clone(), index_type.clone(), category.clone());
    let refused = app.db(move |c| {
        let held = config.as_ref();
        let ids = chosen_ids(held);
        let fresh = fresh_start(held, chips(c, &ids)?.is_empty());
        let rows = super::grouped::held_rows(c, &inner, held)?;
        let tile = offered(c, &inner, held)?.into_iter().find(|tile| match (wanted.as_deref(), id.as_deref()) {
            (Some("top"), _) => tile.top,
            (Some("category"), Some(id)) => !tile.top && tile.external_id == id,
            _ => false,
        });
        let Some(tile) = tile else { return Ok(Some(view.t("bot.dca_index.setup.pick_index.error"))) };
        if ids.len() + rows.len() >= super::assets::MAX_ASSETS {
            return Ok(Some(i18n::t(view.locale, "bot.dca_multi_asset.max_assets_reached", &[("max", i18n::Arg::Text("100"))])));
        }
        let mut data = session.lock();
        let config = data.bot_config.get_or_insert_with(|| json!({}));
        if !config.is_object() { *config = json!({}); }
        if ids.is_empty() && rows.is_empty() {
            for key in [BASE_IDS_KEY, BASE_KEY, QUOTE_KEY] { super::delete_path(config, key); }
            // Asset first with nothing chosen before: a venue left behind goes, as the first asset drops it.
            if fresh { if let Some(entries) = config.as_object_mut() { entries.remove(EXCHANGE_KEY[0]); } }
            if !config["settings"].is_object() { config["settings"] = json!({}); }
            let settings = config["settings"].as_object_mut().expect("an object, made one above");
            super::grouped::lone_keys(settings, (wanted.as_deref() == Some("category")).then_some(tile.external_id.as_str()), name);
        } else {
            super::grouped::write_selection(c, config, &ids, &[rows.as_slice(), &[tile.row_id]].concat())?;
        }
        Ok(None)
    }).await?;
    if let Some(error) = refused {
        let (inner, view, config) = (app.clone(), ctx.clone(), ctx.session.lock().bot_config.clone());
        let (body, shell) = app.db(move |c| Ok((assets_view(c, &inner, &view, config.as_ref(), Some(error))?, Shell::load(c, &inner, &user)?))).await?;
        return shell::application(&ctx, &ctx.csrf_token(), ctx.user().expect("checked above"), &shell, Page { status: StatusCode::UNPROCESSABLE_ENTITY, body, flash_now: vec![] });
    }
    Ok(redirect(&ctx, INDEX_VIEW))
}

/// The before_actions of every index step: market data, then an index chosen; else the Index view, which asks for either.
pub fn gate(c: &Connection, app: &App, config: Option<&Value>) -> Result<Option<&'static str>, WebError> {
    Ok((!configured(c, app)? || !index_chosen(config)).then_some(INDEX_VIEW))
}

/// The index's name as the bot built from the session shows it, after_initialize's coin count included.
pub(super) fn index_name(c: &Connection, config: Option<&Value>, locale: &str) -> Result<String, WebError> {
    let mut settings = settings_of(config);
    let bounded = create::bounded(index_row(c, &settings)?.as_ref());
    if matches!(settings.get("num_coins"), None | Some(Value::Null)) { settings.insert("num_coins".into(), json!(bounded.map_or(10, |size| size.min(10)))); }
    Ok(display_index_name(&settings, bounded, locale))
}

/// `exchange_search_results_for_index_bot`: the venues a category index is available on (every available venue when it names
/// none, or for Top Coins), ordered or searched as Bots::Searchable does.
fn exchange_page(c: &Connection, ctx: &Ctx, csrf: &str, config: Option<&Value>) -> Result<(String, String), WebError> {
    let settings = settings_of(config);
    let category = settings.get("index_category_id").and_then(Value::as_str).filter(|id| !crate::v2::blank(id));
    let types: Option<Vec<String>> = match (settings.get("index_type").and_then(Value::as_str), category) {
        (Some("category"), Some(id)) => {
            // The row the provider configured now ranked, before a stale one of the same id (an old seed's, a previous provider's).
            let ranked = attested(c)?;
            let mut rows = c.prepare("SELECT id, available_exchanges FROM indices WHERE external_id = ?1 ORDER BY id")?
                .query_map([id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)))?.collect::<Result<Vec<_>, _>>()?;
            rows.sort_by_key(|(row, _)| !ranked.contains(row));
            let available: Option<Option<String>> = rows.into_iter().next().map(|(_, available)| available);
            let keys: Vec<String> = available.flatten().and_then(|text| serde_json::from_str::<Value>(&text).ok()).and_then(|v| v.as_object().map(|o| o.keys().cloned().collect())).unwrap_or_default();
            (!keys.is_empty()).then_some(keys)
        }
        _ => None,
    };
    // D-IBKR-NOT-OFFERED (`search::available_exchanges`).
    let mut statement = c.prepare("SELECT id, name, type FROM exchanges WHERE available = 1 AND type IS NOT 'Exchanges::Ibkr' AND (?1 IS NULL OR type IN (SELECT value FROM json_each(?1))) ORDER BY id")?;
    let venues = statement.query_map([types.map(|t| json!(t).to_string())], |r| Ok(crate::web::bot::Exchange {
        id: r.get(0)?, name: r.get::<_, Option<String>>(1)?.unwrap_or_default(), class: r.get::<_, Option<String>>(2)?.unwrap_or_default(), maker_fee: None, number: None,
    }))?.collect::<Result<Vec<_>, _>>()?;
    let table = super::exchanges::Table { action: ctx.path(EXCHANGE), csrf: csrf.to_string(), param_name: EXCHANGE_FIELD.into(), venues: vec![],
                                          unavailable_note: ctx.t("bot.hyperliquid_trading_unavailable") };
    let content = super::exchanges::venue_pane(ctx, table, venues, &super::exchanges::connected(c, ctx.user().map_or(0, |user| user.id), &[0])?)?;
    Ok((index_track(c, ctx, csrf, config, At::Exchange, None)?, content))
}

async fn exchange_render(app: &App, ctx: &Ctx, status: StatusCode) -> Result<Response, WebError> {
    let config = ctx.session.lock().bot_config.clone();
    render(app, ctx, status, vec![], move |c, ctx, csrf| exchange_page(c, ctx, csrf, config.as_ref())).await
}

/// GET .../pick_exchange/new.
pub async fn exchange_new(State(app): State<App>, Extension(ctx): Extension<Ctx>) -> Result<Response, WebError> {
    if ctx.user().is_none() { return Ok(auth::unauthenticated(&ctx)) }
    let (inner, config) = (app.clone(), ctx.session.lock().bot_config.clone());
    if let Some(path) = app.db(move |c| gate(c, &inner, config.as_ref())).await? { return Ok(redirect(&ctx, path)) }
    begin(&ctx);
    exchange_render(&app, &ctx, StatusCode::OK).await
}

/// POST .../pick_exchange: the venue joins the session as the form sent it; a blank one re-renders the step (422).
pub async fn exchange_create(State(app): State<App>, Extension(ctx): Extension<Ctx>) -> Result<Response, WebError> {
    if ctx.user().is_none() { return Ok(auth::unauthenticated(&ctx)) }
    if let Some(answer) = expired(&ctx) { return Ok(answer) }
    let (inner, config) = (app.clone(), ctx.session.lock().bot_config.clone());
    if let Some(path) = app.db(move |c| gate(c, &inner, config.as_ref())).await? { return Ok(redirect(&ctx, path)) }
    let Some(exchange) = ctx.params.form(EXCHANGE_FIELD).or_else(|| ctx.params.query(EXCHANGE_FIELD)).map(str::to_string) else { return Ok(layout::bad_request()) };
    if crate::v2::blank(&exchange) { return exchange_render(&app, &ctx, StatusCode::UNPROCESSABLE_ENTITY).await }
    let (view, user, id) = (ctx.clone(), ctx.user().map_or(0, |u| u.id), super::to_i(&json!(exchange)));
    let Some(picked) = app.db(move |c| Ok(super::picked(c, &view, user, id)?)).await? else { return Ok(layout::missing()) };
    {
        let mut data = ctx.session.lock();
        let config = data.bot_config.get_or_insert_with(|| json!({}));
        if !config.is_object() { *config = json!({}); }
        config["exchange_id"] = json!(exchange);
        super::keep_pick(config, picked);
    }
    Ok(redirect(&ctx, KEY_NEW))
}

struct QuoteRow { item: Item, pills: Vec<Pill>, more: i64 }

#[derive(Template)]
#[template(path = "wizard/index/pick_spendable_asset.html")]
struct QuoteStep { search: String, create_url: String, csrf: String, rows: Vec<QuoteRow> }

/// The quote step: Bots::DcaIndex#available_assets_for_current_settings (the quotes in which the venue lists at least three of
/// the index's members; Top Coins any three) ranked or searched, one page of them, each with the index's members it pairs
/// with on the venue (top_base_assets_by_quote_for_current_setup), by market-cap rank.
/// `base_asset_ids if coin_ids.present?`: a category index's members exported for the venue's class, as asset ids, narrowing
/// only when any is an Asset (JSON text for `?2` of `available_quotes`).
fn narrowed(c: &Connection, settings: &Map<String, Value>, class: &str) -> Result<Option<String>, WebError> {
    let category = settings.get("index_type").and_then(Value::as_str) == Some("category")
        && settings.get("index_category_id").and_then(Value::as_str).is_some_and(|id| !crate::v2::blank(id));
    if !category { return Ok(None); }
    let coins = index_row(c, settings)?.map(|index| index.top_coins_for_exchange(class)).unwrap_or_default();
    let ids: Vec<i64> = if coins.is_empty() { vec![] } else {
        let mut s = c.prepare("SELECT id FROM assets WHERE external_id IN (SELECT value FROM json_each(?1))")?;
        let ids = s.query_map([json!(coins).to_string()], |r| r.get(0))?.collect::<Result<_, _>>()?;
        ids
    };
    Ok((!ids.is_empty()).then(|| json!(ids).to_string()))
}

/// Bots::DcaIndex#available_assets_for_current_settings(asset_type: :quote_asset): the quotes MINIMUM_SUPPORTED_COINS of
/// the index's members trade against on the venue (`?1` the venue's id, `?2` `narrowed`).
fn available_quotes() -> String {
    format!("id IN (SELECT quote_asset_id FROM tickers WHERE available = 1 AND trading_enabled = 1 \
             AND exchange_id IN (SELECT id FROM exchanges WHERE (?1 IS NULL AND available = 1) OR id = ?1) \
             AND (?2 IS NULL OR base_asset_id IN (SELECT value FROM json_each(?2))) GROUP BY quote_asset_id HAVING COUNT(*) >= {MINIMUM_SUPPORTED_COINS})")
}

/// The quote step's offer, `find_by(symbol:)` (BotApi::Bots::CreateIndex): the first such asset of that symbol.
pub fn quote_asset(c: &Connection, exchange: i64, class: &str, settings: &Map<String, Value>, symbol: &str) -> Result<Option<i64>, WebError> {
    let narrowed = narrowed(c, settings, class)?;
    Ok(c.query_row(&format!("SELECT id FROM assets WHERE symbol = ?3 AND {} ORDER BY id LIMIT 1", available_quotes()),
                   rusqlite::params![exchange, narrowed, symbol], |r| r.get(0)).optional()?)
}

fn quote_page(c: &Connection, ctx: &Ctx, csrf: &str, config: Option<&Value>) -> Result<(String, String), WebError> {
    let settings = settings_of(config);
    let venue = super::keys::venue(c, exchange_id(config))?;
    let index = index_row(c, &settings)?;
    let members = |venue: &super::keys::Venue| index.as_ref().map(|index| index.top_coins_for_exchange(&venue.class)).unwrap_or_default();
    let narrowed = match &venue { Some(venue) => narrowed(c, &settings, &venue.class)?, None => None };
    let available = available_quotes();
    let all = search::ranked_rows(c, &available, vec![venue.as_ref().map(|v| v.id).into(), narrowed.into()], ctx.params.query("query"))?;
    let page = search::page_of(all, ctx.params.query("offset").map_or(0, search::to_i));
    // top_base_assets_by_quote_for_current_setup.
    let mut by_quote: Vec<(i64, Pill)> = vec![];
    if let Some(venue) = &venue {
        let coins = members(venue);
        if index.is_some() && !coins.is_empty() {
            let mut s = c.prepare("SELECT t.quote_asset_id, a.id, a.symbol, a.color FROM tickers t JOIN assets a ON a.id = t.base_asset_id \
                                   WHERE t.available = 1 AND t.trading_enabled = 1 AND t.exchange_id = ?1 AND a.external_id IN (SELECT value FROM json_each(?2)) \
                                   ORDER BY (SELECT MIN(CAST(j.key AS INTEGER)) FROM json_each(?2) j WHERE j.value = a.external_id), t.id")?;
            // The index's own order (largest first), ties in ticker order: market_cap_rank is a crypto ranking, and stocks have none.
            for row in s.query_map(rusqlite::params![venue.id, json!(coins).to_string()], |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?)))? {
                let (quote, id, symbol, color) = row?;
                let Some(quote) = quote else { continue };
                by_quote.push((quote, Pill { id, symbol: symbol.unwrap_or_default(), color: colors::pill_color(color.as_deref()).ok_or_else(|| WebError::Config("an asset colour 2.x cannot read".into()))? }));
            }
        }
    }
    let mut rows = vec![];
    for item in search::items(page)? {
        let mut all: Vec<Pill> = vec![];
        by_quote.retain_mut(|(quote, pill)| if *quote == item.id { all.push(Pill { id: pill.id, symbol: std::mem::take(&mut pill.symbol), color: std::mem::take(&mut pill.color) }); false } else { true });
        let more = all.len() as i64 - ROW_PILLS as i64;
        all.truncate(ROW_PILLS);
        rows.push(QuoteRow { item, pills: all, more });
    }
    let content = QuoteStep { search: search_box("asset-picker", &ctx.path(QUOTE_NEW), "USD")?, create_url: ctx.path(&format!("{QUOTE}{}", super::bound_query(config))), csrf: csrf.to_string(), rows }.render()?;
    Ok((index_track(c, ctx, csrf, config, At::Quote, venue.map(|venue| venue.name))?, content))
}

async fn quote_render(app: &App, ctx: &Ctx, status: StatusCode, flash_now: Vec<(&'static str, String)>) -> Result<Response, WebError> {
    let config = ctx.session.lock().bot_config.clone();
    render(app, ctx, status, flash_now, move |c, ctx, csrf| quote_page(c, ctx, csrf, config.as_ref())).await
}

/// What the quote step does before its page: no market data or no index, the Index view; the key not correct, the key step; an
/// index bot this engine would not run, refused.
enum QuoteGate { To(&'static str), Refused, Open }

fn quote_gate(c: &Connection, app: &App, user: i64, config: Option<&Value>, check_key: bool) -> Result<QuoteGate, WebError> {
    if let Some(path) = gate(c, app, config)? { return Ok(QuoteGate::To(path)) }
    if check_key && !step_complete(c, user, config, Step::Api)? { return Ok(QuoteGate::To(KEY_NEW)) }
    let class = super::keys::venue(c, exchange_id(config))?.map(|venue| venue.class).unwrap_or_default();
    Ok(if refusal(c, app, &class)?.is_some() { QuoteGate::Refused } else { QuoteGate::Open })
}

/// GET .../pick_spendable_asset/new.
pub async fn quote_new(State(app): State<App>, Extension(ctx): Extension<Ctx>) -> Result<Response, WebError> {
    let Some(user) = ctx.user().cloned() else { return Ok(auth::unauthenticated(&ctx)) };
    let (inner, config) = (app.clone(), ctx.session.lock().bot_config.clone());
    match app.db(move |c| quote_gate(c, &inner, user.id, config.as_ref(), true)).await? {
        QuoteGate::To(path) => Ok(redirect(&ctx, path)),
        QuoteGate::Refused => Ok(layout::not_ported_for(&ctx)),
        QuoteGate::Open => quote_render(&app, &ctx, StatusCode::OK, vec![]).await,
    }
}

/// What saving the bot came to.
enum Saved { Created(i64), Invalid(String), Stale }

/// POST .../pick_spendable_asset: the quote joins the session's settings with the index wizard's defaults (quote_amount 100,
/// interval week, allocation_flattening 0.0, where none is set), and the bot is saved: created, not started. A blank quote
/// re-renders the step (422); a bot 2.x would not save re-renders it with the reason, the session keeping what was merged.
pub async fn quote_create(State(app): State<App>, Extension(ctx): Extension<Ctx>) -> Result<Response, WebError> {
    let Some(user) = ctx.user().cloned() else { return Ok(auth::unauthenticated(&ctx)) };
    if let Some(answer) = expired(&ctx) { return Ok(answer) }
    let (inner, held) = (app.clone(), ctx.session.lock().bot_config.clone());
    match app.db(move |c| quote_gate(c, &inner, user.id, held.as_ref(), false)).await? {
        QuoteGate::To(path) => return Ok(redirect(&ctx, path)),
        QuoteGate::Refused => return Ok(layout::not_ported_for(&ctx)),
        QuoteGate::Open => {}
    }
    let Some(quote) = ctx.params.form(QUOTE_FIELD).or_else(|| ctx.params.query(QUOTE_FIELD)).map(str::to_string) else { return Ok(layout::bad_request()) };
    // #710 7a §2: a form rendered for another pick than the session's now (two tabs) makes nothing.
    let stale = || super::stream(StatusCode::CONFLICT, crate::web::turbo::redirect(&ctx.path(QUOTE_NEW)));
    if !super::still_bound(&ctx, ctx.session.lock().bot_config.as_ref()) { return Ok(stale()) }
    if crate::v2::blank(&quote) { return quote_render(&app, &ctx, StatusCode::UNPROCESSABLE_ENTITY, vec![]).await }
    let config = {
        let mut data = ctx.session.lock();
        let config = data.bot_config.get_or_insert_with(|| json!({}));
        if !config.is_object() { *config = json!({}); }
        let settings = &mut config["settings"];
        if !settings.is_object() { *settings = json!({}); }
        settings["quote_asset_id"] = json!(search::to_i(&quote));
        // Bots::WizardDefaults::INDEX, `||=`.
        for (key, value) in [("quote_amount", json!(100)), ("interval", json!("week")), ("allocation_flattening", json!(0.0))] {
            if matches!(settings.get(key), None | Some(Value::Null | Value::Bool(false))) { settings[key] = value; }
        }
        config.clone()
    };
    let (inner, locale) = (app.clone(), ctx.locale);
    let saved = app.db(move |c| {
        let tx = model::immediate(c)?;
        let mut config = config;
        super::create::lock_limit_orders(&tx, &mut config)?;
        let bot = create::build(&tx, &config, locale)?;
        let errors = create::validate(&bot, locale);
        if !errors.is_empty() { return Ok(Saved::Invalid(crate::web::bot::draft::sentence(&errors.iter().map(String::as_str).collect::<Vec<_>>(), locale))) }
        let Ok(account) = super::bot_account(&tx, user.id, Some(&config))? else { return Ok(Saved::Stale) };
        let account = account.filter(|a| a.id.is_some());
        let id = create::insert(&tx, user.id, bot, account, inner.now())?;
        if let Err(refusal) = eligibility::guard(&tx, &inner.cipher, Some(id)) {
            return Ok(Saved::Invalid(i18n::text(locale, "engine.write_refused", &[("reason", i18n::Arg::Text(&refusal.reason()))])));
        }
        tx.commit()?;
        inner.wake_engine();
        Ok(Saved::Created(id))
    }).await?;
    match saved {
        Saved::Created(id) => {
            ctx.session.lock().bot_config = None;
            Ok(super::stream(StatusCode::OK, crate::web::turbo::redirect(&ctx.path(&format!("/bots/{id}")))))
        }
        Saved::Invalid(message) => quote_render(&app, &ctx, StatusCode::UNPROCESSABLE_ENTITY, vec![(flash::ALERT, message)]).await,
        Saved::Stale => Ok(stale()),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn truncate_keeps_150_characters() {
        assert_eq!(super::truncate("short"), "short");
        let long = "é".repeat(151);
        assert_eq!(super::truncate(&long), format!("{}...", "é".repeat(147)));
        assert_eq!(super::truncate(&"a".repeat(150)), "a".repeat(150));
    }
}
