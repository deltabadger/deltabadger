//! Tax::PriceService and Tax::AssetIdentity for
//! the walk: a symbol's price on a day, read from `historical_prices` and fetched from data-api where 2.x fetches it
//! (`prefetch`, `fetch_single_price`), fiat converted at the ECB's rates (`convert_fiat`) with 2.x's BTC cross when a
//! rate is missing, and the warnings every lookup that found nothing leaves (a price nobody has is a zero and a
//! warning: the figure is incomplete, never refused).
//!
//! A pass reads the database once (`Reference`, `FxTable`); a fetch is made inline, at the lookup 2.x makes it at,
//! through a `Fetcher` (the job hands the request to its runtime thread and blocks for the answer), and what it brings
//! serves the rest of the pass, as 2.x's `@price_cache` does.
use crate::tracker::spellings::Label;
use super::fx::FxTable;
use super::rows::Stored;
use super::{fiat, stable};
use crate::figures::{at::At, dec::Dec, FiguresError};
use crate::jobs::data_api::ApiError;
use crate::jobs::market::Feed;
use crate::venue::http::Transport;
use chrono::{Days, NaiveDate};
use rusqlite::{Connection, OptionalExtension};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Tax::PriceService::SINGLE_PRICE_WINDOW: half the window asked for around one day.
pub const SINGLE_PRICE_WINDOW: u64 = 60;

/// One range of daily prices 2.x fetches (Tax::PriceService#fetch_price_range).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fetch { pub coin: String, pub symbol: String, pub currency: String, pub from: NaiveDate, pub to: NaiveDate }

impl Fetch {
    pub fn usd(coin: String, symbol: String, from: NaiveDate, to: NaiveDate) -> Fetch { Fetch { coin, symbol, currency: "USD".into(), from, to } }
}

/// Where a pass's fetches go: `range` makes the request for the days `have` lacks, stores what came back, and returns
/// the new days' prices (an empty answer when data-api had none). An `Err` ends the walk (a transport failure 2.x
/// raises out of the job, or a provider this build does not fetch from).
pub trait Fetcher { fn range(&mut self, f: &Fetch, have: &HashSet<NaiveDate>) -> Result<Vec<(NaiveDate, Dec)>, String>; }

/// A fetcher for passes that must ask nothing: every request is an error.
pub struct NoFetch;
impl Fetcher for NoFetch {
    fn range(&mut self, f: &Fetch, _: &HashSet<NaiveDate>) -> Result<Vec<(NaiveDate, Dec)>, String> { Err(format!("unexpected price fetch for {} {}..{}", f.symbol, f.from, f.to)) }
}

/// A fetcher that asks nothing and finds nothing: every lookup it is asked for stays a warning.
pub struct Unfetched;
impl Fetcher for Unfetched {
    fn range(&mut self, _: &Fetch, _: &HashSet<NaiveDate>) -> Result<Vec<(NaiveDate, Dec)>, String> { Ok(vec![]) }
}

/// A venue as a symbol is read on it: its id, `name_id`, and whether it is a stock venue (Exchange#stock_venue?).
#[derive(Clone, Debug, PartialEq)]
pub struct Venue { pub id: i64, pub name_id: String, pub stock: bool }

impl Venue {
    pub fn alpaca(c: &Connection) -> Result<Venue, FiguresError> {
        let id: Option<i64> = c.query_row("SELECT id FROM exchanges WHERE type = ?1 ORDER BY id LIMIT 1", [super::VENUE_TYPE], |r| r.get(0)).optional()?;
        Ok(Venue { id: id.unwrap_or(0), name_id: super::VENUE.into(), stock: true })
    }
}

/// Exchange::STOCK_TYPES.
pub(crate) const STOCK_TYPES: [&str; 2] = ["Exchanges::Alpaca", "Exchanges::Ibkr"];

