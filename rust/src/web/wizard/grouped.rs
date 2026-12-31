//! PLAN index-as-ingredient slice 6 (D-INDEX-JOINS-BASKET): an index picked on the Assets step joins the selection beside the
//! assets and the other indexes instead of replacing them.
//!
//! The session holds a selection in one of two forms. **Lone** (no asset, one index): the index wizard's own top-level keys,
//! exactly as before, so its steps, gates and save (`Bots::DcaIndex`) are untouched. **Mixed** (anything else holding an
//! index): `base_asset_ids` beside `index_ids`, the picked `indices` row ids (integers: a hundred ingredients stay well inside
//! the session cookie); names and members are read from the rows. `write_selection` is the one writer of both forms.
//!
//! A mixed selection goes the basket's way (the multi namespace) and is saved as one grouped `Bots::DcaMultiAsset`. Every
//! decision on it (the venues listed and posted, the key step, the broker shortcut, the quotes listed, the save) asks
//! `eligible`. The lone index keeps the index wizard's own, weaker gates: the explicit exception the plan names.
use super::index::{self, Pill};
use super::{array, basket_ids, dig, index_chosen, to_i, INDEX_IDS_KEY};
use crate::web::layout::Ctx;
use crate::web::{App, WebError};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::HashSet;

/// A mixed selection's index rows, in pick order, without blanks and repeats.
pub fn mixed_rows(config: Option<&Value>) -> Vec<i64> {
    let mut rows: Vec<i64> = vec![];
    for row in array(dig(config, INDEX_IDS_KEY)).iter().map(to_i).filter(|row| *row > 0) {
        if !rows.contains(&row) { rows.push(row); }
    }
    rows
}

/// The row a lone index stands for: the first `indices` row of the index it follows the picker shows (`index::tiles`: a
/// data-api row only on a data-api install), in its order.
fn lone_row(c: &Connection, app: &App, config: Option<&Value>) -> Result<Option<i64>, WebError> {
    if !index_chosen(config) { return Ok(None) }
    let followed = index::followed(config.and_then(|config| config.get("settings")).and_then(Value::as_object));
    let deltabadger = crate::web::bots::market_data(c, app)?.0;
    Ok(c.query_row("SELECT id FROM indices WHERE external_id = ?1 AND (?2 OR source != 'deltabadger') \
                    ORDER BY CASE source WHEN 'deltabadger' THEN 0 WHEN 'internal' THEN 1 ELSE 2 END, weight DESC, market_cap DESC, id LIMIT 1",
                   rusqlite::params![followed, deltabadger], |r| r.get(0)).optional()?)
}

/// Every index the selection holds, in pick order: the mixed rows, else the lone index's row.
pub fn held_rows(c: &Connection, app: &App, config: Option<&Value>) -> Result<Vec<i64>, WebError> {
    let rows = mixed_rows(config);
    if !rows.is_empty() { return Ok(rows) }
    Ok(lone_row(c, app, config)?.into_iter().collect())
}

/// The external ids of the held indexes whose row still exists (what the Index view leaves out).
pub fn held_external_ids(c: &Connection, app: &App, config: Option<&Value>) -> Result<Vec<String>, WebError> {
    let mut ids = vec![];
    for row in held_rows(c, app, config)? {
        if let Some(id) = c.query_row("SELECT external_id FROM indices WHERE id = ?1", [row], |r| r.get::<_, Option<String>>(0)).optional()?.flatten() { ids.push(id); }
    }
    Ok(ids)
}

/// A held index as the track's stack and the chosen list's row draw it: its row id (what its × posts), its name, its first
/// members. A row no longer in the catalogue is named "Index", with no members, and stays removable.
pub struct Held { pub row: i64, pub name: String, pub pills: Vec<Pill> }

fn held_of(c: &Connection, ctx: &Ctx, rows: &[i64]) -> Result<Vec<Held>, WebError> {
    if rows.is_empty() { return Ok(vec![]) }
    let mut tiles = index::tiles(c, &ctx.app, None)?;
    Ok(rows.iter().map(|row| match tiles.iter().position(|tile| tile.row_id == *row) {
        Some(at) => { let tile = tiles.swap_remove(at); Held { row: *row, name: tile.name, pills: tile.pills } }
        None => Held { row: *row, name: ctx.t("bot.setup.kind.index"), pills: vec![] },
    }).collect())
}