/// Tax::AssetIdentity::ALIASES: (symbol, coin, venue, last day it holds).
type Alias = (&'static str, &'static str, Option<&'static str>, Option<(i32, u32, u32)>);
const ALIASES: [Alias; 9] = [
    // Binance renamed Terra's LUNA to LUNC on 2022-05-28 (its rows of that day are the old coin) and listed LUNA 2.0 only
    // on 2022-05-31; the general cut stays for other venues.
    ("LUNA", "terra-luna", Some("binance"), Some((2022, 5, 28))),
    ("LUNA", "terra-luna", None, Some((2022, 5, 27))),
    ("QUICK", "quick", None, Some((2023, 7, 20))),
    ("MATIC", "matic-network", None, None),
    ("LIT", "litentry", Some("binance"), None),
    ("GAL", "project-galaxy", Some("binance"), None),
    ("DAR", "mines-of-dalarnia", Some("binance"), None),
    ("PNT", "pnetwork", None, None),
    ("BURGER", "burger-swap", None, None),
];

fn ymd((y, m, d): (i32, u32, u32)) -> NaiveDate { NaiveDate::from_ymd_opt(y, m, d).unwrap_or(NaiveDate::MIN) }
fn fits(alias_venue: Option<&str>, venue: Option<&Venue>) -> bool { alias_venue.is_none_or(|v| venue.is_some_and(|venue| v == venue.name_id)) }

/// The coins Tax::AssetIdentity's aliases name (external ids).
pub fn alias_coins() -> impl Iterator<Item = &'static str> { ALIASES.iter().map(|(_, coin, _, _)| *coin) }

/// Tax::AssetIdentity.alias_coin.
pub fn alias_coin(symbol: &str, venue: Option<&Venue>, at: Option<NaiveDate>) -> Option<String> {
    if symbol.trim().is_empty() { return None; }
    ALIASES.iter()
        .find(|(s, _, v, until)| *s == symbol && fits(*v, venue) && until.is_none_or(|u| at.is_some_and(|at| at <= ymd(u))))
        .map(|(_, coin, _, _)| coin.to_string())
}

/// One catalogue asset: its id, external id and category.
pub type Asset = (i64, Option<String>, Option<String>);

/// A price key and the security it is one's (`price_key`).
pub type PriceKey = (String, Option<Asset>);

/// Tax::AssetIdentity::STOCK_CATEGORIES: the categories a broker's securities are filed under.
pub const STOCK_CATEGORIES: [&str; 4] = ["Stock", "Common Stock", "ETF", "Fund"];
fn security(a: &Asset) -> bool { a.2.as_deref().is_some_and(|c| STOCK_CATEGORIES.contains(&c)) }
fn crypto(a: &Asset) -> bool { a.2.as_deref() == Some("Cryptocurrency") }
/// The class a row's stored asset records: Some(true) a security, Some(false) a coin, None no asset or another category
/// (`classify`'s convention).
pub fn recorded_class(a: Option<&Asset>) -> Option<bool> { a.and_then(|a| if security(a) { Some(true) } else if crypto(a) { Some(false) } else { None }) }

/// What a pass reads of the catalogue, the venues and the stored prices, for the symbols it names: each table read in
/// one query, every row read a step of the open budget scope, and indexed in memory, so no lookup issues SQL.
#[derive(Default, Clone)]
pub struct Reference {
    /// The venue `listed_category` answers for.
    default: i64,
    /// `Exchange.find_by(type:)` per name_id: the first exchange of each type.
    venues: HashMap<String, Venue>,
    /// (exchange id, symbol) → the assets the venue lists under it, in ticker order, each once.
    listed: HashMap<(i64, String), Vec<Asset>>,
    /// symbol → every asset of the catalogue under it, by market rank.
    assets: HashMap<String, Vec<Asset>>,
    /// (price key: the symbol, or `stock:SYM`; currency) → day → the stored price, as 2.x reads the column.
    prices: HashMap<(String, String), BTreeMap<NaiveDate, Dec>>,
    /// The names a coin was recorded under in the user's whole history (`record_coins`).
    recorded_coins: HashSet<String>,
    /// Delisted coins (plan r10 §1.5): the owner's coin labels, printed label → the coin's external id (`learn`), and the
    /// labels of units no evidence identifies (never priced). A known label prints like no other identity, so the
    /// printed text names one coin.
    coins: HashMap<String, String>,
    unknown: HashSet<String>,
    /// The owner's security labels: the map resolved them, so nothing classifies them again by symbol.
    securities: HashSet<String>,
    /// Each learned coin's catalogue symbol, by external id (`official`).
    symbols: HashMap<String, String>,
    /// #710: what a duplicate account's rows, which no walk holds, recorded per (exchange id, symbol) (`record_coins`):
    /// classification evidence `PriceService::record` adds after the walk's own rows. Empty without a duplicate.
    duplicate_assets: Vec<(i64, String, Asset)>,
}

/// A coin's price key: `coin:<external id>`. A label's alphabet has no `:`, so no spelling or label is one.
pub fn coin_key(external_id: &str) -> String { format!("coin:{external_id}") }
fn coin_of_key(key: &str) -> Option<&str> { key.strip_prefix("coin:") }

impl Reference {
    /// The venues, and the catalogue and the prices of `symbols` (and of `stock:<symbol>`), in every currency.
    pub fn load(c: &Connection, default: &Venue, symbols: &HashSet<String>) -> Result<Reference, FiguresError> {
        let mut r = Reference { default: default.id, ..Reference::default() };
        let mut s = c.prepare("SELECT id, type FROM exchanges ORDER BY id")?;
        let mut q = s.query([])?;
        while let Some(row) = q.next()? {
            crate::figures::budget::charge(1, 0)?;
            let (id, kind): (i64, Option<String>) = (row.get(0)?, row.get(1)?);
            let Some(kind) = kind else { continue };
            let name = super::rows::name_id(&kind);
            r.venues.entry(name.clone()).or_insert(Venue { id, name_id: name, stock: STOCK_TYPES.contains(&kind.as_str()) });
        }
        let mut s = c.prepare("SELECT t.exchange_id, t.base, a.id, a.external_id, a.category FROM tickers t JOIN assets a ON a.id = t.base_asset_id ORDER BY t.id")?;
        let mut q = s.query([])?;
        while let Some(row) = q.next()? {
            crate::figures::budget::charge(1, 0)?;
            let (exchange, base): (i64, String) = (row.get(0)?, row.get(1)?);
            if symbols.contains(&base) {
                let asset: Asset = (row.get(2)?, row.get(3)?, row.get(4)?);
                let list = r.listed.entry((exchange, base)).or_default();
                if !list.iter().any(|a| a.0 == asset.0) { list.push(asset); }
            }
        }
        let mut s = c.prepare("SELECT symbol, id, external_id, category FROM assets ORDER BY market_cap_rank IS NULL, market_cap_rank, id")?;
        let mut q = s.query([])?;
        while let Some(row) = q.next()? {
            crate::figures::budget::charge(1, 0)?;
            let Some(symbol) = row.get::<_, Option<String>>(0)? else { continue };
            if symbols.contains(&symbol) { r.assets.entry(symbol).or_default().push((row.get(1)?, row.get(2)?, row.get(3)?)); }
        }
        // A coin key's prices (`coin:<id>`, delisted coins §1.5) are its coin's, in `asset_prices`.
        let ids: Vec<String> = symbols.iter().filter_map(|k| coin_of_key(k).map(str::to_string)).collect();
        r.coin_prices(c, &ids)?;
        let mut s = c.prepare("SELECT asset, currency, date, price FROM historical_prices")?;
        let mut q = s.query([])?;
        while let Some(row) = q.next()? {
            crate::figures::budget::charge(1, 0)?;
            let asset: String = row.get(0)?;
            // A coin's prices are its own table's (`learn`): a legacy row under `coin:…` text is no coin's price.
            if coin_of_key(&asset).is_some() { continue; }
            if !(symbols.contains(&asset) || asset.strip_prefix("stock:").is_some_and(|sym| symbols.contains(sym))) { continue; }
            let currency: String = row.get(1)?;
            let (Ok(day), Some(price)) = (NaiveDate::parse_from_str(&row.get::<_, String>(2)?, "%Y-%m-%d"), Dec::from_sql(row.get_ref(3)?)?) else { continue };
            r.prices.entry((asset, currency)).or_default().insert(day, price);
        }
        Ok(r)
    }

    /// `record_assets`' `@recorded_coins`: every name the user's rows recorded a coin under, filtered or not.
    pub fn record_coins(&mut self, c: &Connection, user_id: i64) -> Result<(), FiguresError> {
        // Classification (#710): a duplicate is the same venue account, so its rows are evidence of what an asset is, as on main.
        let mut s = c.prepare("SELECT DISTINCT t.base_currency FROM account_transactions t JOIN assets a ON a.id = t.base_asset_id \
                               WHERE t.user_id = ?1 AND a.category = 'Cryptocurrency'")?;
        let mut q = s.query([user_id])?;
        while let Some(row) = q.next()? { crate::figures::budget::charge(1, 0)?; self.recorded_coins.insert(row.get(0)?); }
        let duplicates = crate::identity::duplicate_ids(c, user_id)?;
        if duplicates.is_empty() { return Ok(()); }
        let list = duplicates.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        let mut s = c.prepare(&format!("SELECT t.exchange_id, t.base_currency, a.id, a.external_id, a.category FROM account_transactions t JOIN assets a ON a.id = t.base_asset_id \
                                        WHERE t.user_id = ?1 AND {} IN ({list}) ORDER BY t.id", crate::venue_ids::Scope::install(c)?.member_sql("t")))?;
        let mut q = s.query([user_id])?;
        while let Some(row) = q.next()? {
            crate::figures::budget::charge(1, 0)?;
            let Some(symbol) = row.get::<_, Option<String>>(1)? else { continue };
            self.duplicate_assets.push((row.get(0)?, symbol, (row.get(2)?, row.get(3)?, row.get(4)?)));
        }
        Ok(())
    }

    /// Delisted coins: the coin labels of `rows` (base, quote, fee) and Bitcoin (the ECB cross), and their prices in every
    /// currency from `asset_prices`; the labels no evidence identifies.
    pub fn learn(&mut self, c: &Connection, rows: &[Stored]) -> Result<(), FiguresError> {
        for r in rows {
            for l in std::iter::once(&r.base).chain(r.quote.as_ref()).chain(r.fee_currency.as_ref()) {
                if let Some(ext) = l.coin() { self.coins.insert(l.to_string(), ext.to_string()); }
                else if l.class() == super::spellings::Class::Unknown && l.keyed() { self.unknown.insert(l.to_string()); }
                else if l.class() == super::spellings::Class::Security && l.keyed() { self.securities.insert(l.to_string()); }
            }
        }
        let mut ids: Vec<&String> = self.coins.values().collect();
        let btc = "bitcoin".to_string();
        ids.push(&btc);
        ids.sort();
        ids.dedup();
        let ids: Vec<String> = ids.into_iter().cloned().collect();
        self.coin_symbols(c, &ids)?;
        self.coin_prices(c, &ids)
    }

    /// The catalogue's symbol of each coin `ids` (`official`), none on a store without the columns.
    fn coin_symbols(&mut self, c: &Connection, ids: &[String]) -> Result<(), FiguresError> {
        let n: i64 = c.query_row("SELECT count(*) FROM pragma_table_info('assets') WHERE name IN ('external_id', 'symbol')", [], |r| r.get(0))?;
        if n < 2 { return Ok(()); }
        for chunk in ids.chunks(500) {
            let marks = vec!["?"; chunk.len()].join(", ");
            let mut s = c.prepare(&format!("SELECT external_id, symbol FROM assets WHERE external_id IN ({marks}) AND symbol IS NOT NULL ORDER BY id"))?;
            let mut q = s.query(rusqlite::params_from_iter(chunk))?;
            while let Some(r) = q.next()? {
                crate::figures::budget::charge(1, 0)?;
                let (ext, symbol): (String, String) = (r.get(0)?, r.get(1)?);
                self.symbols.entry(ext).or_insert(symbol);
            }
        }
        Ok(())
    }

    /// The symbol an official list (the ESTV's Kursliste) names a label's coin by: the catalogue's, for a coin label
    /// (BTC (Bitcoin) beside the BTC ETF is listed as BTC); else the label itself.
    pub fn official<'a>(&'a self, label: &'a str) -> &'a str {
        self.coins.get(label).and_then(|ext| self.symbols.get(ext)).map_or(label, String::as_str)
    }

    /// The prices of coins `ids`, in every currency, from `asset_prices` (none on a store without it).
    fn coin_prices(&mut self, c: &Connection, ids: &[String]) -> Result<(), FiguresError> {
        let table: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'asset_prices')", [], |r| r.get(0))?;
        let ids = if table { ids } else { &[] };
        for chunk in ids.chunks(500) {
            let marks = vec!["?"; chunk.len()].join(", ");
            let mut s = c.prepare(&format!("SELECT external_id, currency, date, price FROM asset_prices WHERE external_id IN ({marks})"))?;
            let mut q = s.query(rusqlite::params_from_iter(chunk))?;
            while let Some(row) = q.next()? {
                crate::figures::budget::charge(1, 0)?;
                let (ext, currency): (String, String) = (row.get(0)?, row.get(1)?);
                let (Ok(day), Some(price)) = (NaiveDate::parse_from_str(&row.get::<_, String>(2)?, "%Y-%m-%d"), Dec::from_sql(row.get_ref(3)?)?) else { continue };
                self.prices.entry((coin_key(&ext), currency)).or_default().insert(day, price);
            }
        }
        Ok(())
    }

    /// What a symbol is priced as: a coin key (`coin:<id>`, or an owner's coin label), None for a label no evidence
    /// identifies, else the symbol itself for the 2.x path (securities, cash, a hand-built row's spelling).
    pub fn resolve(&self, symbol: &str) -> Resolved {
        if let Some(ext) = coin_of_key(symbol) { return Resolved::Coin(ext.to_string()); }
        if let Some(ext) = self.coins.get(symbol) { return Resolved::Coin(ext.clone()); }
        if self.unknown.contains(symbol) { return Resolved::Unidentified; }
        if self.securities.contains(symbol) { return Resolved::Security; }
        Resolved::Symbol
    }

    /// `Exchange.find_by(type: "Exchanges::#{name.camelize}")`.
    pub fn venue(&self, name_id: &str) -> Option<&Venue> { self.venues.get(name_id) }

    /// `HistoricalPrice.lookup` in USD: the stored price of `asset` on `date`. A zero is no price.
    pub fn price(&self, asset: &str, date: NaiveDate) -> Option<&Dec> { self.price_in(asset, "USD", date) }
    pub fn price_in(&self, asset: &str, currency: &str, date: NaiveDate) -> Option<&Dec> {
        self.prices.get(&(asset.to_string(), currency.to_string()))?.get(&date).filter(|p| !p.is_zero())
    }
    /// Whether any row, a zero included, is stored for the day (`fetch_price_range`'s coverage test).
    fn stored(&self, asset: &str, currency: &str, date: NaiveDate) -> bool {
        self.prices.get(&(asset.to_string(), currency.to_string())).is_some_and(|d| d.contains_key(&date))
    }

    /// The stored USD prices of `asset` over `from..=to`, by day; none when `from` is after `to`.
    pub fn prices_over(&self, asset: &str, from: NaiveDate, to: NaiveDate) -> impl Iterator<Item = (&NaiveDate, &Dec)> {
        self.prices.get(&(asset.to_string(), "USD".to_string())).filter(|_| from <= to).into_iter().flat_map(move |days| days.range(from..=to))
    }

    /// The category of the asset `venue_id` lists under `symbol`: None when it lists nothing, Some(None) uncategorised.
    pub fn listed_category_on(&self, venue_id: i64, symbol: &str) -> Option<Option<&str>> { self.listed.get(&(venue_id, symbol.to_string())).and_then(|l| l.first()).map(|a| a.2.as_deref()) }
    /// The category of the asset the default venue lists under `symbol`: None when it lists nothing.
    pub fn listed_category(&self, symbol: &str) -> Option<Option<&str>> { self.listed_category_on(self.default, symbol) }
}

/// What `Reference::resolve` makes of a symbol.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolved { Coin(String), Unidentified, Security, Symbol }

/// Every symbol the rows name: base, quote and fee, and BTC (the cross rate a missing ECB rate falls back to).
pub fn symbols(rows: &[Stored]) -> HashSet<String> {
    let mut s: HashSet<String> = rows.iter().flat_map(|r| std::iter::once(r.base.to_string()).chain(r.quote.as_ref().map(Label::as_str).map(str::to_owned)).chain(r.fee_currency.as_ref().map(Label::as_str).map(str::to_owned))).collect();
    s.insert("BTC".into());
    s
}

/// Tax::AssetIdentity.catalogue_coin: the venue's first Cryptocurrency listing under the symbol, else the catalogue's
/// first Cryptocurrency by market rank. Never a security.
pub fn catalogue_coin_on(r: &Reference, symbol: &str, venue: Option<&Venue>) -> Option<String> {
    if symbol.trim().is_empty() { return None; }
    let listed = venue.and_then(|v| r.listed.get(&(v.id, symbol.to_string()))).and_then(|l| l.iter().find(|a| crypto(a)));
    let ranked = || r.assets.get(symbol).and_then(|l| l.iter().find(|a| crypto(a)));
    listed.or_else(ranked).and_then(|a| a.1.clone())
}

/// `identity`'s partition: Some((true, the security)) for securities only, Some((false, the one coin)) for no security,
/// None for both.
pub fn classify(candidates: &[Asset]) -> Option<(bool, Option<Asset>)> {
    let mut unique: Vec<&Asset> = vec![];
    for a in candidates { if !unique.iter().any(|u| u.0 == a.0) { unique.push(a); } }
    let (stocks, coins): (Vec<&Asset>, Vec<&Asset>) = unique.into_iter().partition(|a| security(a));
    match (stocks.first(), coins.len()) {
        (None, 1) => Some((false, Some(coins[0].clone()))),
        (None, _) => Some((false, None)),
        (Some(s), 0) => Some((true, Some((*s).clone()))),
        _ => None,
    }
}

/// Tax::AssetIdentity.identity: on a crypto venue a coin; on a stock venue the assets recorded under the name decide,
/// else what the venue lists, else the catalogue by rank.
pub fn identity(r: &Reference, symbol: &str, venue: Option<&Venue>, recorded: &[Asset]) -> Option<(bool, Option<Asset>)> {
    let Some(v) = venue.filter(|v| v.stock) else { return Some((false, None)) };
    let listed = r.listed.get(&(v.id, symbol.to_string())).filter(|l| !l.is_empty());
    let catalogue = || r.assets.get(symbol).cloned().unwrap_or_default();
    let candidates: Vec<Asset> = if !recorded.is_empty() { recorded.to_vec() } else { listed.cloned().unwrap_or_else(catalogue) };
    classify(&candidates)
}

/// Tax::AssetIdentity.price_key: the key a symbol's prices are stored under and the security when it is one; None for a
/// name that is still both. A security's key is `stock:SYM` whenever a coin has the symbol (the catalogue, or
/// `recorded_coins`), else its symbol.
pub fn price_key(r: &Reference, symbol: &str, venue: Option<&Venue>, at: Option<NaiveDate>, recorded: &[Asset], recorded_coins: bool) -> Option<(String, Option<Asset>)> {
    if alias_coin(symbol, venue, at).is_some() { return Some((symbol.to_string(), None)); }
    let (stock, asset) = identity(r, symbol, venue, recorded)?;
    if !stock { return Some((symbol.to_string(), None)); }
    let shared = recorded_coins || r.assets.get(symbol).is_some_and(|l| l.iter().any(crypto));
    Some((if shared { format!("stock:{symbol}") } else { symbol.to_string() }, asset))
}

/// Tax::AssetIdentity.dated_alias?: whether a dated alias cuts this symbol's history on this venue.
pub fn dated_alias(symbol: &str, venue: Option<&Venue>) -> bool {
    ALIASES.iter().any(|(s, _, v, until)| *s == symbol && until.is_some() && fits(*v, venue))
}

/// TrackerHelper#tracker_price_key, read off the database for one row of the table: the row's asset, else what the
/// owner's rows at its venue recorded under the name, else the venue's listings, else the catalogue.
pub fn row_price_key(c: &Connection, owner: i64, exchange_id: i64, venue_type: &str, symbol: &str, own: Option<i64>, at: NaiveDate) -> Result<Option<String>, rusqlite::Error> {
    if !STOCK_TYPES.contains(&venue_type) { return Ok(Some(symbol.to_string())); }
    let venue = Venue { id: exchange_id, name_id: super::rows::name_id(venue_type), stock: true };
    if alias_coin(symbol, Some(&venue), Some(at)).is_some() { return Ok(Some(symbol.to_string())); }
    let read = |sql: &str, params: &[&dyn rusqlite::ToSql]| -> Result<Vec<Asset>, rusqlite::Error> {
        let mut s = c.prepare_cached(sql)?;
        let rows = s.query_map(params, |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect()
    };
    let mut candidates = match own {
        Some(id) => read("SELECT id, external_id, category FROM assets WHERE id = ?1", rusqlite::params![id])?,
        // Classification (#710): a duplicate is the same venue account, so its rows are evidence of what an asset is, as on main.
        None => read("SELECT a.id, a.external_id, a.category FROM assets a WHERE a.id IN (SELECT base_asset_id FROM account_transactions \
                      WHERE user_id = ?1 AND exchange_id = ?2 AND base_currency = ?3) ORDER BY a.id", rusqlite::params![owner, exchange_id, symbol])?,
    };
    if candidates.is_empty() {
        candidates = read("SELECT a.id, a.external_id, a.category FROM tickers t JOIN assets a ON a.id = t.base_asset_id WHERE t.exchange_id = ?1 AND t.base = ?2 ORDER BY t.id",
                          rusqlite::params![exchange_id, symbol])?;
    }
    if candidates.is_empty() {
        candidates = read("SELECT id, external_id, category FROM assets WHERE symbol = ?1 ORDER BY market_cap_rank IS NULL, market_cap_rank, id", rusqlite::params![symbol])?;
    }
    let Some((stock, _)) = classify(&candidates) else { return Ok(None) };
    if !stock { return Ok(Some(symbol.to_string())); }
    let shared: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM assets WHERE symbol = ?2 AND category = 'Cryptocurrency') \
                                    OR EXISTS(SELECT 1 FROM account_transactions t JOIN assets a ON a.id = t.base_asset_id \
                                              WHERE t.user_id = ?1 AND t.base_currency = ?2 AND a.category = 'Cryptocurrency')",
                                   rusqlite::params![owner, symbol], |r| r.get(0))?;
    Ok(Some(if shared { format!("stock:{symbol}") } else { symbol.to_string() }))
}
pub fn catalogue_coin(r: &Reference, symbol: &str, venue: &Venue) -> Option<String> { catalogue_coin_on(r, symbol, Some(venue)) }

/// Tax::AssetIdentity.coin_id.
/// The tax reports' asset identity of a printed label (D-TAX-ASSET-IDENTITY, plan r10 step 5): the map's coin for a coin
/// label (a label prints like no other identity, so its text names one coin, whatever day the row is), its own key for
/// an unidentified one (never a catalogue coin of its spelling), else the coin the spelling means on `venue` that day,
/// else the spelling itself.
pub fn tax_identity_of(r: &Reference, label: &super::spellings::Label, venue: Option<&Venue>, at: Option<NaiveDate>) -> String {
    // Codex r2: an unidentified label's own key (its account and spelling): two accounts may print it alike.
    if let Some(ext) = label.coin() { return ext.to_string(); }
    if label.keyed() && label.class() == super::spellings::Class::Unknown { return label.key().to_string(); }
    tax_identity(r, label.as_str(), venue, at)
}

/// `tax_identity_of` by printed text alone (a holding's symbol, compared with an identity already resolved).
pub fn tax_identity(r: &Reference, symbol: &str, venue: Option<&Venue>, at: Option<NaiveDate>) -> String {
    if let Some(ext) = r.coins.get(symbol) { return ext.clone(); }
    if r.unknown.contains(symbol) { return format!("unknown:{symbol}"); }
    coin_id(r, symbol, venue, at).unwrap_or_else(|| format!("symbol:{symbol}"))
}

pub fn coin_id(r: &Reference, symbol: &str, venue: Option<&Venue>, at: Option<NaiveDate>) -> Option<String> {
    alias_coin(symbol, venue, at).or_else(|| catalogue_coin_on(r, symbol, venue))
}

/// Tax::AssetIdentity.coin_ids_over: the coin a symbol means over each stretch of `from..=to`, cut where a dated alias
/// ends.
pub fn coin_ids_over_on(r: &Reference, symbol: &str, venue: Option<&Venue>, from: NaiveDate, to: NaiveDate) -> Vec<(NaiveDate, NaiveDate, String)> {
    let mut cuts: Vec<NaiveDate> = ALIASES.iter().filter(|(s, _, v, until)| *s == symbol && until.is_some() && fits(*v, venue))
        .filter_map(|(_, _, _, until)| until.map(ymd)).filter(|cut| *cut >= from && *cut < to).collect();
    cuts.sort();
    let starts: Vec<NaiveDate> = std::iter::once(from).chain(cuts.iter().map(|cut| cut.succ_opt().unwrap_or(*cut))).collect();
    let ends: Vec<NaiveDate> = cuts.iter().copied().chain(std::iter::once(to)).collect();
    // A venue's own cut beside the general one (Binance's LUNA): adjacent stretches of one coin are one range.
    let mut out: Vec<(NaiveDate, NaiveDate, String)> = vec![];
    for (first, last, coin) in starts.into_iter().zip(ends).filter_map(|(first, last)| coin_id(r, symbol, venue, Some(first)).map(|coin| (first, last, coin))) {
        match out.last_mut() {
            Some(prev) if prev.2 == coin && prev.1.succ_opt() == Some(first) => prev.1 = last,
            _ => out.push((first, last, coin)),
        }
    }
    out
}
pub fn coin_ids_over(r: &Reference, symbol: &str, venue: &Venue, from: NaiveDate, to: NaiveDate) -> Vec<(NaiveDate, NaiveDate, String)> {
    coin_ids_over_on(r, symbol, Some(venue), from, to)
}

fn plus(d: NaiveDate, n: u64) -> NaiveDate { d.checked_add_days(Days::new(n)).unwrap_or(d) }
fn minus(d: NaiveDate, n: u64) -> NaiveDate { d.checked_sub_days(Days::new(n)).unwrap_or(d) }

/// How many days a range spans, inclusive.
pub fn span(from: NaiveDate, to: NaiveDate) -> i64 { (to - from).num_days() + 1 }

/// D-TAX-BG-CURRENCY, D-TAX-CZ-CNB: the conversion a tax law names (Bulgaria: the BNB peg over the ECB's rates; the
/// Czech Republic: the ČNB fixing of the day). Where a report sets one, it alone converts: no ECB table, no BTC cross.
pub trait Statutory {
    /// The day a conversion at `at` reads; also its cache key.
    fn day(&self, at: At) -> NaiveDate;
    /// Units of `to` per unit of `from` on `day`; None: no rate (a missing value).
    fn rate(&self, from: &str, to: &str, day: NaiveDate) -> Option<Dec>;
}