/// The chosen list's index rows: every held index, the lone one too.
pub fn held(c: &Connection, ctx: &Ctx, config: Option<&Value>) -> Result<Vec<Held>, WebError> { held_of(c, ctx, &held_rows(c, &ctx.app, config)?) }

/// The track's stacks: every held index, the lone one too (the Asset view draws it as the Index view does).
pub fn stacks(c: &Connection, ctx: &Ctx, config: Option<&Value>) -> Result<Vec<Held>, WebError> { held(c, ctx, config) }

/// The lone index's keys, as the Index view's pick writes them: Top as four nulls with its type, a category by id, the name
/// its row shows and the count prefix.
pub fn lone_keys(settings: &mut Map<String, Value>, category: Option<&str>, name: Option<String>) {
    match category {
        Some(id) => {
            let prefix = super::index_create::count_named(Some(id)).map(|(prefix, _)| prefix);
            settings.insert("index_type".into(), json!("category"));
            settings.insert("index_category_id".into(), json!(id));
            settings.insert("index_name".into(), json!(name));
            settings.insert("index_name_prefix".into(), json!(prefix));
        }
        None => {
            for key in ["index_type", "index_category_id", "index_name", "index_name_prefix"] { settings.insert(key.into(), Value::Null); }
            settings.insert("index_type".into(), json!("top"));
        }
    }
}

/// The one writer of a selection: every wizard key but the exchange goes, a lone index's keys too, then the canonical form of
/// `ids` and `rows`. One index and no asset is the lone form, written from its row (one no longer in the catalogue stays in
/// the mixed form, so its × is still drawn); anything else the mixed form. An empty list is not written.
pub fn write_selection(c: &Connection, config: &mut Value, ids: &[i64], rows: &[i64]) -> Result<(), WebError> {
    if !config.is_object() { *config = json!({}); }
    super::reset_keys_but_exchange(config);
    for key in super::INDEX_KEYS { super::delete_path(config, key); }
    if ids.is_empty() && rows.is_empty() { return Ok(()) }
    let lone: Option<Option<Texts3>> = match (ids, rows) {
        ([], [row]) => Some(c.query_row("SELECT external_id, source, name FROM indices WHERE id = ?1 AND external_id IS NOT NULL", [row], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?),
        _ => None,
    };
    if !config["settings"].is_object() { config["settings"] = json!({}); }
    let settings = config["settings"].as_object_mut().expect("an object, made one above");
    match lone {
        // The name the Index view's row shows (index::tiles), which its pick posts.
        Some(Some((external_id, source, name))) => {
            let shown = super::index_create::count_named(Some(&external_id)).map_or_else(|| name.unwrap_or_default(), |(_, named)| named.to_string());
            lone_keys(settings, (source.as_deref() != Some("internal")).then_some(external_id.as_str()), Some(shown))
        }
        // A row the catalogue no longer has stays a pick, drawn as "Index" and removable; its save is refused.
        Some(None) | None => {
            if !ids.is_empty() { settings.insert("base_asset_ids".into(), json!(ids)); }
            if !rows.is_empty() { settings.insert(INDEX_IDS_KEY[1].into(), json!(rows)); }
        }
    }
    Ok(())
}

/// What a quote form drawn for a mixed selection carries (`selection=`), so a form drawn before the selection or the venue
/// changed saves nothing (a pick that binds no account names no venue in the form's URL).
pub fn digest(config: Option<&Value>) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(json!([super::exchange_id(config), basket_ids(config), mixed_rows(config)]).to_string()))[..16].to_string()
}

/// Text columns of an `indices` row as `write_selection` and `eligible` read them.
type Texts3 = (String, Option<String>, Option<String>);
type Texts4 = (Option<String>, Option<String>, Option<String>, Option<String>);