/// Tax::PriceService for one pass: its warnings, its caches, and where its fetches go.
pub struct PriceService<'a> {
    pub r: &'a Reference,
    pub fx: &'a FxTable,
    /// D-TAX-BG-CURRENCY, D-TAX-CZ-CNB: set by a report whose law names its conversion (the tracker never sets it).
    pub statutory: Option<&'a dyn Statutory>,
    pub today: NaiveDate,
    pub warnings: Vec<String>,
    warned_fx: HashSet<String>,
    fx_cache: HashMap<String, Dec>,
    coin_ids: HashMap<(String, Option<i64>), Option<String>>,
    /// (exchange id, symbol) → the assets the rows `record` was handed recorded there; the names a coin was recorded under.
    recorded: HashMap<(i64, String), Vec<Asset>>,
    price_keys: HashMap<(String, Option<i64>, Vec<i64>), Option<PriceKey>>,
    /// (asset, currency) → what this pass's fetches brought.
    fetched: HashMap<(String, String), BTreeMap<NaiveDate, Dec>>,
    fetcher: &'a mut dyn Fetcher,
}

impl<'a> PriceService<'a> {
    pub fn new(r: &'a Reference, fx: &'a FxTable, today: NaiveDate, fetcher: &'a mut dyn Fetcher) -> PriceService<'a> {
        PriceService { r, fx, statutory: None, today, warnings: vec![], warned_fx: HashSet::new(), fx_cache: HashMap::new(), coin_ids: HashMap::new(), recorded: HashMap::new(), price_keys: HashMap::new(), fetched: HashMap::new(), fetcher }
    }

    fn venue(&self, name_id: Option<&str>) -> Option<&'a Venue> { let r: &'a Reference = self.r; name_id.and_then(|n| r.venue(n)) }

    /// A price this pass has: fetched, or stored; never a zero.
    fn known(&self, asset: &str, currency: &str, date: NaiveDate) -> Option<Dec> {
        if let Some(p) = self.fetched.get(&(asset.to_string(), currency.to_string())).and_then(|d| d.get(&date)).filter(|p| !p.is_zero()) { return Some(p.clone()); }
        self.r.price_in(asset, currency, date).cloned()
    }

    /// `record_assets`: what each venue's rows recorded under each name (the coins of the whole history are the
    /// Reference's, `record_coins`).
    pub fn record(&mut self, rows: &[Stored]) {
        for r in rows {
            let Some(asset) = &r.base_asset else { continue };
            let list = self.recorded.entry((r.exchange_id, r.base.to_string())).or_default();
            if !list.iter().any(|a| a.0 == asset.0) { list.push(asset.clone()); }
        }
        // Classification (#710): a duplicate is the same venue account, so its rows are evidence of what an asset is, as on main.
        for (exchange, symbol, asset) in &self.r.duplicate_assets {
            let list = self.recorded.entry((*exchange, symbol.clone())).or_default();
            if !list.iter().any(|a| a.0 == asset.0) { list.push(asset.clone()); }
        }
    }

    /// `price_key_for`: the key and the security, cached per venue and recorded asset; a dated alias is a coin's.
    fn price_key_for(&mut self, symbol: &str, exchange: Option<&str>, date: NaiveDate, recorded: Option<&Asset>) -> Option<(String, Option<Asset>)> {
        let security = match self.r.resolve(symbol) {
            Resolved::Coin(ext) => return Some((coin_key(&ext), None)),
            Resolved::Unidentified => return None,
            Resolved::Security => true,
            Resolved::Symbol => false,
        };
        let venue = self.venue(exchange);
        // Codex r2: a security the map resolved is never a dated coin alias of its spelling (LUNA the security is not Terra).
        if !security && alias_coin(symbol, venue, Some(date)).is_some() { return Some((symbol.to_string(), None)); }
        let assets: Vec<Asset> = match recorded {
            Some(a) => vec![a.clone()],
            None => venue.and_then(|v| self.recorded.get(&(v.id, symbol.to_string()))).cloned().unwrap_or_default(),
        };
        let cache = (symbol.to_string(), venue.map(|v| v.id), assets.iter().map(|a| a.0).collect());
        if let Some(hit) = self.price_keys.get(&cache) { return hit.clone(); }
        let key = price_key(self.r, symbol, venue, None, &assets, self.r.recorded_coins.contains(symbol));
        self.price_keys.insert(cache, key.clone());
        key
    }

    /// `price_at(asset:, currency:, timestamp:, exchange:)`: the price this pass has, else 2.x's single-day fetch;
    /// still nothing is a zero and a warning.
    pub fn price_at(&mut self, asset: &str, currency: &str, at: At, exchange: Option<&str>) -> Result<Dec, FiguresError> {
        self.price_at_recorded(asset, currency, at, exchange, None)
    }

    /// `price_at(..., recorded:)`: with the asset the row recorded.
    pub fn price_at_recorded(&mut self, asset: &str, currency: &str, at: At, exchange: Option<&str>, recorded: Option<&Asset>) -> Result<Dec, FiguresError> {
        // Codex: the cash shortcuts are for cash only: a coin, a security or a unit no evidence identifies that prints like a
        // currency (a share booked as USD, PLEARN as PLN) is priced (or not) as what it is.
        let cash = matches!(self.r.resolve(asset), Resolved::Symbol);
        if cash && asset == currency { return Ok(Dec::one()); }
        if cash && stable(asset) { return self.stablecoin_rate(currency, at); }
        // D-TAX-BG-CURRENCY, D-TAX-CZ-CNB: a coin through the euro, at the statutory rate (the GFŘ's third currency).
        if self.statutory.is_some() && currency != "EUR" {
            let eur = self.price_at_recorded(asset, "EUR", at, exchange, recorded)?;
            if eur.is_zero() { return Ok(eur); }
            return Ok((&eur * &self.fiat_exchange_rate("EUR", currency, at)?)?);
        }
        let date = at.utc().date_naive();
        // The BTC cross asks for Bitcoin by its key; its warning names it as 2.x does.
        let shown = if coin_of_key(asset) == Some("bitcoin") { "BTC" } else { asset };
        let Some((key, security)) = self.price_key_for(asset, exchange, date, recorded) else {
            self.warnings.push(format!("{shown}/{currency} {date}"));
            return Ok(Dec::zero());
        };
        crate::figures::budget::charge(1, 0)?;
        if let Some(p) = self.known(&key, currency, date) { return Ok(p); }
        match self.fetch_single_price(asset, &key, security.as_ref(), currency, date, exchange)? {
            Some(p) => Ok(p),
            None => { self.warnings.push(format!("{shown}/{currency} {date}")); Ok(Dec::zero()) }
        }
    }

    /// `fetch_single_price`: a window of up to 60 days either side, anchored on its end (never past today), clipped to
    /// the coin the symbol meant that day; then the day's price, if the window brought one.
    fn fetch_single_price(&mut self, asset: &str, key: &str, security: Option<&Asset>, currency: &str, date: NaiveDate, exchange: Option<&str>) -> Result<Option<Dec>, FiguresError> {
        let to = plus(date, SINGLE_PRICE_WINDOW).min(self.today);
        let from = minus(to, SINGLE_PRICE_WINDOW * 2);
        let venue = self.venue(exchange);
        // A security has no dated alias: its own id, over the whole window.
        let ranges = match (security, coin_of_key(key)) {
            (Some(s), _) => s.1.iter().map(|id| (from, to, id.clone())).collect(),
            // A coin by its identity: the whole window is that coin's.
            (None, Some(ext)) => vec![(from, to, ext.to_string())],
            (None, None) => coin_ids_over_on(self.r, asset, venue, from, to),
        };
        let Some((first, last, coin)) = ranges.into_iter().find(|(f, l, _)| *f <= date && date <= *l) else { return Ok(None) };
        let end = if last == to { plus(first, SINGLE_PRICE_WINDOW * 2).min(self.today) } else { last };
        self.fetch_price_range(&Fetch { coin, symbol: key.into(), currency: currency.into(), from: first, to: end })?;
        Ok(self.known(key, currency, date))
    }

    /// `fetch_price_range`: nothing when every day of the range has a row; else the request, and the new days kept.
    pub fn fetch_price_range(&mut self, f: &Fetch) -> Result<(), FiguresError> {
        let key = (f.symbol.clone(), f.currency.clone());
        let mut have: HashSet<NaiveDate> = HashSet::new();
        let mut day = f.from;
        while day <= f.to {
            crate::figures::budget::charge(1, 0)?;
            if self.r.stored(&f.symbol, &f.currency, day) || self.fetched.get(&key).is_some_and(|d| d.contains_key(&day)) { have.insert(day); }
            day = match day.succ_opt() { Some(d) => d, None => break };
        }
        if span(f.from, f.to) <= have.len() as i64 { return Ok(()); }
        let rows = self.fetcher.range(f, &have).map_err(FiguresError::NotComputed)?;
        let days = self.fetched.entry(key).or_default();
        for (day, price) in rows { days.entry(day).or_insert(price); }
        Ok(())
    }

    fn stablecoin_rate(&mut self, currency: &str, at: At) -> Result<Dec, FiguresError> {
        if currency == "USD" { return Ok(Dec::one()); }
        self.fiat_exchange_rate("USD", currency, at)
    }

    /// `convert_fiat`.
    pub fn convert_fiat(&mut self, amount: &Dec, from: &str, to: &str, at: At) -> Result<Dec, FiguresError> {
        if from == to { return Ok(amount.clone()); }
        let rate = self.fiat_exchange_rate(from, to, at)?;
        Ok((amount * &rate)?)
    }

    /// `fiat_exchange_rate`: the ECB rate, cached; a missing one warns on every record that leans on it and falls back to
    /// the BTC cross, else zero.
    fn fiat_exchange_rate(&mut self, from: &str, to: &str, at: At) -> Result<Dec, FiguresError> {
        // D-TAX-CZ-CNB: a statutory rate is cached by the day it reads (the taxpayer's local day for the ČNB).
        let date = self.statutory.map_or_else(|| at.utc().date_naive(), |s| s.day(at));
        let key = format!("FX/{from}/{to}/{date}");
        let warning = format!("FX {from}/{to} {date}");
        if self.warned_fx.contains(&key) { self.warnings.push(warning.clone()); }
        if let Some(r) = self.fx_cache.get(&key) { return Ok(r.clone()); }
        if let Some(s) = self.statutory {
            // D-TAX-BG-CURRENCY, D-TAX-CZ-CNB: the statutory rate alone; none is a missing value (no BTC cross).
            let rate = s.rate(from, to, date);
            if rate.is_none() { self.warned_fx.insert(key.clone()); self.warnings.push(warning); }
            let rate = rate.unwrap_or_else(Dec::zero);
            self.fx_cache.insert(key, rate.clone());
            return Ok(rate);
        }
        if let Some(rate) = self.fx.rate(from, to, date)? {
            self.fx_cache.insert(key, rate.clone());
            return Ok(rate);
        }
        self.warned_fx.insert(key.clone());
        self.warnings.push(warning);
        let fallback = self.btc_cross_rate(from, to, at)?.unwrap_or_else(Dec::zero);
        self.fx_cache.insert(key, fallback.clone());
        Ok(fallback)
    }

    /// `btc_cross_rate`: BTC in both currencies that day; None when either is not positive.
    fn btc_cross_rate(&mut self, from: &str, to: &str, at: At) -> Result<Option<Dec>, FiguresError> {
        // Plan r10 C8: Bitcoin by its identity.
        let btc = coin_key("bitcoin");
        let btc_from = self.price_at(&btc, from, at, None)?;
        let btc_to = self.price_at(&btc, to, at, None)?;
        if !(btc_from.is_positive() && btc_to.is_positive()) { return Ok(None); }
        Ok(Some(btc_to.div(&btc_from)?))
    }

    /// `coin_id_for`: the alias of the day, else the catalogue's answer, cached per venue.
    fn coin_id_for(&mut self, symbol: &str, exchange: Option<&str>, date: NaiveDate) -> Option<String> {
        match self.r.resolve(symbol) { Resolved::Coin(ext) => return Some(ext), Resolved::Unidentified | Resolved::Security => return None, Resolved::Symbol => {} }
        let venue = self.venue(exchange);
        if let Some(coin) = alias_coin(symbol, venue, Some(date)) { return Some(coin); }
        let r = self.r;
        self.coin_ids.entry((symbol.to_string(), venue.map(|v| v.id))).or_insert_with(|| catalogue_coin_on(r, symbol, venue)).clone()
    }

    /// `prefetch(transactions, currency:)`: one range per (symbol, coin) over the days of the rows that need a price of
    /// ours, in the order the rows first name them, then (in another currency than dollars) Bitcoin over all those days,
    /// the cross rate's leg; then each range fetched, `progress(done, total)` after each. `skip(row)` is `cash_leg_value`.
    pub fn prefetch(&mut self, rows: &[Stored], currency: &str, skip: &dyn Fn(&Stored) -> bool, progress: &mut dyn FnMut(usize, usize)) -> Result<(), FiguresError> {
        // D-TAX-BG-CURRENCY, D-TAX-CZ-CNB: under a statutory conversion coins are priced in euros, with no BTC cross.
        let priced_in = if self.statutory.is_some() { "EUR" } else { currency };
        let mut coins: Vec<(String, String, NaiveDate, NaiveDate)> = vec![];
        let mut index: HashMap<(String, String), usize> = HashMap::new();
        let add = |me: &mut Self, coins: &mut Vec<(String, String, NaiveDate, NaiveDate)>, index: &mut HashMap<(String, String), usize>,
                   symbol: Option<&str>, from: NaiveDate, to: NaiveDate, exchange: Option<&str>, recorded: Option<&Asset>| {
            let Some(symbol) = symbol.filter(|s| !s.trim().is_empty() && !fiat(s)) else { return };
            let Some((key, security)) = me.price_key_for(symbol, exchange, from, recorded) else { return };
            let coin = match security { Some(s) => s.1, None => me.coin_id_for(symbol, exchange, from) };
            let Some(coin) = coin else { return };
            match index.get(&(key.clone(), coin.clone())) {
                Some(&i) => { let e = &mut coins[i]; e.2 = e.2.min(from); e.3 = e.3.max(to); }
                None => { index.insert((key.clone(), coin.clone()), coins.len()); coins.push((key, coin, from, to)); }
            }
        };
        for r in rows {
            crate::figures::budget::charge(1, 0)?;
            if skip(r) { continue; }
            if r.stated.is_some() && !r.quoted() { continue; }
            if r.quote.as_ref().map(Label::as_str) == Some(currency) && r.quote_amount.is_some() { continue; }
            if r.quote.as_ref().map(Label::as_str).is_some_and(|q| stable(q) || fiat(q)) && r.quote_amount.is_some() { continue; }
            let date = r.date();
            add(self, &mut coins, &mut index, Some(r.base.as_str()), date, date, Some(&r.venue), r.base_asset.as_ref());
            if r.fee_amount.as_ref().is_some_and(Dec::is_positive) && !r.fee_currency.as_ref().is_some_and(Label::is_stable) {
                add(self, &mut coins, &mut index, r.fee_currency.as_ref().map(Label::as_str), date, date, Some(&r.venue), None);
            }
        }
        // `add_coin_dates(coins_needed, 'BTC', all_dates)`: every day any coin needs, with no venue. Each day is its own
        // `price_key_for`; the alias and the catalogue answer BTC alike on every day, so the range is the days' span.
        if priced_in != "USD" && self.statutory.is_none() {
            if let (Some(from), Some(to)) = (coins.iter().map(|c| c.2).min(), coins.iter().map(|c| c.3).max()) {
                add(self, &mut coins, &mut index, Some(&coin_key("bitcoin")), from, to, None, None);
            }
        }
        let total = coins.len();
        for (n, (symbol, coin, from, to)) in coins.into_iter().enumerate() {
            self.fetch_price_range(&Fetch { coin, symbol, currency: priced_in.to_string(), from, to })?;
            progress(n + 1, total);
        }
        Ok(())
    }
}

/// What `fetch_range` stores: (asset, date, price as 2.x writes it).
pub type PriceRow = (String, NaiveDate, String);