/// Bots::Index MINIMUM_SUPPORTED_COINS.
const MINIMUM_MEMBERS: usize = 3;

/// The one eligibility check of a grouped create: whether a bot of `assets` and the index `rows` could be made on `exchange`
/// (at `quote`, or at some quote the venue lists). It requires an available venue this engine runs index bots on
/// (`index::refusal`) with a ranking provider the engine can read, each row still in the catalogue, not retired, naming the venue (Top, no venue named, or the venue's
/// type); and one quote, USD on Alpaca, at which every asset trades and each index has at least three distinct
/// non-stablecoin members trading, counted on the ranking the engine derives from (`ranked_row`; the picked row's own list
/// while none is ranked).
pub fn eligible(c: &Connection, app: &App, exchange: i64, quote: Option<i64>, assets: &[i64], rows: &[i64]) -> Result<bool, WebError> {
    Ok(!admitting(c, app, Some(exchange), quote, assets, rows, false)?.is_empty())
}

/// A (venue, quote) at which every asset of a selection trades, on a venue the grouped gates pass, with the non-stablecoin
/// members (external ids) an index would count there.
pub struct Market { pub exchange: i64, pub quote: i64, class: String, traded: HashSet<String> }

/// An `indices` row as `eligible` judges it: Top (internal), the venue types it names, its ranking's members.
pub struct IndexRow { internal: bool, named: Vec<String>, members: Vec<String> }

/// The row `row`, unless it is gone or retired.
pub fn index_row(c: &Connection, row: i64) -> Result<Option<IndexRow>, WebError> {
    use crate::engine::index as engine;
    let found: Option<Texts4> = c.query_row(
        "SELECT external_id, source, top_coins, available_exchanges FROM indices WHERE id = ?1", [row], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).optional()?;
    let Some((Some(external_id), source, top_coins, venues)) = found else { return Ok(None) };
    if engine::retired(c, &external_id)? { return Ok(None) }
    let named = venues.and_then(|text| serde_json::from_str::<Value>(&text).ok()).and_then(|v| v.as_object().map(|o| o.keys().cloned().collect())).unwrap_or_default();
    let ranking = engine::ranked_row(c, &external_id)?.map_or(top_coins, |ranked| ranked.top_coins).unwrap_or_else(|| "[]".into());
    let members = serde_json::from_str::<Vec<Value>>(&ranking).unwrap_or_default().into_iter().filter_map(|id| id.as_str().map(str::to_string)).collect();
    Ok(Some(IndexRow { internal: source.as_deref() == Some("internal"), named, members }))
}

/// Whether `row` can be followed at `market`: it names the venue's type (or none, or is Top), and at least three distinct
/// members trade there.
pub fn fits(row: &IndexRow, market: &Market) -> bool {
    if !row.internal && !row.named.is_empty() && !row.named.contains(&market.class) { return false }
    let traded: HashSet<&String> = row.members.iter().filter(|id| market.traded.contains(*id)).collect();
    traded.len() >= MINIMUM_MEMBERS
}

/// The markets at which `assets` and the index `rows` make one grouped bot (`venue`, `quote` narrowing them). `brokers_only`:
/// a stock selection picked asset first goes by way of a stock broker, at USD (assets::advance).
pub fn admitting(c: &Connection, app: &App, venue: Option<i64>, quote: Option<i64>, assets: &[i64], rows: &[i64], brokers_only: bool) -> Result<Vec<Market>, WebError> {
    let mut held = vec![];
    for row in rows { match index_row(c, *row)? { Some(found) => held.push(found), None => return Ok(vec![]) } }
    Ok(markets(c, app, venue, quote, assets, brokers_only)?.into_iter().filter(|market| held.iter().all(|row| fits(row, market))).collect())
}