/// The days of `from..=to` that already have a stored price of `asset` in `currency`.
pub fn stored_days(c: &Connection, asset: &str, currency: &str, from: NaiveDate, to: NaiveDate) -> Result<HashSet<NaiveDate>, FiguresError> {
    let sql = if coin_of_key(asset).is_some() { "SELECT date FROM asset_prices WHERE external_id = ?1 AND currency = ?2 AND date >= ?3 AND date <= ?4" }
              else { "SELECT date FROM historical_prices WHERE asset = ?1 AND currency = ?2 AND date >= ?3 AND date <= ?4" };
    let mut s = c.prepare(sql)?;
    let days = s.query_map(rusqlite::params![coin_of_key(asset).unwrap_or(asset), currency, from.to_string(), to.to_string()], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(days.iter().filter_map(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok()).collect())
}

/// Whether the table already has every day of a fetch's range (`fetch_price_range` then asks nothing).
pub fn covered(fetch: &Fetch, have: &HashSet<NaiveDate>) -> bool {
    (0..span(fetch.from, fetch.to)).all(|i| have.contains(&plus(fetch.from, i as u64)))
}

/// Tax::PriceService#fetch_price_range's request: nothing when the table covers every day; else the provider's daily
/// range (MarketData.get_historical_price_range) from the first day's midnight to the midnight after the last (UTC), and
/// the days in range it priced that the table lacks, a zero or null left out. A failed answer stores nothing; a transport
/// failure a retry could fix is an error (2.x raises it out of the job).
///
/// D-CG-HISTORY-WINDOW: on a demo CoinGecko key the span is asked from the window's first day at the run's clock `now`
/// (`Feed::history_starts`); a span wholly before it, or whose days inside it are all stored, asks nothing. 2.x asks the
/// whole span, which CoinGecko refuses, storing nothing.
pub async fn fetch_range<T: Transport>(feed: &Feed<T>, fetch: &Fetch, have: &HashSet<NaiveDate>, now: chrono::DateTime<chrono::Utc>) -> Result<Vec<PriceRow>, String> {
    if covered(fetch, have) { return Ok(vec![]); }
    let from = match feed.history_starts(now).await {
        Ok(Some(start)) if fetch.to < start => return Ok(vec![]),
        Ok(start) => start.map_or(fetch.from, |start| fetch.from.max(start)),
        Err(ApiError::Transient(m)) => return Err(m),
        Err(_) => return Ok(vec![]),
    };
    let asked = Fetch { from, ..fetch.clone() };
    if covered(&asked, have) { return Ok(vec![]); }
    let midnight = |d: NaiveDate| d.and_hms_opt(0, 0, 0).map_or(chrono::DateTime::UNIX_EPOCH, |t| t.and_utc());
    let body = match feed.historical_range(&fetch.coin, &fetch.currency.to_lowercase(), midnight(asked.from), midnight(plus(fetch.to, 1))).await {
        Ok(body) => body,
        Err(ApiError::Transient(m)) => return Err(m),
        Err(ApiError::Failed { .. } | ApiError::Refused(_)) => return Ok(vec![]),
    };
    let Some(prices) = body["prices"].as_array() else { return Ok(vec![]) };
    let mut seen = have.clone();
    let mut rows = vec![];
    for pair in prices {
        let (Some(ms), Some(price)) = (pair.get(0).and_then(serde_json::Value::as_f64), pair.get(1)) else { continue };
        let Ok(price) = crate::figures::budget::within(|| Dec::to_d(price)) else { continue };
        if price.is_zero() { continue; }
        let Some(day) = chrono::DateTime::from_timestamp_millis(ms.floor() as i64).map(|t| t.date_naive()) else { continue };
        if day < asked.from || day > fetch.to || !seen.insert(day) { continue; }
        rows.push((fetch.symbol.clone(), day, price.to_s_f()));
    }
    Ok(rows)
}

/// HistoricalPrice.bulk_store in USD: insert-only. Returns how many rows it inserted.
pub fn store(c: &Connection, rows: &[PriceRow]) -> Result<usize, FiguresError> { store_in(c, "USD", rows) }

/// HistoricalPrice.bulk_store in `currency`.
/// A coin's rows (`coin:<id>`) go to `asset_prices` by its id; every other key's to `historical_prices`.
pub fn store_in(c: &Connection, currency: &str, rows: &[PriceRow]) -> Result<usize, FiguresError> {
    let mut stored = 0;
    for (asset, date, price) in rows {
        let mut s = match coin_of_key(asset) {
            Some(_) => c.prepare_cached("INSERT INTO asset_prices (external_id, currency, date, price) VALUES (?1, ?2, ?3, ?4) ON CONFLICT (external_id, currency, date) DO NOTHING")?,
            None => c.prepare_cached("INSERT INTO historical_prices (asset, currency, date, price) VALUES (?1, ?2, ?3, ?4) ON CONFLICT (asset, currency, date) DO NOTHING")?,
        };
        stored += s.execute(rusqlite::params![coin_of_key(asset).unwrap_or(asset), currency, date.to_string(), price])?;
    }
    Ok(stored)
}

/// Authenticated bar results require Q's capability; public market-data writes use store.
pub fn store_bars(c:&crate::engine::model::FencedTransaction<'_>,rows:&[PriceRow])->Result<(),FiguresError>{store(c,rows).map(|_|())}

/// The closes a bar answer gives for `from..=to`, as `stock_price_range` stores them: the days not yet stored. None
/// when a bar cannot be read, which 2.x rescues into storing nothing.
pub fn bar_rows(body: &serde_json::Value, symbol: &str, from: NaiveDate, to: NaiveDate, have: &HashSet<NaiveDate>) -> Option<Vec<PriceRow>> {
    let mut candles = vec![];
    for bar in body["bars"].as_array().into_iter().flatten() {
        let day = bar["t"].as_str().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).map(|t| t.naive_utc().date())?;
        candles.push((day, Dec::to_d(&bar["c"]).ok()?));
    }
    let mut seen = have.clone();
    Some(candles.into_iter().filter(|(day, _)| *day >= from && *day <= to && seen.insert(*day))
        .map(|(day, close)| (format!("stock:{symbol}"), day, close.to_s_f())).collect())
}

/// The request of Tax::PriceService#stock_price_range: every page of `symbol`'s daily bars from `from`'s midnight (UTC),
/// each naming the next as Clients::Alpaca#get_bars reads them, and the days of `from..=to` not in `have` stored under
/// `stock:SYM`, fenced on the key's version. The number of bars the answer holds inside the window; None when any page
/// failed or a bar cannot be read (nothing stored).
pub async fn fetch_stock_bars<C: crate::sync::jobs::Connect>(db: &crate::jobs::Db, venues: &C, key: &(crate::crypto::Credentials, crate::engine::model::CredentialVersion),
    symbol: &str, (from, to): (NaiveDate, NaiveDate), have: &HashSet<NaiveDate>) -> Result<Option<usize>, String> {
    let (credentials, version) = key;
    let start = format!("{from}T00:00:00Z");
    let raw = venues.connect(credentials);
    let handle = crate::venue::alpaca::Captured::new(&raw, version.clone());
    let mut all = vec![];
    let mut token: Option<String> = None;
    loop {
        let mut query = vec![("limit", "10000".to_string())];
        if let Some(token) = token.take() { query.push(("page_token", token)); }
        query.extend([("start", start.clone()), ("timeframe", "1Day".into())]);
        let Ok(body) = handle.read(true, &format!("/v2/stocks/{symbol}/bars"), query, 8 * 1024 * 1024).await.value else { return Ok(None) };
        let Ok(text) = body.text() else { return Ok(None) };
        let Ok(mut json) = serde_json::from_str::<serde_json::Value>(text) else { return Ok(None) };
        all.extend(json["bars"].as_array_mut().map(std::mem::take).into_iter().flatten());
        match json["next_page_token"].as_str().filter(|t| !t.is_empty()) { Some(next) => token = Some(next.to_string()), None => break }
    }
    let answer = serde_json::json!({ "bars": all });
    let Some(answered) = bar_rows(&answer, symbol, from, to, &HashSet::new()).map(|rows| rows.len()) else { return Ok(None) };
    let Some(rows) = bar_rows(&answer, symbol, from, to, have) else { return Ok(None) };
    if rows.is_empty() { return Ok(Some(answered)); }
    let version = version.clone();
    db.run(move |c, _| {
        let tx = crate::engine::model::immediate(c).map_err(|_| "cannot begin bar cache write")?;
        let fenced = crate::engine::model::check_credential_result(&tx, &Some(version)).map_err(|e| match e { crate::engine::EngineError::CredentialsChanged => crate::engine::model::CREDENTIALS_CHANGED.to_string(), _ => "cannot check bar cache credentials".into() })?;
        store_bars(&fenced, &rows).map_err(super::jobs::message)?;
        tx.commit().map_err(|e| e.to_string())
    }).await?;
    Ok(Some(answered))
}

/// The last weekday of `from..=to` (else `to`): `stock_price_range` fetches unless a close is stored from it on.
pub fn last_weekday(from: NaiveDate, to: NaiveDate) -> NaiveDate {
    use chrono::Datelike;
    (0..span(from, to)).map(|n| to.checked_sub_days(Days::new(n as u64)).unwrap_or(to))
        .find(|d| (1..=5).contains(&d.weekday().number_from_sunday().saturating_sub(1))).unwrap_or(to)
}

/// Tax::PriceService#stock_price_range (USD; the caller converts): the stored closes of `stock:SYM` over `from..=to`,
/// fetched first from the broker when none is stored from the window's last weekday on. 2.x's contract: no ticker of
/// the symbol on the venue, no key, or any failure of the request → an empty map, even with partial stored rows. The key is
/// the user's `correct` one on the venue, else any (BrokerReport#initialize).
/// `fresh`: the days a stored close spares the fetch (2.x: the window's last weekday on, `(last_weekday(from, to), to)`).
pub async fn stock_price_range<C: crate::sync::jobs::Connect>(db: &crate::jobs::Db, venues: &C, user_id: i64, venue: i64, symbol: &str, (from, to): (NaiveDate, NaiveDate),
    fresh: (NaiveDate, NaiveDate)) -> Result<BTreeMap<NaiveDate, Dec>, String> {
    let asset = format!("stock:{symbol}");
    let have = read_closes(db, &asset, from, to).await?;
    if have.range(fresh.0..=fresh.1).next().is_some() { return Ok(have); }
    let sym = symbol.to_string();
    let key = db.run(move |c, cipher| {
        let ticker: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM tickers WHERE exchange_id = ?1 AND base = ?2)", rusqlite::params![venue, sym], |r| r.get(0)).map_err(|e| e.to_string())?;
        if !ticker { return Ok(None); }
        let id: Option<i64> = c.query_row("SELECT id FROM api_keys WHERE user_id = ?1 AND exchange_id = ?2 ORDER BY status = 1 DESC, id LIMIT 1", [user_id, venue], |r| r.get(0)).optional().map_err(|e| e.to_string())?;
        let Some(id) = id else { return Ok(None) };
        crate::sync::credentials_with_version(c, cipher, id).map(Some).map_err(|e| e.0)
    }).await?;
    let Some(key) = key else { return Ok(BTreeMap::new()) };
    // An answer with no bar inside the window confirms nothing a partial cache holds (D-TAX-BROKER-VAP-START): no closes.
    if fetch_stock_bars(db, venues, &key, symbol, (from, to), &have.keys().copied().collect()).await?.is_none_or(|n| n == 0) { return Ok(BTreeMap::new()); }
    read_closes(db, &asset, from, to).await
}

async fn read_closes(db: &crate::jobs::Db, asset: &str, from: NaiveDate, to: NaiveDate) -> Result<BTreeMap<NaiveDate, Dec>, String> {
    let asset = asset.to_string();
    db.run(move |c, _| stored_closes(c, &asset, from, to).map_err(super::jobs::message)).await
}

/// The stored USD closes of `asset` over `from..=to`.
pub fn stored_closes(c: &Connection, asset: &str, from: NaiveDate, to: NaiveDate) -> Result<BTreeMap<NaiveDate, Dec>, FiguresError> {
    let mut s = c.prepare("SELECT date, price FROM historical_prices WHERE asset = ?1 AND currency = 'USD' AND date >= ?2 AND date <= ?3")?;
    let mut rows = s.query(rusqlite::params![asset, from.to_string(), to.to_string()])?;
    let mut out = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let (Ok(day), Some(price)) = (NaiveDate::parse_from_str(&row.get::<_, String>(0)?, "%Y-%m-%d"), Dec::from_sql(row.get_ref(1)?)?) else { continue };
        out.insert(day, price);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::data_api::{Config, DataApi};
    use crate::venue::http::ScriptedTransport;

    fn day(s: &str) -> NaiveDate { NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap() }
    fn venue(name: &str) -> Venue { Venue { id: 1, name_id: name.into(), stock: name == "alpaca" } }

    fn catalogue() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE exchanges (id INTEGER PRIMARY KEY, type TEXT); INSERT INTO exchanges VALUES (1, 'Exchanges::Alpaca'), (2, 'Exchanges::Binance');
                         CREATE TABLE tickers (id INTEGER PRIMARY KEY, exchange_id INTEGER, base TEXT, base_asset_id INTEGER);
                         CREATE TABLE assets (id INTEGER PRIMARY KEY, external_id TEXT, category TEXT, symbol TEXT, market_cap_rank INTEGER);
                         INSERT INTO assets VALUES (1, 'terra-luna-2', 'Cryptocurrency', 'LUNA', 300), (2, 'AAPL.US', 'Stock', 'AAPL', NULL), (3, 'apple-coin', 'Cryptocurrency', 'AAPL', 900),
                                                   (4, 'bitcoin', 'Cryptocurrency', 'BTC', 1), (5, 'BTC.US', 'Stock', 'BTC', NULL), (6, 'MSFT.US', 'Stock', 'MSFT', NULL);
                         CREATE TABLE historical_prices (id INTEGER PRIMARY KEY, asset TEXT, currency TEXT, date TEXT, price NUMERIC);
                         CREATE TABLE fx_rates (currency TEXT, date TEXT, rate NUMERIC);").unwrap();
        c
    }
    fn names(list: &[&str]) -> HashSet<String> { list.iter().map(|s| s.to_string()).collect() }

    /// Tax::AssetIdentity: a dated alias until its last day, a venue's alias on that venue only, then the catalogue (a
    /// stock first on a stock venue).
    #[test]
    fn a_symbol_means_the_coin_of_its_day_and_venue() {
        let c = Reference::load(&catalogue(), &venue("alpaca"), &names(&["LUNA", "AAPL"])).unwrap();
        assert_eq!(alias_coin("LUNA", Some(&venue("alpaca")), Some(day("2022-05-27"))).as_deref(), Some("terra-luna"));
        assert_eq!(alias_coin("LUNA", Some(&venue("alpaca")), Some(day("2022-05-28"))), None);
        assert_eq!((alias_coin("LIT", Some(&venue("binance")), None).as_deref(), alias_coin("LIT", Some(&venue("alpaca")), None)), (Some("litentry"), None));
        assert_eq!(alias_coin("LIT", Some(&venue("binance_us")), None), None, "Binance's own listing only");
        assert_eq!(coin_ids_over(&c, "LUNA", &venue("alpaca"), day("2022-05-01"), day("2022-06-30")),
                   [(day("2022-05-01"), day("2022-05-27"), "terra-luna".to_string()), (day("2022-05-28"), day("2022-06-30"), "terra-luna-2".to_string())]);
        // Binance's rename day is the old coin (LUNA 2.0 reached Binance on 05-31): one terra-luna range through 05-28.
        assert_eq!(alias_coin("LUNA", Some(&venue("binance")), Some(day("2022-05-28"))).as_deref(), Some("terra-luna"));
        assert_eq!(alias_coin("LUNA", Some(&venue("binance")), Some(day("2022-05-29"))), None);
        assert_eq!(coin_ids_over(&c, "LUNA", &venue("binance"), day("2022-05-01"), day("2022-06-30")),
                   [(day("2022-05-01"), day("2022-05-28"), "terra-luna".to_string()), (day("2022-05-29"), day("2022-06-30"), "terra-luna-2".to_string())]);
        assert_eq!(catalogue_coin(&c, "AAPL", &venue("alpaca")).as_deref(), Some("apple-coin"), "a coin lookup never answers a security");
        assert_eq!(catalogue_coin(&c, "AAPL", &venue("kraken")).as_deref(), Some("apple-coin"));
    }

    /// Tax::AssetIdentity.identity and .price_key: at a broker the recorded asset decides, then the venue's listings, then
    /// the catalogue, and a name that is both is unpriced; a security's key is `stock:SYM` whenever a coin has the symbol.
    #[test]
    fn a_broker_name_is_the_asset_recorded_and_a_security_keeps_off_a_coins_key() {
        let db = catalogue();
        db.execute_batch("INSERT INTO tickers VALUES (1, 1, 'BTC', 5), (2, 1, 'BTC', 4), (3, 1, 'MSFT', 6)").unwrap();
        let r = Reference::load(&db, &venue("alpaca"), &names(&["BTC", "MSFT", "AAPL", "LUNA"])).unwrap();
        let alpaca = venue("alpaca");
        let coin: Asset = (4, Some("bitcoin".into()), Some("Cryptocurrency".into()));
        let etf: Asset = (5, Some("BTC.US".into()), Some("Stock".into()));
        assert_eq!(identity(&r, "BTC", Some(&alpaca), &[]), None);
        assert_eq!(identity(&r, "BTC", Some(&alpaca), std::slice::from_ref(&coin)), Some((false, Some(coin.clone()))));
        assert_eq!(identity(&r, "BTC", Some(&venue("binance")), &[]), Some((false, None)));
        assert_eq!(price_key(&r, "BTC", Some(&alpaca), None, std::slice::from_ref(&etf), false), Some(("stock:BTC".to_string(), Some(etf.clone()))));
        assert_eq!(price_key(&r, "BTC", Some(&alpaca), None, std::slice::from_ref(&coin), false), Some(("BTC".to_string(), None)));
        assert_eq!(price_key(&r, "MSFT", Some(&alpaca), None, &[], false).map(|k| k.0).as_deref(), Some("MSFT"), "no coin is MSFT: the key it always had");
        assert_eq!(price_key(&r, "MSFT", Some(&alpaca), None, &[], true).map(|k| k.0).as_deref(), Some("stock:MSFT"), "a coin recorded under it elsewhere");
        assert_eq!(price_key(&r, "AAPL", Some(&alpaca), None, &[], false), None, "the catalogue has both and the venue lists neither");
        for at in ["2022-05-27", "2022-05-28"] { assert_eq!(price_key(&r, "LUNA", Some(&alpaca), Some(day(at)), &[], false).map(|k| k.0).as_deref(), Some("LUNA")); }
        assert!(dated_alias("LUNA", Some(&alpaca)) && !dated_alias("MATIC", Some(&alpaca)));
    }

    /// A broker listing only the BTC security still stores its closes off bitcoin's key, whichever is priced first; a
    /// row naming neither at a broker that lists both asks nothing and warns.
    #[test]
    fn a_security_and_bitcoin_never_share_a_key_across_venues() {
        let db = catalogue();
        db.execute_batch("INSERT INTO tickers VALUES (1, 1, 'BTC', 5)").unwrap();
        let r = Reference::load(&db, &venue("alpaca"), &names(&["BTC"])).unwrap();
        let fx = FxTable::default();
        let at = At::from_sql("2026-10-08 12:00:00").unwrap();
        for order in [["alpaca", "binance"], ["binance", "alpaca"]] {
            let mut script = Script { answers: vec![vec![(day("2026-10-08"), Dec::from_i64(36))], vec![(day("2026-10-08"), Dec::from_i64(83_000))]], asked: vec![] };
            if order[0] == "binance" { script.answers.reverse(); }
            {
                let mut ps = PriceService::new(&r, &fx, day("2026-10-15"), &mut script);
                for v in order {
                    let want = if v == "alpaca" { "36.0" } else { "83000.0" };
                    assert_eq!(ps.price_at("BTC", "USD", at, Some(v)).unwrap().to_s_f(), want, "{v} after {order:?}");
                }
            }
            let mut asked: Vec<(String, String)> = script.asked.iter().map(|f| (f.coin.clone(), f.symbol.clone())).collect();
            asked.sort();
            assert_eq!(asked, [("BTC.US".to_string(), "stock:BTC".to_string()), ("bitcoin".to_string(), "BTC".to_string())]);
        }
        db.execute_batch("INSERT INTO tickers VALUES (2, 1, 'BTC', 4)").unwrap();
        let r = Reference::load(&db, &venue("alpaca"), &names(&["BTC"])).unwrap();
        let mut none = NoFetch;
        let mut ps = PriceService::new(&r, &fx, day("2026-10-15"), &mut none);
        assert!(ps.price_at("BTC", "USD", at, Some("alpaca")).unwrap().is_zero());
        assert_eq!(ps.warnings, ["BTC/USD 2026-10-08"]);
    }

    /// D-TAX-CZ-CNB, D-TAX-BG-CURRENCY: under a statutory conversion a coin is its euro price times the statutory rate of the
    /// provider's day (12:00 and 23:30 UTC on 31 March are 31 March and 1 April in Prague), and a missing rate stays a
    /// missing value though BTC is priced in both currencies (no cross, no stored CZK price read).
    #[test]
    fn a_statutory_conversion_alone_on_its_own_day() {
        struct Prague;
        impl Statutory for Prague {
            fn day(&self, at: At) -> NaiveDate { crate::web::timezone::local(at.utc(), "Prague").date_naive() }
            fn rate(&self, from: &str, to: &str, day: NaiveDate) -> Option<Dec> {
                match (from, to, day.to_string().as_str()) { ("EUR", "CZK", "2026-03-31") => Some(Dec::from_i64(25)), ("EUR", "CZK", "2026-04-01") => Some(Dec::from_i64(24)), _ => None }
            }
        }
        let db = catalogue();
        db.execute_batch("INSERT INTO assets VALUES (7, 'ethereum', 'Cryptocurrency', 'ETH', 2);
                          INSERT INTO historical_prices (asset, currency, date, price) VALUES ('ETH', 'EUR', '2026-03-31', '2000'), ('ETH', 'CZK', '2026-03-31', '1'),
                                 ('BTC', 'USD', '2026-03-31', '90000'), ('BTC', 'CZK', '2026-03-31', '2000000');").unwrap();
        let r = Reference::load(&db, &venue("kraken"), &names(&["ETH", "BTC"])).unwrap();
        let fx = FxTable::default();
        let mut unfetched = Unfetched;
        let mut ps = PriceService::new(&r, &fx, day("2026-10-15"), &mut unfetched);
        ps.statutory = Some(&Prague);
        let (noon, late) = (At::from_sql("2026-03-31 12:00:00").unwrap(), At::from_sql("2026-03-31 23:30:00").unwrap());
        assert_eq!(ps.price_at("ETH", "CZK", noon, None).unwrap().to_s_f(), "50000.0");
        assert_eq!(ps.price_at("ETH", "CZK", late, None).unwrap().to_s_f(), "48000.0", "the euro price of 31 March at 1 April's rate");
        assert!(ps.warnings.is_empty(), "{:?}", ps.warnings);
        assert!(ps.convert_fiat(&Dec::from_i64(100), "USD", "CZK", noon).unwrap().is_zero());
        assert_eq!(ps.warnings, ["FX USD/CZK 2026-03-31"]);
    }

    /// fetch_price_range: nothing asked when the table covers the range; else one request from the first midnight to the
    /// one after the last, and only the days in range the table lacks, a zero and a null left out.
    #[tokio::test(flavor = "current_thread")]
    async fn a_range_is_asked_once_and_only_new_priced_days_are_kept() {
        let t = ScriptedTransport::from_script(&serde_json::json!({ "GET /api/v1/historical_prices": [{ "status": 200, "body": { "prices": [
            [1788134400000u64, 60100.5], [1788220800000u64, 0], [1788307200000u64, null], [1788393600000u64, 60300], [1788480000000u64, 60400], [1788566400000u64, 1] ] } }] }));
        let api = Feed::DataApi(DataApi::new(Config { url: "http://data-api:3000".into(), token: "t".into() }, t.clone(), t.clone()));
        let fetch = Fetch::usd("bitcoin".into(), "BTC".into(), day("2026-08-31"), day("2026-09-03"));
        let have: HashSet<NaiveDate> = [day("2026-09-03")].into();
        let now = "2030-01-01T00:00:00Z".parse().unwrap();
        let rows = fetch_range(&api, &fetch, &have, now).await.unwrap();
        assert_eq!(rows, [("BTC".to_string(), day("2026-08-31"), "60100.5".to_string())]);
        let q: Vec<(String, String)> = t.requests()[0].query.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
        assert_eq!(q, [("coin_id", "bitcoin"), ("currency", "usd"), ("from", "1788134400"), ("to", "1788480000")].map(|(k, v)| (k.to_string(), v.to_string())));
        let all: HashSet<NaiveDate> = ["2026-08-31", "2026-09-01", "2026-09-02", "2026-09-03"].map(day).into();
        assert!(fetch_range(&api, &fetch, &all, now).await.unwrap().is_empty());
        assert_eq!(t.requests().len(), 1, "a covered range asks nothing");
    }

    /// D-CG-HISTORY-WINDOW: a demo key's span is asked from the window's first day (2025-11-04 at 2026-11-03 12:00 UTC);
    /// a span wholly before it, or whose window days are all stored, asks nothing; a pro key is not clipped.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_demo_span_is_clipped_to_the_window() {
        use crate::jobs::coingecko::{CoinGecko, Throttle};
        let now: chrono::DateTime<chrono::Utc> = "2026-11-03T12:00:00Z".parse().unwrap();
        let feed = |ping: u16| {
            let t = ScriptedTransport::default();
            t.reply("GET /api/v3/ping", ping, serde_json::json!({}))
             .reply("GET /api/v3/coins/bitcoin/market_chart/range", 200, serde_json::json!({ "prices": [[1762128000000u64, 1], [1762214400000u64, 2], [1762300800000u64, 3]] }));
            (Feed::CoinGecko(CoinGecko::new("k", t.clone()).with_throttle(std::sync::Arc::new(Throttle::new(250)))), t)
        };
        let crossing = Fetch::usd("bitcoin".into(), "BTC".into(), day("2025-11-01"), day("2025-11-05"));
        let (demo, t) = feed(401);
        let rows = fetch_range(&demo, &crossing, &HashSet::new(), now).await.unwrap();
        assert_eq!(rows.iter().map(|r| r.1.to_string()).collect::<Vec<_>>(), ["2025-11-04", "2025-11-05"], "the cutoff day is kept, earlier days are not");
        assert_eq!(t.requests()[1].query[0], ("from", "1762214400".to_string()), "asked from the cutoff's midnight");
        let before = Fetch::usd("bitcoin".into(), "BTC".into(), day("2025-10-01"), day("2025-11-03"));
        assert!(fetch_range(&demo, &before, &HashSet::new(), now).await.unwrap().is_empty());
        let stored: HashSet<NaiveDate> = [day("2025-11-04"), day("2025-11-05")].into();
        assert!(fetch_range(&demo, &crossing, &stored, now).await.unwrap().is_empty());
        assert_eq!(t.requests().len(), 2, "one ping, one range; nothing for the span before the window or the stored window days");
        let (pro, t) = feed(200);
        assert_eq!(fetch_range(&pro, &crossing, &HashSet::new(), now).await.unwrap().len(), 3);
        assert_eq!(t.requests()[1].query[0], ("from", "1761955200".to_string()), "a pro key asks the whole span");
    }

    /// Scripted fetches, recorded.
    struct Script { answers: Vec<Vec<(NaiveDate, Dec)>>, asked: Vec<Fetch> }
    impl Fetcher for Script {
        fn range(&mut self, f: &Fetch, _: &HashSet<NaiveDate>) -> Result<Vec<(NaiveDate, Dec)>, String> {
            self.asked.push(f.clone());
            Ok(if self.answers.is_empty() { vec![] } else { self.answers.remove(0) })
        }
    }

    /// 2.x caches no failure: each lookup of a day nobody prices fetches again, and is a zero and a warning; a fetch
    /// that brings the day serves every later lookup without a request. A symbol no coin can be named for is a zero and a
    /// warning with no request.
    #[test]
    fn a_price_nobody_has_is_a_zero_and_a_warning_every_lookup() {
        let r = Reference::load(&catalogue(), &venue("alpaca"), &names(&["MSFT", "NOSUCH", "BTC"])).unwrap();
        let fx = FxTable::default();
        let at = At::from_sql("2026-09-09 12:00:00").unwrap();
        let mut script = Script { answers: vec![vec![], vec![(day("2026-09-09"), Dec::from_i64(200))]], asked: vec![] };
        {
            let mut ps = PriceService::new(&r, &fx, day("2026-10-01"), &mut script);
            assert!(ps.price_at("MSFT", "USD", at, Some("alpaca")).unwrap().is_zero());
            assert_eq!(ps.price_at("MSFT", "USD", at, Some("alpaca")).unwrap().to_s_f(), "200.0");
            assert_eq!(ps.price_at("MSFT", "USD", at, Some("alpaca")).unwrap().to_s_f(), "200.0");
            assert!(ps.price_at("NOSUCH", "USD", at, Some("alpaca")).unwrap().is_zero());
            assert_eq!(ps.warnings, ["MSFT/USD 2026-09-09", "NOSUCH/USD 2026-09-09"]);
        }
        assert_eq!(script.asked.len(), 2);
        assert_eq!((script.asked[0].coin.as_str(), script.asked[0].symbol.as_str(), script.asked[0].from, script.asked[0].to), ("MSFT.US", "MSFT", day("2026-06-03"), day("2026-10-01")));
    }

    /// A coin recorded under the name in a row the walk leaves out still owns the bare key (`record_coins` reads the
    /// whole history, as the table does).
    #[test]
    fn a_coin_recorded_in_a_row_the_walk_leaves_out_keeps_the_security_off_its_key() {
        let c = catalogue();
        c.execute_batch("INSERT INTO assets VALUES (7, 'ABC.US', 'Stock', 'ABC', NULL), (8, 'abc-coin', 'Cryptocurrency', 'ABCX', NULL);
                         INSERT INTO tickers VALUES (1, 1, 'ABC', 7);
                         CREATE TABLE account_transactions (id INTEGER PRIMARY KEY, user_id INTEGER, exchange_id INTEGER, base_currency TEXT, base_asset_id INTEGER);
                         INSERT INTO account_transactions VALUES (1, 1, 2, 'ABC', 8);").unwrap();
        let mut r = Reference::load(&c, &venue("alpaca"), &names(&["ABC"])).unwrap();
        assert_eq!(price_key(&r, "ABC", Some(&venue("alpaca")), None, &[], false).map(|k| k.0).as_deref(), Some("ABC"));
        r.record_coins(&c, 1).unwrap();
        let fx = FxTable::default();
        let mut script = Script { answers: vec![vec![(day("2026-10-08"), Dec::from_i64(12))]], asked: vec![] };
        {
            let mut ps = PriceService::new(&r, &fx, day("2026-10-15"), &mut script);
            assert_eq!(ps.price_at("ABC", "USD", At::from_sql("2026-10-08 12:00:00").unwrap(), Some("alpaca")).unwrap().to_s_f(), "12.0");
        }
        assert_eq!(script.asked[0].symbol, "stock:ABC");
        assert_eq!(row_price_key(&c, 1, 1, "Exchanges::Alpaca", "ABC", None, day("2026-10-08")).unwrap().as_deref(), Some("stock:ABC"), "the table agrees");
    }

    /// TrackerHelper#tracker_price_key: the table reads a row's price under the key its identity names, with what the
    /// owner's rows at the venue recorded standing in for a row that recorded nothing; none for a name still both.
    #[test]
    fn the_table_reads_a_row_s_price_under_its_identity_s_key() {
        let c = catalogue();
        c.execute_batch("INSERT INTO tickers VALUES (1, 1, 'BTC', 5), (2, 1, 'BTC', 4), (3, 1, 'MSFT', 6);
                         CREATE TABLE account_transactions (id INTEGER PRIMARY KEY, user_id INTEGER, exchange_id INTEGER, base_currency TEXT, base_asset_id INTEGER);
                         INSERT INTO account_transactions VALUES (1, 2, 1, 'BTC', 5);").unwrap();
        let key = |owner: i64, exchange: i64, kind: &str, symbol: &str, own: Option<i64>| row_price_key(&c, owner, exchange, kind, symbol, own, day("2026-10-08")).unwrap();
        assert_eq!(key(1, 1, "Exchanges::Alpaca", "BTC", None), None, "nothing says which");
        assert_eq!(key(1, 1, "Exchanges::Alpaca", "BTC", Some(4)).as_deref(), Some("BTC"));
        assert_eq!(key(1, 1, "Exchanges::Alpaca", "MSFT", None).as_deref(), Some("MSFT"), "a name no coin shares: as before");
        assert_eq!(key(2, 1, "Exchanges::Alpaca", "BTC", None).as_deref(), Some("stock:BTC"), "the venue's other rows recorded the security");
        assert_eq!(key(2, 2, "Exchanges::Binance", "BTC", None).as_deref(), Some("BTC"));
    }

    /// A missing ECB rate warns on every record that leans on it and falls back to the BTC cross: Bitcoin by its identity
    /// (plan r10 C8), its prices `asset_prices`'; a legacy `BTC` row gives no cross.
    #[test]
    fn a_missing_rate_falls_back_to_the_btc_cross_and_warns_each_time() {
        let c = catalogue();
        c.execute_batch("CREATE TABLE asset_prices (id INTEGER PRIMARY KEY, external_id TEXT NOT NULL, currency TEXT NOT NULL, date TEXT NOT NULL, price TEXT NOT NULL, UNIQUE (external_id, currency, date));
                         INSERT INTO historical_prices (asset, currency, date, price) VALUES ('BTC', 'EUR', '2026-09-10', '50000'), ('BTC', 'USD', '2026-09-10', '60000');
                         INSERT INTO asset_prices (external_id, currency, date, price) VALUES ('bitcoin', 'EUR', '2026-09-09', '50000'), ('bitcoin', 'USD', '2026-09-09', '60000')").unwrap();
        let mut r = Reference::load(&c, &venue("alpaca"), &names(&["BTC"])).unwrap();
        r.learn(&c, &[]).unwrap();
        {
            let fx = FxTable::load(&c).unwrap();
            let mut unfetched = Unfetched;
            let mut ps = PriceService::new(&r, &fx, day("2026-10-01"), &mut unfetched);
            assert!(ps.convert_fiat(&Dec::from_i64(10), "EUR", "USD", At::from_sql("2026-09-10 12:00:00").unwrap()).unwrap().is_zero(), "the legacy BTC rows are no cross");
        }
        let fx = FxTable::load(&c).unwrap();
        let at = At::from_sql("2026-09-09 12:00:00").unwrap();
        let mut none = NoFetch;
        let mut ps = PriceService::new(&r, &fx, day("2026-10-01"), &mut none);
        assert_eq!(ps.convert_fiat(&Dec::from_i64(10), "EUR", "USD", at).unwrap().to_s_f(), "12.0");
        assert_eq!(ps.convert_fiat(&Dec::from_i64(10), "EUR", "USD", at).unwrap().to_s_f(), "12.0");
        assert_eq!(ps.warnings, ["FX EUR/USD 2026-09-09", "FX EUR/USD 2026-09-09"]);
    }
}