/// The markets of `assets` (`eligible_pairs`) on venues this engine runs grouped bots on with a ranking provider it can read
/// (`index::refusal`; a selected provider without its credentials is none). Alpaca only at USD.
fn markets(c: &Connection, app: &App, venue: Option<i64>, quote: Option<i64>, assets: &[i64], brokers_only: bool) -> Result<Vec<Market>, WebError> {
    if !crate::engine::eligibility::index_data(c)? { return Ok(vec![]) }
    let usd = super::usd_asset(c)?;
    let pairs = crate::web::bot::search::eligible_pairs(c, &crate::web::bot::search::Basket { exchange_id: venue, quote_asset_id: quote, base_asset_ids: assets.to_vec() })?;
    let mut classes: Vec<(i64, Option<String>)> = vec![];
    let mut traded = c.prepare_cached("SELECT DISTINCT a.external_id, a.category FROM assets a JOIN tickers t ON t.base_asset_id = a.id \
                                       WHERE a.external_id IS NOT NULL AND t.exchange_id = ?1 AND t.quote_asset_id = ?2 AND t.available = 1 AND t.trading_enabled = 1")?;
    let mut found = vec![];
    for (exchange, quote) in pairs {
        let class = match classes.iter().find(|(id, _)| *id == exchange) {
            Some((_, class)) => class.clone(),
            None => {
                let class: Option<String> = c.query_row("SELECT type FROM exchanges WHERE id = ?1 AND available = 1", [exchange], |r| r.get(0)).optional()?.flatten();
                let class = match class { Some(class) if !crate::web::bot::retired_type(&class) && index::refusal(c, app, &class)?.is_none() => Some(class), _ => None };
                classes.push((exchange, class.clone()));
                class
            }
        };
        let Some(class) = class else { continue };
        if super::assets::broker(&class) && Some(quote) != usd { continue }
        if brokers_only && !(super::assets::broker(&class) && Some(quote) == usd) { continue }
        let traded = traded.query_map(rusqlite::params![exchange, quote], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?
            .filter_map(|row| row.map(|(id, category)| (!crate::engine::index::stablecoin(category.as_deref(), &id)).then_some(id)).transpose())
            .collect::<Result<_, _>>()?;
        found.push(Market { exchange, quote, class, traded });
    }
    Ok(found)
}

/// `eligible` for the session's selection.
pub fn session_eligible(c: &Connection, app: &App, config: Option<&Value>, exchange: i64, quote: Option<i64>) -> Result<bool, WebError> {
    eligible(c, app, exchange, quote, &basket_ids(config), &mixed_rows(config))
}

/// Whether the session holds a mixed selection.
pub fn mixed(config: Option<&Value>) -> bool { !mixed_rows(config).is_empty() }

/// What the Assets step may still add to the session's selection: the markets where it runs as one grouped bot
/// (`admitting`, the check Next makes), or None while the selection holds nothing to narrow by. A stock selection picked
/// asset first only counts stock brokers at USD (Next's broker routing), and so does a stock added to it.
pub struct Room { pub markets: Vec<Market>, asset_first: bool, usd: Option<i64> }

pub fn room(c: &Connection, app: &App, config: Option<&Value>) -> Result<Option<Room>, WebError> {
    // The assets Next sees: a row gone from the catalogue is not one (assets::chosen).
    let ids: Vec<i64> = super::chips(c, &super::chosen_ids(config))?.iter().map(|chip| chip.id).collect();
    let rows = held_rows(c, app, config)?;
    if ids.is_empty() && rows.is_empty() { return Ok(None) }
    let asset_first = super::current_variant(config) == super::Variant::AssetFirst;
    let stocks = asset_first && super::assets::stock_basket(c, &ids)?;
    let venue = super::assets::venue_in_force(c, config)?;
    Ok(Some(Room { markets: admitting(c, app, venue, None, &ids, &rows, stocks)?, asset_first, usd: super::usd_asset(c)? }))
}

impl Room {
    /// Whether the index row `row` can join.
    pub fn takes_index(&self, c: &Connection, row: i64) -> Result<bool, WebError> {
        Ok(index_row(c, row)?.is_some_and(|row| self.markets.iter().any(|market| fits(&row, market))))
    }

    /// The assets that can join, each with the venues it would run on (in id order), `chosen` left out.
    pub fn assets(&self, c: &Connection, chosen: &[i64]) -> Result<std::collections::BTreeMap<i64, Vec<i64>>, WebError> {
        let mut found: std::collections::BTreeMap<i64, Vec<i64>> = Default::default();
        let mut s = c.prepare_cached("SELECT DISTINCT t.base_asset_id, a.category FROM tickers t JOIN assets a ON a.id = t.base_asset_id \
                                      WHERE t.exchange_id = ?1 AND t.quote_asset_id = ?2 AND t.available = 1 AND t.trading_enabled = 1")?;
        for market in &self.markets {
            let broker = super::assets::broker(&market.class) && Some(market.quote) == self.usd;
            for row in s.query_map(rusqlite::params![market.exchange, market.quote], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)))? {
                let (id, category) = row?;
                if chosen.contains(&id) || (self.asset_first && category.as_deref() == Some("Stock") && !broker) { continue }
                let venues = found.entry(id).or_default();
                if !venues.contains(&market.exchange) { venues.push(market.exchange); }
            }
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_rows_read_ids_in_pick_order_once() {
        assert_eq!(mixed_rows(Some(&json!({"settings": {"index_ids": [3, "2", 3, 0, null]}}))), vec![3, 2]);
        assert!(mixed_rows(Some(&json!({"settings": {"index_type": "top"}}))).is_empty(), "a lone index is not mixed");
    }

    #[test]
    fn the_digest_follows_the_selection() {
        let a = json!({"settings": {"base_asset_ids": [16], "index_ids": [2]}});
        let b = json!({"settings": {"base_asset_ids": [16]}});
        assert_ne!(digest(Some(&a)), digest(Some(&b)));
        assert_eq!(digest(Some(&a)), digest(Some(&json!({"settings": {"base_asset_ids": ["16"], "index_ids": [2]}}))));
        // A form drawn on one venue saves nothing on another (a pick that binds no account names none in its URL).
        let on = |venue: &str| digest(Some(&json!({"exchange_id": venue, "settings": {"base_asset_ids": [16], "index_ids": [2]}})));
        assert_ne!(on("3"), on("4"));
    }

    #[test]
    fn removing_down_to_one_index_restores_the_lone_keys() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE indices (id INTEGER PRIMARY KEY, external_id TEXT, source TEXT, name TEXT);
                         INSERT INTO indices VALUES (2, 'top-coins', 'internal', 'Top Coins'), (3, 'layer-1', 'coingecko', 'Layer 1');").unwrap();
        let mut config = json!({"exchange_id": "3", "settings": {"base_asset_ids": [16], "index_ids": [2, 3]}});
        write_selection(&c, &mut config, &[], &[3]).unwrap();
        assert_eq!(config, json!({"exchange_id": "3", "settings": {"index_type": "category", "index_category_id": "layer-1", "index_name": "Layer 1", "index_name_prefix": null}}));
        write_selection(&c, &mut config, &[], &[2]).unwrap();
        assert_eq!(config["settings"], json!({"index_type": "top", "index_category_id": null, "index_name": null, "index_name_prefix": null}));
        // Back to mixed, then a row the catalogue no longer has left alone: it stays a pick (drawn as "Index", removable).
        write_selection(&c, &mut config, &[16], &[2]).unwrap();
        assert_eq!(config["settings"], json!({"base_asset_ids": [16], "index_ids": [2]}));
        write_selection(&c, &mut config, &[], &[9]).unwrap();
        assert_eq!(config["settings"], json!({"index_ids": [9]}));
    }

    #[test]
    fn one_index_and_no_asset_is_stored_as_today() {
        let mut settings = Map::new();
        lone_keys(&mut settings, None, Some("ignored".into()));
        assert_eq!(Value::Object(settings), json!({"index_type": "top", "index_category_id": null, "index_name": null, "index_name_prefix": null}));
        let mut settings = Map::new();
        lone_keys(&mut settings, Some("layer-1"), Some("Layer 1".into()));
        assert_eq!(Value::Object(settings), json!({"index_type": "category", "index_category_id": "layer-1", "index_name": "Layer 1", "index_name_prefix": null}));
    }
}
