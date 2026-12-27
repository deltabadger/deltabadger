//! PortfolioSnapshot::BackfillJob: one forward sweep from the first
//! transaction to yesterday, valuing what was held at the end of each day at that day's close, with money in read
//! term by term off the ledger walk. Rewrites every earlier day of both tables and stamps the history's version.
use crate::tracker::spellings::Label;
use super::prices::{self, coin_ids_over, Fetch, Venue};
use super::rows::{Kind, Stored};
use super::snapshot::{upsert_whole, Day};
use super::walk::Term;
use super::{fiat, stable};
use crate::crypto::Cipher;
use crate::figures::{dec::Dec, FiguresError};
use chrono::NaiveDate;
use rusqlite::{Connection, OptionalExtension};
use std::collections::{BTreeMap, HashMap};

/// How far a last observed price is carried over a hole (CARRY_LIMIT).
pub const CARRY_LIMIT: usize = 7;
/// The categories whose prices live under `stock:` and come from the broker's own daily bars.
const STOCK_CATEGORIES: [&str; 4] = ["Stock", "Common Stock", "ETF", "Fund"];
/// PortfolioSnapshot::HISTORY_VERSION.
const HISTORY_VERSION: i64 = 1;

pub fn history_key(user_id: i64) -> String { format!("snapshot_history_version_{user_id}") }
pub fn price_key(user_id: i64) -> String { format!("snapshot_price_generation_{user_id}") }
/// D-CG-429-STOPS-PRICES (Rust's own key): the last sweep's price requests met a 429, so its gaps are still to be asked.
pub fn rate_limited_key(user_id: i64) -> String { format!("rust_snapshot_prices_pending_{user_id}") }
/// The calculation a stored history was swept by (Rust's own key; 2.x has none): a history of another one is swept again.
/// 2: coin-quoted single rows are two legs (D-TRACKER-COIN-QUOTE), transfers wait for their funds (D-TRACKER-TRANSFER-ORDER),
/// a non-cash sale's own fee leaves (D-TRACKER-HISTORY-SELL-FEE). 3: the sweep records what it could not price
/// (`tracker::unpriced`, PLAN-venue-prices S1), so every stored history is swept once more to get that record. 4: a coin's
/// days the provider left unstored are asked of its venues (D-VENUE-HISTORY-FALLBACK). 5: a security's corporate action
/// never restates a coin's lots under the symbol they share (#1061). 6: a timed Alpaca CFEE stands after its fill and an
/// unknown opening value is recorded (D-TAX-CFEE-MATCHED-FILL). 7: coins are priced by identity from asset_prices, an
/// unidentified leg is unpriced (D-TRACKER-COIN-PRICE-KEYS). 9: a day is partial only for a holding with no price; an
/// unknown cost (an incomplete term) or a quantity below zero (history the venue never gave) values the day as it is.
/// 10: Binance's LUNA rename day (2022-05-28) is the old coin; the identity stamp is `v2` (rows added since the last
/// fingerprint never hold the chart).
pub const CALCULATION: &str = "10";
pub fn calculation_key(user_id: i64) -> String { format!("snapshot_calculation_version_{user_id}") }
/// Where a sweep's venue history reads resume after the budget cut one off (Rust only, D-VENUE-HISTORY-FALLBACK).
pub fn venue_cursor_key(user_id: i64) -> String { format!("rust_venue_history_cursor_{user_id}") }
/// Records that the user's history is this calculation's (and ends a recalculation's loading gate).
pub fn mark_calculated(c: &Connection, cipher: &Cipher, user_id: i64, now: chrono::DateTime<chrono::Utc>) -> Result<(), FiguresError> {
    crate::app_config::delete(c, &attempt_key(user_id)).map_err(FiguresError::Data)?;
    crate::app_config::set(c, cipher, &calculation_key(user_id), CALCULATION, now).map_err(FiguresError::Data)
}

/// The sweeps tried since the user's history became owed a recalculation (Rust only, plan r10 §1.7 loading gate).
pub fn attempt_key(user_id: i64) -> String { format!("rust_snapshot_attempt_{user_id}") }
/// The sweeps a recalculation is waited for before the stored history is drawn again, marked stale.
pub const GATE_ATTEMPTS: i64 = 3;
/// Plan r10 §1.7: whether the chart waits for a recalculation. None: the stored history is current, or no sweep is owed
/// (a history this install never swept under a calculation). Some(true): owed (an upgrade's older calculation, or the
/// coin identities changed) and fewer than GATE_ATTEMPTS sweeps tried: the chart waits. Some(false): the sweeps keep
/// failing: the stored days are drawn, said to be stale.
pub fn gate(c: &Connection, cipher: &Cipher, user_id: i64) -> Result<Option<bool>, FiguresError> {
    let stamp = crate::app_config::get(c, cipher, &calculation_key(user_id)).map_err(FiguresError::Data)?;
    if stamp.as_deref() == Some(CALCULATION) { return Ok(None); }
    let attempts = crate::app_config::get_plain(c, &attempt_key(user_id)).map_err(FiguresError::Data)?;
    if attempts.is_none() && stamp.is_none() { return Ok(None); }
    let tried: i64 = attempts.and_then(|a| a.parse().ok()).unwrap_or(0);
    Ok(Some(tried < GATE_ATTEMPTS))
}
/// A sweep begins while a recalculation is owed: one more attempt.
pub fn count_attempt(c: &Connection, cipher: &Cipher, user_id: i64, now: chrono::DateTime<chrono::Utc>) -> Result<(), FiguresError> {
    if gate(c, cipher, user_id)?.is_none() { return Ok(()); }
    let tried: i64 = crate::app_config::get_plain(c, &attempt_key(user_id)).map_err(FiguresError::Data)?.and_then(|a| a.parse().ok()).unwrap_or(0);
    crate::app_config::set_plain(c, &attempt_key(user_id), &(tried + 1).to_string(), now).map_err(FiguresError::Data)
}

/// The users whose chart waits for a recalculation at start, and the users whose gate could not be read.
#[derive(Debug, Default, PartialEq)]
pub struct Owed { pub users: Vec<i64>, pub unreadable: Vec<(i64, String)> }
/// The users `gate` holds the chart for (an upgrade's older calculation, or changed coin identities): the start wakes
/// their sweep, so the first visit after an upgrade finds it done. One user's unreadable gate never drops the others.
pub fn owed_at_start(c: &Connection, cipher: &Cipher) -> Result<Owed, FiguresError> {
    let mut s = c.prepare("SELECT id FROM users WHERE id > 0 ORDER BY id")?;
    let ids: Vec<i64> = s.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    let mut owed = Owed::default();
    for id in ids {
        match gate(c, cipher, id) {
            Ok(Some(true)) => owed.users.push(id),
            Ok(_) => {}
            Err(e) => owed.unreadable.push((id, format!("{e:?}"))),
        }
    }
    Ok(owed)
}

/// A fingerprint of the labels a walk resolved (`note_identity`, the sweep's fence).
pub fn fingerprint(labels: &super::labels::Labels) -> String {
    use sha2::Digest;
    if !labels.identity.is_empty() { return labels.identity.clone(); }
    hex::encode(sha2::Sha256::digest(format!("{labels:?}").as_bytes()))
}

/// The fingerprint of the coin identities the user's history was computed with (Rust only, plan r10 §1.7).
pub fn identity_key(user_id: i64) -> String { format!("rust_snapshot_identity_{user_id}") }
/// The identity digest of rows up to `watermark` (`Labels::identity_upto`); labels made by hand (no walk's identity)
/// digest whole.
fn identity_upto(labels: &super::labels::Labels, watermark: i64) -> String {
    if labels.identity.is_empty() { fingerprint(labels) } else { labels.identity_upto(watermark) }
}
/// What `identity_key` stores: `v2:<largest leg row id>:<identity_upto of it>`, so rows added later never read as a
/// changed identity.
pub fn stamp(labels: &super::labels::Labels) -> String {
    let watermark = labels.watermark();
    format!("v2:{watermark}:{}", identity_upto(labels, watermark))
}
/// Delisted coins (plan r10 §1.7): the labels a walk resolved (from the rows, the listings, the catalogue and the held
/// balances) are fingerprinted with each ledger run. When a row the last fingerprint saw, or a balance, resolves to
/// another coin (a listing rebound, a coin added to the catalogue, a balance of a new asset), the calculation stamp is
/// cleared, so the stored history is swept again under them; rows added since are the normal sweep's (`wanted`).
/// Returns whether they changed. The first fingerprint (none stored, or one stored before the `v2` stamp) clears
/// nothing: CALCULATION's bump sweeps an upgraded install.
pub fn note_identity(c: &Connection, user_id: i64, labels: &super::labels::Labels, now: chrono::DateTime<chrono::Utc>) -> Result<bool, FiguresError> {
    let stored = crate::app_config::get_plain(c, &identity_key(user_id)).map_err(FiguresError::Data)?;
    let previous = stored.as_deref().and_then(|s| s.strip_prefix("v2:")).and_then(|s| s.split_once(':')).and_then(|(w, h)| Some((w.parse::<i64>().ok()?, h)));
    let changed = previous.is_some_and(|(watermark, hash)| identity_upto(labels, watermark) != hash);
    if changed {
        crate::app_config::delete(c, &calculation_key(user_id)).map_err(FiguresError::Data)?;
        // The chart waits for the recalculation (`gate`).
        crate::app_config::set_plain(c, &attempt_key(user_id), "0", now).map_err(FiguresError::Data)?;
    }
    let stamp = stamp(labels);
    if stored.as_deref() != Some(stamp.as_str()) { crate::app_config::set_plain(c, &identity_key(user_id), &stamp, now).map_err(FiguresError::Data)?; }
    Ok(changed)
}

/// `PortfolioSnapshot.history_version`: what a stored history was swept from (every row, today's included).
pub fn history_version(c: &Connection, user_id: i64) -> Result<String, FiguresError> {
    // A duplicate account's rows (#710, PLAN-710-6 §5.2) count for nothing: its activity alone moves no version.
    let counted = crate::identity::counted(c, user_id, &crate::venue_ids::Scope::install(c)?.member_sql("t"))?;
    let (count, latest): (i64, Option<String>) = c.query_row(&format!("SELECT count(*), max(t.updated_at) FROM account_transactions t WHERE t.user_id = ?1 AND {counted}"), [user_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let latest = latest.map(|t| crate::codec::parse_time(&t).map(|t| t.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()))
        .transpose().map_err(|e| FiguresError::Data(format!("{e:?}")))?;
    // Classification reads every row, a duplicate's included: with a duplicate, its rows' count and latest change too, so
    // new class evidence sweeps again (none with no duplicate: the version is 2.x's then).
    let suffix = standing_suffix(c, user_id)?;
    let evidence = if suffix.is_empty() { String::new() } else {
        let (all, newest): (i64, Option<String>) = c.query_row("SELECT count(*), max(updated_at) FROM account_transactions WHERE user_id = ?1", [user_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        format!("_c{all}_{}", newest.unwrap_or_default())
    };
    Ok(format!("{HISTORY_VERSION}_{count}_{}{evidence}{suffix}", latest.unwrap_or_default()))
}

/// #710 (PLAN-710-6 §5.2): the duplicate standing a history was swept under, `_d<duplicate>:<survivor>,…` by duplicate;
/// empty with no duplicate, so a version is byte-identical to 2.x's then. Any change of standing changes the version.
fn standing_suffix(c: &Connection, user_id: i64) -> Result<String, FiguresError> {
    let pairs = crate::identity::duplicates(c, user_id)?;
    if pairs.is_empty() { return Ok(String::new()); }
    Ok(format!("_d{}", pairs.iter().map(|(d, s)| format!("{d}:{s}")).collect::<Vec<_>>().join(",")))
}
/// The standing part of a history version (`standing_suffix`).
fn standing_of(version: &str) -> &str { version.find("_d").map_or("", |at| &version[at..]) }
/// Whether `version` was read under another standing than the stored history's. None stored: a change when it is read
/// under any duplicate standing (points written before the first sweep counted the duplicate), none without one.
pub fn standing_changed(c: &Connection, cipher: &Cipher, user_id: i64, version: &str) -> Result<bool, FiguresError> {
    let stored = crate::app_config::get(c, cipher, &history_key(user_id)).map_err(FiguresError::Data)?;
    Ok(match stored { Some(stored) => standing_of(&stored) != standing_of(version), None => !standing_of(version).is_empty() })
}

/// `HistoricalPrice.generation`, over both price tables (delisted coins, plan r10 §1.7: a coin's prices are
/// `asset_prices`'). Both are insert-only, so the sum of their newest ids moves with every write to either.
pub fn generation(c: &Connection) -> Result<i64, FiguresError> {
    let legacy: i64 = c.query_row("SELECT coalesce(max(id), 0) FROM historical_prices", [], |r| r.get(0))?;
    let coins: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'asset_prices')", [], |r| r.get(0))?;
    let coins: i64 = if coins { c.query_row("SELECT coalesce(max(id), 0) FROM asset_prices", [], |r| r.get(0))? } else { 0 };
    Ok(legacy + coins)
}

/// Whether a sweep is wanted, as the tracker page asks for one (`load_history`), for either setting of its cash
/// switch and for each scope it can show (the whole account, and each venue with rows, its own history in
/// `portfolio_venue_snapshots`): a day in the window was never swept, the transactions moved since the last sweep, or a
/// partial day may now be priced. The window is what a sweep writes: the scope's first transaction to yesterday.
/// Stricter than the page: any day of that window missing is wanted (an install offline for a week leaves that week
/// out, a venue's row can be missing beside the whole account's, and the page, which reads what is stored, notices
/// neither). A row outside the window, unswept, missing or partial, never asks for one: no sweep can reach it.
pub fn wanted(c: &Connection, cipher: &Cipher, user_id: i64, today: NaiveDate) -> Result<bool, FiguresError> {
    let yesterday = today.pred_opt().unwrap_or(today);
    let date = |t: Option<String>| t.map(|t| crate::codec::parse_time(&t).map(|t| t.date_naive())).transpose().map_err(|e| FiguresError::Data(format!("{e:?}")));
    // (day, never swept, partial)
    let days = |sql: &str, scope: Option<i64>| -> Result<Vec<(NaiveDate, bool, bool)>, FiguresError> {
        let mut s = c.prepare(sql)?;
        let days: Vec<(String, bool, bool)> = s.query_map(rusqlite::params![user_id, scope], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
        Ok(days.into_iter().filter_map(|(d, unswept, partial)| NaiveDate::parse_from_str(&d, "%Y-%m-%d").ok().map(|d| (d, unswept, partial))).collect())
    };
    // (scope, its first transaction): the whole portfolio, then each account with rows (#710 slice 5; a number 1 with no
    // row yet, minus its exchange id, has no stored day and is wanted until a sweep makes its row).
    // A duplicate account's rows (#710, PLAN-710-6 §5.2) are counted nowhere: no scope of its own, none in the whole one's.
    let any = crate::venue_ids::Scope::install(c)?;
    let counted = crate::identity::counted(c, user_id, &any.member_sql("t"))?;
    let mut scopes: Vec<(Option<i64>, Option<NaiveDate>)> =
        vec![(None, date(c.query_row(&format!("SELECT min(t.transacted_at) FROM account_transactions t WHERE t.user_id = ?1 AND {counted}"), [user_id], |r| r.get(0))?)?)];
    let mut s = c.prepare(&format!("SELECT COALESCE({}, -t.exchange_id) AS a, min(t.transacted_at) FROM account_transactions t WHERE t.user_id = ?1 AND {counted} GROUP BY a ORDER BY a",
                                   any.row_account("t")))?;
    for account in s.query_map([user_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)))? { let (id, first) = account?; scopes.push((Some(id), date(first)?)); }
    // `stale_prices?`: a partial whole-account day a sweep can reach.
    let mut partial = false;
    for (scope, first) in scopes {
        let Some(first) = first.filter(|f| *f <= yesterday) else { continue };
        let days = match scope {
            None => days("SELECT date, held_cost_usd IS NULL, partial FROM portfolio_snapshots WHERE user_id = ?1 AND ?2 IS NULL ORDER BY date", None)?,
            Some(id) => days("SELECT date, held_cost_usd IS NULL, partial FROM exchange_account_snapshots WHERE user_id = ?1 AND account_id = ?2 ORDER BY date", Some(id))?,
        };
        let window: Vec<&(NaiveDate, bool, bool)> = days.iter().filter(|(d, _, _)| first <= *d && *d <= yesterday).collect();
        crate::figures::budget::charge(days.len() as u64, 0)?;
        if window.iter().any(|(_, unswept, _)| *unswept) || (window.len() as i64) < prices::span(first, yesterday) { return Ok(true); }
        partial |= scope.is_none() && window.iter().any(|(_, _, p)| *p);
    }
    if crate::app_config::get(c, cipher, &history_key(user_id)).map_err(FiguresError::Data)? != Some(history_version(c, user_id)?) { return Ok(true); }
    if crate::app_config::get(c, cipher, &calculation_key(user_id)).map_err(FiguresError::Data)?.as_deref() != Some(CALCULATION) { return Ok(true); }
    // Whatever the days say: a price carried over a gap the 429 left reads as a complete day.
    if crate::app_config::exists(c, &rate_limited_key(user_id)).map_err(FiguresError::Data)? { return Ok(true); }
    Ok(partial && crate::app_config::get(c, cipher, &price_key(user_id)).map_err(FiguresError::Data)? != Some(generation(c)?.to_string()))
}

/// One instrument of `load_prices`: the key its prices are stored under, the symbol, whether it is a stock, the first
/// day it was touched, the venue that touched it first (its identity is read off that venue), and for a coin the one
/// coin its identity names (its external id), if one is named.
#[derive(Clone, Debug)]
/// `sources` (Rust only, PLAN-venue-prices S3): every venue that touched the key, in first-touch order, `venue` first.
pub struct Instrument { pub key: String, pub symbol: String, pub stock: bool, pub from: NaiveDate, pub venue: Venue, pub coin: Option<Option<String>>, pub sources: Vec<Venue> }

/// A stock (true) or a coin with the one class it names.
type Identity = (bool, Option<Option<String>>);

/// `identity_of` on the stock venue: Some((true, None)) a stock, Some((false, the one coin named)) a coin, None a name
/// that is both. The assets the venue's rows recorded under the symbol decide; with none recorded, what the venue lists
/// under it, then the catalogue.
fn identity_of(c: &Connection, user_id: i64, venue: &Venue, symbol: &str) -> Result<Option<Identity>, FiguresError> {
    type Candidate = (i64, Option<String>, Option<String>);
    let read = |sql: &str, params: &[&dyn rusqlite::ToSql]| -> Result<Vec<Candidate>, FiguresError> {
        let mut s = c.prepare_cached(sql)?;
        let mut q = s.query(params)?;
        let mut out: Vec<Candidate> = vec![];
        while let Some(row) = q.next()? {
            crate::figures::budget::charge(1, 0)?;
            let asset: Candidate = (row.get(0)?, row.get(1)?, row.get(2)?);
            if !out.iter().any(|(id, _, _)| *id == asset.0) { out.push(asset); }
        }
        Ok(out)
    };
    // Classification (#710): a duplicate is the same venue account, so its rows are evidence of what an asset is, as on main.
    let mut candidates = read("SELECT a.id, a.category, a.external_id FROM account_transactions t JOIN assets a ON a.id = t.base_asset_id \
                               WHERE t.user_id = ?1 AND t.exchange_id = ?2 AND t.base_currency = ?3 ORDER BY t.id", rusqlite::params![user_id, venue.id, symbol])?;
    if candidates.is_empty() {
        candidates = read("SELECT a.id, a.category, a.external_id FROM tickers t JOIN assets a ON a.id = t.base_asset_id \
                           WHERE t.exchange_id = ?1 AND t.base = ?2 ORDER BY t.id", rusqlite::params![venue.id, symbol])?;
    }
    if candidates.is_empty() { candidates = read("SELECT id, category, external_id FROM assets WHERE symbol = ?1 ORDER BY id", rusqlite::params![symbol])?; }
    let (stocks, coins): (Vec<_>, Vec<_>) = candidates.into_iter().partition(|(_, category, _)| category.as_deref().is_some_and(|c| STOCK_CATEGORIES.contains(&c)));
    Ok(match (stocks.is_empty(), coins.len()) {
        (true, 1) => Some((false, Some(coins[0].2.clone()))),
        (true, _) => Some((false, None)),
        (false, 0) => Some((true, None)),
        _ => None,
    })
}

/// The coin a symbol means over each stretch of the window: the one its identity named where no dated alias cuts the
/// symbol, else Tax::AssetIdentity's.
fn coins_of(reference: &prices::Reference, i: &Instrument, last: NaiveDate) -> Vec<(NaiveDate, NaiveDate, String)> {
    match &i.coin {
        // A coin by its identity is that coin on every day.
        Some(Some(named)) if i.key.starts_with("coin:") => vec![(i.from, last, named.clone())],
        Some(named) if !prices::dated_alias(&i.symbol, Some(&i.venue)) => named.iter().map(|coin| (i.from, last, coin.clone())).collect(),
        _ => coin_ids_over(reference, &i.symbol, &i.venue, i.from, last),
    }
}

/// A stock's closes to fetch from the broker (`stock_price_range`): the key to read them with, and the window.
#[derive(Clone, Debug)]
pub struct Bars { pub api_key_id: i64, pub symbol: String, pub from: NaiveDate, pub to: NaiveDate }

/// A coin's days the provider left unstored, asked of the venues that held it, in first-touch order (Rust only,
/// D-VENUE-HISTORY-FALLBACK): each `(exchange id, the user's first key of it)`, and its dated spans as assets.
#[derive(Clone, Debug)]
pub struct VenueHistory { pub key: String, pub sources: Vec<(i64, Option<i64>)>, pub segments: Vec<crate::sync::venue_history::Segment> }

/// One fetch of `load_prices`: a coin's range from data-api, a stock's closes from the broker, or a coin's remaining
/// days from its venues.
#[derive(Clone, Debug)]
pub enum Close { Range(Fetch), Bars(Bars), Venue(VenueHistory) }

/// What `load_prices` fetches before it reads, instrument by instrument, and the key each venue's symbol is priced
/// under (`@price_keys`: none for a name that is both a stock and a coin, whose days are unpriced).
#[derive(Clone, Debug, Default)]
pub struct Plan { pub instruments: Vec<Instrument>, pub fetches: Vec<Close>, pub keys: HashMap<(String, String), Option<String>>, pub user_id: i64,
                  /// The fingerprint of the labels the plan was made under (`fingerprint`): the sweep's write refuses others.
                  pub identity: String }

/// `touched`, `identity_of` and the instruments over every row: per venue and symbol (cash left out) the first day it
/// was touched there, a linked transfer touching its destination too; on a crypto venue a symbol is a coin, on a stock
/// venue its identity decides, keyed `stock:SYM` when it is a stock. One instrument per key, its identity read off the
/// venue that touched it first.
pub fn plan(c: &Connection, user_id: i64, rows: &[Stored], first: NaiveDate, last: NaiveDate) -> Result<Plan, FiguresError> {
    // The catalogue and the stored closes, read once; each venue's key, once.
    let mut reference = prices::Reference::load(c, &Venue::alpaca(c)?, &prices::symbols(rows))?;
    reference.learn(c, rows)?;
    let mut keys_of: HashMap<i64, Option<i64>> = HashMap::new();
    let mut touched: Vec<((String, String), NaiveDate, String)> = vec![];
    let mut seen: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    for r in rows {
        crate::figures::budget::charge(1, 0)?;
        let date = r.date().max(first);
        let venues = std::iter::once(r.venue.clone()).chain(r.to_venue.clone());
        let venues: Vec<String> = venues.collect();
        for label in [Some(&r.base), r.quote.as_ref(), r.fee_currency.as_ref()].into_iter().flatten() {
            // Codex: skipped as cash by its label's class (a security booked as USD has closes to plan).
            if label.is_cash() { continue; }
            let symbol = label.as_str();
            for v in &venues {
                if seen.insert((v.clone(), symbol.to_string())) { touched.push(((v.clone(), symbol.to_string()), date, v.clone())); }
            }
        }
    }
    let mut plan = Plan { user_id, ..Plan::default() };
    let mut index: HashMap<String, usize> = HashMap::new();
    for ((venue_name, symbol), from, _) in touched {
        crate::figures::budget::charge(1, 0)?;
        let Some(venue) = reference.venue(&venue_name).cloned() else { plan.keys.insert((venue_name, symbol), None); continue };
        // Delisted coins (plan r10 §1.5): a coin label is its coin's instrument, under the coin's key; a label no evidence
        // identifies has none.
        let (identity, coin_key) = match reference.resolve(&symbol) {
            prices::Resolved::Coin(ext) => (Some((false, Some(Some(ext.clone())))), Some(prices::coin_key(&ext))),
            prices::Resolved::Unidentified => (None, None),
            // Codex r1: a security the map resolved (the BTC ETF beside bitcoin at Alpaca) is not classified again by symbol.
            prices::Resolved::Security => (Some((true, None)), None),
            prices::Resolved::Symbol => (if venue.stock { identity_of(c, user_id, &venue, &symbol)? } else { Some((false, None)) }, None),
        };
        let Some((stock, coin)) = identity else { plan.keys.insert((venue_name, symbol), None); continue };
        let key = coin_key.unwrap_or_else(|| if stock { format!("stock:{symbol}") } else { symbol.clone() });
        plan.keys.insert((venue_name, symbol.clone()), Some(key.clone()));
        match index.get(&key) {
            Some(&i) => {
                let known = &mut plan.instruments[i];
                known.from = known.from.min(from);
                if known.coin.is_none() { known.coin = coin; }
                if !known.sources.iter().any(|v| v.id == venue.id) { known.sources.push(venue); }
            }
            None => { index.insert(key.clone(), plan.instruments.len()); plan.instruments.push(Instrument { key, symbol, stock, from, sources: vec![venue.clone()], venue, coin }); }
        }
    }
    for i in &plan.instruments {
        crate::figures::budget::charge(1, 0)?;
        if !i.stock {
            let spans = coins_of(&reference, i, last);
            for (from, to, coin) in &spans {
                plan.fetches.push(Close::Range(Fetch::usd(coin.clone(), i.key.clone(), *from, *to)));
            }
            // The venues' own days after the provider's (D-VENUE-HISTORY-FALLBACK): each span's coin as its one asset (a
            // coin id two assets carry is not guessed at).
            let mut segments = vec![];
            for (from, to, coin) in spans {
                let mut s = c.prepare_cached("SELECT id FROM assets WHERE external_id = ?1 LIMIT 2")?;
                let ids: Vec<i64> = s.query_map([&coin], |r| r.get(0))?.collect::<Result<_, _>>()?;
                if let [asset] = ids.as_slice() { segments.push(crate::sync::venue_history::Segment { from, to, asset: *asset }); }
            }
            if !segments.is_empty() {
                let mut sources = vec![];
                // A venue whose candles are another unit's on some days is never asked (resolver::NO_VENUE_CANDLES).
                let refused = |v: &prices::Venue| super::resolver::NO_VENUE_CANDLES.iter().any(|(n, coin)| *n == v.name_id && i.key == prices::coin_key(coin));
                for v in i.sources.iter().filter(|v| !refused(v)) {
                    let key: Option<i64> = c.query_row("SELECT id FROM api_keys WHERE user_id = ?1 AND exchange_id = ?2 ORDER BY id LIMIT 1", [user_id, v.id], |r| r.get(0)).optional()?;
                    sources.push((v.id, key));
                }
                if !sources.is_empty() { plan.fetches.push(Close::Venue(VenueHistory { key: i.key.clone(), sources, segments })); }
            }
            continue;
        }
        // `stock_price_range`: fetch only when nothing is stored from the window's last weekday on, and only with a key
        // of the venue and a ticker of the symbol.
        let last_weekday = prices::last_weekday(i.from, last);
        // What the venue lists under the symbol is checked before any stored close is used: a coin whose symbol the
        // catalogue also has as a stock would otherwise be valued at the stock's closes.
        let ticker = reference.listed_category_on(i.venue.id, &i.symbol);
        if ticker == Some(Some("Cryptocurrency")) { return Err(super::refused("a stock whose ticker on Alpaca is a coin's")); }
        let have = reference.prices_over(&i.key, last_weekday, last).next().is_some();
        if have || ticker.is_none() { continue; }
        let key = match keys_of.get(&i.venue.id) {
            Some(k) => *k,
            None => {
                let k: Option<i64> = c.query_row("SELECT id FROM api_keys WHERE user_id = ?1 AND exchange_id = ?2 ORDER BY id LIMIT 1", [user_id, i.venue.id], |r| r.get(0)).optional()?;
                keys_of.insert(i.venue.id, k);
                k
            }
        };
        let Some(api_key_id) = key else { continue };
        // Only Alpaca's closes are fetched here; a stock venue's stored closes are swept as they are.
        if i.venue.name_id != super::VENUE { return Err(super::refused(&format!("a stock's closes from {}", i.venue.name_id))); }
        plan.fetches.push(Close::Bars(Bars { api_key_id, symbol: i.symbol.clone(), from: i.from, to: last }));
    }
    Ok(plan)
}

/// price key → day → the price that day, the last observed carried at most CARRY_LIMIT days and never across a day
/// the symbol changed coin. Sparse: a day with no price has no entry, so what is held is the prices, which the budget
/// meters; every day walked is a step.
/// The prices `load_prices` builds, read before the money-in walk (whose own fetches it does not see), as 2.x reads them.
pub type Prices = HashMap<String, BTreeMap<NaiveDate, Dec>>;

pub fn prices_by_day(c: &Connection, plan: &Plan, last: NaiveDate) -> Result<Prices, FiguresError> {
    // The catalogue and every stored close of the instruments, read once.
    let reference = prices::Reference::load(c, &Venue::alpaca(c)?, &plan.instruments.iter().flat_map(|i| [i.symbol.clone(), i.key.clone()]).collect())?;
    let mut out = HashMap::new();
    for i in &plan.instruments {
        // ponytail: `coins` holds one stretch per dated alias of the symbol (ALIASES has eight), so this find is bounded.
        let coins = if i.stock { vec![] } else { coins_of(&reference, i, last) };
        let coin_on = |d: NaiveDate| if i.stock { Some(i.key.clone()) } else { coins.iter().find(|(f, l, _)| *f <= d && d <= *l).map(|(_, _, c)| c.clone()) };
        let observed: HashMap<&NaiveDate, &Dec> = reference.prices_over(&i.key, i.from, last).collect();
        let (mut latest, mut carried, mut days) = (None::<Dec>, 0usize, BTreeMap::new());
        let mut day = i.from;
        while day <= last {
            crate::figures::budget::charge(1, 0)?;
            if day > i.from && coin_on(day) != coin_on(day.pred_opt().unwrap_or(day)) { latest = None; }
            carried = if observed.contains_key(&day) { 0 } else { carried + 1 };
            if let Some(p) = observed.get(&day) { latest = Some((*p).clone()); }
            if let (true, Some(p)) = (carried <= CARRY_LIMIT, &latest) { days.insert(day, p.clone()); }
            day = match day.succ_opt() { Some(d) => d, None => break };
        }
        out.insert(i.key.clone(), days);
    }
    Ok(out)
}

/// A sweep's output: every day's whole-account row, and each account's rows once its history has begun (account id; an
/// account with no row yet, minus its exchange id: `store` makes the row). `unpriced` (Rust only): per account, the
/// symbols held on some swept day with no price that day.
pub struct Swept { pub whole: Vec<(NaiveDate, Day)>, pub venue: Vec<(i64, NaiveDate, Day)>, pub unpriced: super::unpriced::ByVenue }

/// Quantities per location (an account, `walk::location`), by symbol.
type Held = BTreeMap<String, BTreeMap<String, Dec>>;

/// The quantities `sweep` holds per location and symbol once every one of `rows` is applied (rows in walk order).
pub fn held(rows: &[Stored]) -> Result<BTreeMap<String, BTreeMap<String, Dec>>, FiguresError> {
    let by_id: HashMap<i64, &Stored> = rows.iter().map(|r| (r.id, r)).collect();
    let inverse: std::collections::HashSet<i64> = rows.iter().filter_map(|r| r.linked_to).collect();
    let mut held: Held = BTreeMap::new();
    for t in rows { apply(&mut held, t, &|r: &Stored| r.linked_to.is_some() || inverse.contains(&r.id), &by_id)?; }
    Ok(held)
}

fn add(held: &mut Held, venue: &str, symbol: &str, amount: &Dec) -> Result<(), FiguresError> {
    crate::figures::budget::charge(1, 0)?;
    let q = held.entry(venue.to_string()).or_default().entry(symbol.to_string()).or_insert_with(Dec::zero);
    *q = (&*q + amount)?;
    Ok(())
}

/// `sweep`: every row applied as its day comes round, per account (#710 slice 5: the location is the account; a linked
/// transfer lands on its destination at the withdrawal), the funding an exchange that lends no cash never reported added
/// back, money in read off the ledger's terms per account, then each account's quantities valued at its exchange's prices;
/// the whole portfolio is the accounts' sum. `fx` values fiat cash.
pub fn sweep(plan: &Plan, prices: &Prices, rows: &[Stored], terms: &[Term], first: NaiveDate, last: NaiveDate, fx: &super::fx::FxTable) -> Result<Swept, FiguresError> {
    use super::walk::location;
    let by_id: HashMap<i64, &Stored> = rows.iter().map(|r| (r.id, r)).collect();
    let inverse: std::collections::HashSet<i64> = rows.iter().filter_map(|r| r.linked_to).collect();
    let linked = |r: &Stored| r.linked_to.is_some() || inverse.contains(&r.id);
    // The exchange of each location: its pricing (`plan.keys`) and its cash rule.
    let names = super::walk::names(rows);
    let name = |location: &str| names.get(location).cloned().unwrap_or_default();
    let locations: Vec<String> = rows.iter().map(|r| location(r.account)).collect();
    let closers = super::walk::closers_of(&rows.iter().zip(&locations).map(|(r, l)| (l.as_str(), r.group.as_deref())).collect::<Vec<_>>());
    let mut opened: HashMap<String, NaiveDate> = HashMap::new();
    for r in rows { for a in std::iter::once(r.account).chain(r.to_account) { opened.entry(location(a)).or_insert_with(|| r.date()); } }
    let mut held: Held = BTreeMap::new();
    let mut cash: BTreeMap<(String, String), Dec> = BTreeMap::new();
    let mut invested: BTreeMap<String, Dec> = BTreeMap::new();
    let (mut next_row, mut next_term) = (0usize, 0usize);
    let mut out = Swept { whole: vec![], venue: vec![], unpriced: BTreeMap::new() };
    let mut day = first;
    while day <= last {
        crate::figures::budget::check()?;
        while next_row < rows.len() && rows[next_row].date() <= day {
            let i = next_row;
            let t = &rows[i];
            next_row += 1;
            apply(&mut held, t, &linked, &by_id)?;
            if !t.borrowed() {
                for (currency, amount) in super::walk::cash_moves(t.kind, &t.base, &t.amount, t.quote.as_ref(), t.quote_amount.as_ref(), t.fee_currency.as_ref(), t.fee_amount.as_ref())? {
                    let q = cash.entry((location(t.account), currency.to_string())).or_insert_with(Dec::zero);
                    *q = (&*q + &amount)?;
                }
            }
            if let Some(venue) = closers.get(&i) {
                // `unfunded_on`: cash a venue that lends none spent without seeing it arrive was there.
                if !super::walk::LENDS_CASH.contains(&name(venue).as_str()) {
                    for ((exchange, symbol), balance) in cash.iter_mut() {
                        if exchange != venue || !super::cash(symbol) || !balance.is_negative() { continue; }
                        let shortfall = balance.neg();
                        *balance = (&*balance + &shortfall)?;
                        add(&mut held, venue, symbol, &shortfall)?;
                    }
                }
            }
        }
        while next_term < terms.len() && terms[next_term].at.utc().date_naive() <= day {
            let term = &terms[next_term];
            next_term += 1;
            let v = invested.entry(term.exchange.clone()).or_insert_with(Dec::zero);
            *v = (&*v + &term.amount)?;
            if let Some((symbol, quantity)) = &term.opens { add(&mut held, &term.exchange, symbol, quantity)?; }
        }
        let venues: std::collections::BTreeSet<&String> = held.keys().chain(invested.keys()).collect();
        let mut days: Vec<(&String, Day)> = vec![];
        for venue in venues {
            let empty = BTreeMap::new();
            let balances = held.get(venue).unwrap_or(&empty);
            crate::figures::budget::charge(balances.len() as u64, 0)?;
            let lends = super::walk::LENDS_CASH.contains(&name(venue).as_str());
            // Codex: cash by the plan: a symbol the plan holds an instrument for (a non-cash label printed like a currency) is
            // valued as that instrument, not at par or an exchange rate.
            let is_cash = |symbol: &str| super::cash(symbol) && !plan.keys.contains_key(&(name(venue), symbol.to_string()));
            let owed = |symbol: &str, q: &Dec| q.is_negative() && is_cash(symbol) && lends;
            // A quantity below zero is history the venue never gave: valued at nothing, as the page values it, not partial.
            let mut unpriced = false;
            let (mut total, mut value_held) = (Dec::zero(), Dec::zero());
            for (symbol, quantity) in balances {
                if !(quantity.is_positive() || owed(symbol, quantity)) { continue; }
                let value = if is_cash(symbol) && stable(symbol) { Some(quantity.clone()) }
                    else if is_cash(symbol) && fiat(symbol) { match fx.rate(symbol, "USD", day)? { Some(rate) => Some((quantity * &rate)?), None => None } }
                    else {
                        let key = match plan.keys.get(&(name(venue), symbol.clone())) { Some(k) => k.clone(), None => Some(symbol.clone()) };
                        match key.and_then(|k| prices.get(&k).and_then(|d| d.get(&day)).cloned()) { Some(p) => Some((quantity * &p)?), None => None }
                    };
                unpriced |= value.is_none();
                if let (None, Ok(id)) = (&value, venue.parse::<i64>()) { out.unpriced.entry(id).or_default().insert(symbol.clone()); }
                let value = value.unwrap_or_else(Dec::zero);
                total = (&total + &value)?;
                if !is_cash(symbol) { value_held = (&value_held + &value)?; }
            }
            let inv = invested.get(venue).cloned().unwrap_or_else(Dec::zero);
            let held_cost = (&inv - &(&total - &value_held)?)?;
            days.push((venue, Day { value: total, invested: inv, held_value: Some(value_held), held_cost: Some(held_cost),
                                    partial: unpriced }));
        }
        let sum = |f: &dyn Fn(&Day) -> Dec| -> Result<Dec, FiguresError> { let mut s = Dec::zero(); for (_, d) in &days { s = (&s + &f(d))?; } Ok(s) };
        out.whole.push((day, Day {
            value: sum(&|d| d.value.clone())?, invested: sum(&|d| d.invested.clone())?,
            held_value: Some(sum(&|d| d.held_value.clone().unwrap_or_else(Dec::zero))?), held_cost: Some(sum(&|d| d.held_cost.clone().unwrap_or_else(Dec::zero))?),
            partial: days.iter().any(|(_, d)| d.partial),
        }));
        for (venue, row) in days {
            if let (Some(since), Ok(id)) = (opened.get(venue.as_str()), venue.parse::<i64>()) { if day >= *since { out.venue.push((id, day, row)); } }
        }
        day = match day.succ_opt() { Some(d) => d, None => break };
    }
    Ok(out)
}

/// `apply`: quantities move as the tax engines move them, fees included, on the row's account; a linked withdrawal moves
/// what arrived to its destination's account.
fn apply(held: &mut Held, t: &Stored, linked: &dyn Fn(&Stored) -> bool, by_id: &HashMap<i64, &Stored>) -> Result<(), FiguresError> {
    let here = super::walk::location(t.account);
    let venue = here.as_str();
    held.entry(venue.to_string()).or_default();
    let acquired = || -> Result<Dec, FiguresError> {
        match (&t.fee_currency, &t.fee_amount) {
            (Some(fc), Some(fee)) if *fc == t.base => { let net = (&t.amount - fee)?; Ok(if net.is_negative() { Dec::zero() } else { net }) }
            _ => Ok(t.amount.clone()),
        }
    };
    match t.kind {
        Kind::Buy | Kind::SwapIn | Kind::StakingReward | Kind::LendingInterest | Kind::Airdrop | Kind::Mining | Kind::OtherIncome => add(held, venue, t.base.as_str(), &acquired()?)?,
        Kind::Deposit => if !linked(t) { add(held, venue, t.base.as_str(), &acquired()?)? },
        Kind::Sell | Kind::SwapOut | Kind::Fee | Kind::Lost | Kind::WithholdingTax => add(held, venue, t.base.as_str(), &t.amount.neg())?,
        Kind::Withdrawal => {
            if !linked(t) { add(held, venue, t.base.as_str(), &t.amount.neg())?; }
            else {
                // `withdraw`: the network fee leaves, and the rest lands where it was sent, at the withdrawal.
                let deposit = t.linked_to.and_then(|d| by_id.get(&d)).ok_or_else(|| FiguresError::Raised("NoMethodError: undefined method 'base_amount' for nil".into()))?;
                let fee = (&t.amount - &deposit.amount)?;
                let fee = if fee.is_positive() { fee } else { Dec::zero() };
                let destination = t.to_account.map(super::walk::location).unwrap_or_default();
                if destination == here { add(held, venue, t.base.as_str(), &fee.neg())?; }
                else { add(held, venue, t.base.as_str(), &t.amount.neg())?; add(held, &destination, (t.to_base.as_ref().unwrap_or(&t.base)).as_str(), &(&t.amount - &fee)?)?; }
            }
        }
        Kind::Adjustment => add(held, venue, t.base.as_str(), &t.amount)?,
        Kind::ReturnOfCapital | Kind::Unsupported => {}
    }
    // `consume_fee`: a fee not in the base leaves its own currency; in the base only on a settlement leg of cash.
    // D-TRACKER-HISTORY-SELL-FEE: and a coin's own fee on its sale, on top, as the ledger takes it (`quantity_moves`).
    if let (Some(fc), Some(fee)) = (t.fee_currency.as_ref().map(Label::as_str).filter(|c| !c.trim().is_empty()), &t.fee_amount) {
        let out_leg = matches!(t.kind, Kind::Sell | Kind::SwapOut);
        let cash_leg = out_leg && t.quote.as_ref().map(Label::as_str).is_none_or(|q| q.trim().is_empty()) && t.base.is_cash();
        if fee.is_positive() && (fc != t.base.as_str() || cash_leg || (out_leg && !t.base.is_cash())) { add(held, venue, fc, &fee.neg())?; }
    }
    // `apply_quote`.
    if let (Some(quote), Some(qa)) = (t.quote.as_ref().map(Label::as_str).filter(|q| !q.trim().is_empty()), &t.quote_amount) {
        match t.kind { Kind::Buy => add(held, venue, quote, &qa.neg())?, Kind::Sell | Kind::ReturnOfCapital => add(held, venue, quote, qa)?, _ => {} }
    }
    Ok(())
}

/// `store`: both tables and the version they were swept from, in one transaction; then the price generation.
pub fn store(c: &crate::engine::model::FencedTransaction<'_>, cipher: &Cipher, user_id: i64, swept: &Swept, last: NaiveDate, version: &str, now: chrono::DateTime<chrono::Utc>) -> Result<(), FiguresError> {
    for (date, day) in &swept.whole { crate::figures::budget::charge(1, 0)?; upsert_whole(c, user_id, *date, day)?; }
    let mut accounts: HashMap<i64, crate::identity::AccountRow> = HashMap::new();
    let mut place = |account: i64| -> Result<crate::identity::AccountRow, FiguresError> {
        Ok(match accounts.get(&account) { Some(a) => *a, None => { let a = super::snapshot::placed(c, user_id, account, now)?; accounts.insert(account, a); a } })
    };
    let mut gone: std::collections::HashSet<i64> = crate::identity::duplicate_ids(c, user_id)?.into_iter().collect();
    for (account, _, _) in &swept.venue { gone.insert(place(*account)?.id); }
    // Rewritten, not merged: a day an account no longer has must not stay behind. Kept: a day `record!` observed (its origin
    // key) of an account this sweep does not rewrite and no duplicate, e.g. one with no counted rows. A day of such an account
    // with no origin key is a sweep's rebuild from rows that no longer count, and goes. Today is `record!`'s.
    let held: Vec<(i64, String)> = c.prepare("SELECT account_id, date FROM exchange_account_snapshots WHERE user_id = ?1 AND date <= ?2")?
        .query_map(rusqlite::params![user_id, last.to_string()], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    for (account, date) in held {
        let kept = !gone.contains(&account) && match (crate::identity::AccountRow::by_id(c, account)?, date.parse::<NaiveDate>()) {
            (Some(a), Ok(d)) => crate::app_config::exists(c, &super::snapshot::origin_key(user_id, Some(&a), d)).map_err(FiguresError::Data)?,
            _ => false,
        };
        if !kept { c.execute("DELETE FROM exchange_account_snapshots WHERE account_id = ?1 AND date = ?2", rusqlite::params![account, date])?; }
    }
    let mut s = c.prepare_cached(
        "INSERT INTO exchange_account_snapshots (user_id, exchange_id, date, value_usd, invested_usd, held_value_usd, held_cost_usd, partial, created_at, updated_at, account_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, STRFTIME('%Y-%m-%d %H:%M:%f', 'NOW'), STRFTIME('%Y-%m-%d %H:%M:%f', 'NOW'), ?9) ON CONFLICT DO NOTHING")?;
    for (account, date, day) in &swept.venue {
        crate::figures::budget::charge(1, 0)?;
        let a = place(*account)?;
        // The stored figures are now the sweep's, not the recorder's observation.
        crate::app_config::delete(c, &super::snapshot::origin_key(user_id, Some(&a), *date)).map_err(FiguresError::Data)?;
        let col = |d: &Option<Dec>| d.as_ref().map(super::snapshot::column).transpose();
        s.execute(rusqlite::params![a.user_id, a.exchange_id, date.to_string(), super::snapshot::column(&day.value)?, super::snapshot::column(&day.invested)?,
                                    col(&day.held_value)?, col(&day.held_cost)?, day.partial, a.id])?;
    }
    // The record under the account each row was written for: a first sweep's stand-in (minus the exchange id) is the
    // account `placed` made.
    let mut venues = super::unpriced::ByVenue::new();
    for (account, symbols) in &swept.unpriced { venues.entry(place(*account)?.id).or_default().extend(symbols.iter().cloned()); }
    let record = super::unpriced::Record { venues };
    super::unpriced::store(c, user_id, &record, now)?;
    crate::app_config::set(c, cipher, &history_key(user_id), version, now).map_err(FiguresError::Data)?;
    mark_calculated(c, cipher, user_id, now)?;
    crate::app_config::set(c, cipher, &price_key(user_id), &generation(c)?.to_string(), now).map_err(FiguresError::Data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::EncryptionKeys;
    use crate::figures::{at::At, budget};

    fn day(s: &str) -> NaiveDate { NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap() }

    /// Alpaca listing BTC as the coin, the catalogue also holding a BTC security, and a ledger from 1 September.
    fn install() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE exchanges (id INTEGER PRIMARY KEY, type TEXT); INSERT INTO exchanges VALUES (1, 'Exchanges::Alpaca');
            CREATE TABLE assets (id INTEGER PRIMARY KEY, external_id TEXT, category TEXT, symbol TEXT, market_cap_rank INTEGER);
            INSERT INTO assets VALUES (1, 'bitcoin', 'Cryptocurrency', 'BTC', 1), (2, 'BTC.US', 'Stock', 'BTC', NULL);
            CREATE TABLE tickers (id INTEGER PRIMARY KEY, exchange_id INTEGER, base TEXT, base_asset_id INTEGER); INSERT INTO tickers VALUES (1, 1, 'BTC', 1);
            CREATE TABLE api_keys (id INTEGER PRIMARY KEY, user_id INTEGER, exchange_id INTEGER); INSERT INTO api_keys VALUES (1, 1, 1);
            CREATE TABLE historical_prices (id INTEGER PRIMARY KEY, asset TEXT, currency TEXT, date TEXT, price NUMERIC);
            CREATE TABLE account_transactions (id INTEGER PRIMARY KEY, user_id INTEGER, exchange_id INTEGER, transacted_at TEXT, updated_at TEXT, base_currency TEXT, base_asset_id INTEGER);
            INSERT INTO account_transactions VALUES (1, 1, 1, '2026-09-01 14:00:00', '2026-09-01 15:00:00', 'USD', NULL);
            CREATE TABLE portfolio_snapshots (id INTEGER PRIMARY KEY, user_id INTEGER, date TEXT, held_cost_usd NUMERIC, partial BOOLEAN);
            CREATE TABLE exchange_account_snapshots (id INTEGER PRIMARY KEY, user_id INTEGER, exchange_id INTEGER, date TEXT, held_cost_usd NUMERIC, partial BOOLEAN, account_id INTEGER);
            CREATE TABLE app_configs (id INTEGER PRIMARY KEY, key TEXT UNIQUE, value TEXT, created_at TEXT, updated_at TEXT);").unwrap();
        c
    }

    fn bought(symbol: &str) -> Stored {
        Stored { id: 1, exchange_id: 1, venue: "alpaca".into(), kind: Kind::Buy, base: symbol.into(), amount: Dec::one(), quote: Some("USD".into()), quote_amount: Some(Dec::one()),
                 fee_currency: None, fee_amount: None, tx_id: None, group: None, at: At::from_sql("2026-09-02 14:30:00").unwrap(), per_share: None, stated: None, linked_to: None,
                 to_venue: None, to_exchange_id: None, base_asset: None, cfee: Default::default(), bot_order: None, account: 1, to_account: None, to_base: None }
    }

    /// A coin a broker's rows named still takes the dated cut where its symbol changed coin (Terra's LUNA).
    #[test]
    fn a_named_coin_is_still_cut_where_its_symbol_changed_coin() {
        let c = install();
        c.execute_batch("INSERT INTO assets VALUES (3, 'terra-luna', 'Cryptocurrency', 'LUNA', NULL), (4, 'terra-luna-2', 'Cryptocurrency', 'LUNA', 300);
                         INSERT INTO account_transactions VALUES (2, 1, 1, '2022-05-20 12:00:00', '2022-05-20 12:00:00', 'LUNA', 3);").unwrap();
        let mut luna = bought("LUNA");
        luna.at = At::from_sql("2022-05-20 12:00:00").unwrap();
        let planned = plan(&c, 1, &[luna], day("2022-05-20"), day("2022-06-02")).unwrap();
        let ranges: Vec<(String, NaiveDate, NaiveDate)> = planned.fetches.iter().filter_map(|f| match f { Close::Range(f) => Some((f.coin.clone(), f.from, f.to)), _ => None }).collect();
        assert_eq!(ranges, [("terra-luna".to_string(), day("2022-05-20"), day("2022-05-27")), ("terra-luna-2".to_string(), day("2022-05-28"), day("2022-06-02"))]);
    }

    /// PortfolioSnapshot::BackfillJob#identity_of under a name Alpaca can list twice (its BTC security beside BTC/USD):
    /// the asset the venue's rows recorded decides, else what the venue lists, else the catalogue; a name the rows
    /// recorded as both is not guessed at and stays unpriced. A coin is never valued at the security's stored closes.
    #[test]
    fn a_coin_is_not_valued_at_a_security_s_stored_closes() {
        let c = install();
        c.execute("INSERT INTO historical_prices (asset, currency, date, price) VALUES ('stock:BTC', 'USD', '2026-09-30', 41.5)", []).unwrap();
        let instrument = |c: &Connection| plan(c, 1, &[bought("BTC")], day("2026-09-02"), day("2026-09-30")).map(|p| p.instruments.into_iter().find(|i| i.symbol == "BTC"));
        // Nothing recorded: the venue lists only the coin.
        let coin = instrument(&c).unwrap().unwrap();
        assert_eq!((coin.key.as_str(), coin.stock, coin.coin.clone()), ("BTC", false, Some(Some("bitcoin".to_string()))));
        // The rows recorded the coin, beside a venue listing both.
        c.execute_batch("INSERT INTO tickers VALUES (2, 1, 'BTC', 2); INSERT INTO account_transactions VALUES (2, 1, 1, '2026-09-02 14:30:00', '2026-09-02 15:00:00', 'BTC', 1);").unwrap();
        let coin = instrument(&c).unwrap().unwrap();
        assert_eq!((coin.key.as_str(), coin.stock), ("BTC", false));
        assert!(!prices_by_day(&c, &Plan { instruments: vec![coin], ..Plan::default() }, day("2026-09-30")).unwrap()["BTC"].contains_key(&day("2026-09-30")),
                "never the security's 41.5");
        // The rows recorded the security alone: a stock, which this build refuses while the venue's first BTC ticker is the coin's.
        c.execute("UPDATE account_transactions SET base_asset_id = 2 WHERE id = 2", []).unwrap();
        assert!(matches!(instrument(&c), Err(FiguresError::NotComputed(ref m)) if m == "the tracker walk is not ported for a stock whose ticker on Alpaca is a coin's"));
        // The rows recorded both: no instrument, so its days are unpriced.
        c.execute("INSERT INTO account_transactions VALUES (3, 1, 1, '2026-09-03 14:30:00', '2026-09-03 15:00:00', 'BTC', 1)", []).unwrap();
        assert!(instrument(&c).unwrap().is_none());
        let planned = plan(&c, 1, &[bought("BTC")], day("2026-09-02"), day("2026-09-30")).unwrap();
        let swept = sweep(&planned, &prices_by_day(&c, &planned, day("2026-09-03")).unwrap(), &[bought("BTC")], &[], day("2026-09-02"), day("2026-09-03"), &super::super::fx::FxTable::default()).unwrap();
        assert!(swept.whole.iter().all(|(_, d)| d.partial && d.held_value.as_ref().is_some_and(Dec::is_zero)), "unpriced, not valued at either close");
        assert_eq!(swept.unpriced, super::super::unpriced::ByVenue::from([(1, ["BTC".to_string()].into())]), "and recorded as unpriced on its venue");
    }

    /// A venue whose candles are another unit's on some days (Binance's BCD before 2018-09-06, its PHB after the swap) is
    /// never asked for that coin's history, though it touched it; the other venues still are.
    #[test]
    fn a_venue_whose_candles_are_other_units_is_not_asked() {
        let c = install();
        c.execute_batch("INSERT INTO exchanges VALUES (2, 'Exchanges::Kraken'), (3, 'Exchanges::Binance');
                         INSERT INTO assets VALUES (20, 'bitcoin-diamond', NULL, 'BCD', NULL), (21, 'red-pulse', NULL, 'PHB', NULL);
                         INSERT INTO tickers VALUES (5, 3, 'BCD', 20), (6, 3, 'PHB', 21);").unwrap();
        let venues = |rows: &[Stored]| -> Vec<Vec<i64>> {
            plan(&c, 1, rows, day("2018-01-01"), day("2021-06-02")).unwrap().fetches.iter()
                .filter_map(|f| match f { Close::Venue(v) => Some(v.sources.iter().map(|(id, _)| *id).collect()), _ => None }).collect()
        };
        let bcd = [leg(2, "kraken", Kind::Deposit, "coin:bitcoin-diamond", "1", "2018-01-01 10:00:00"), leg(3, "binance", Kind::Deposit, "coin:bitcoin-diamond", "1", "2021-06-01 10:00:00")];
        assert_eq!(venues(&bcd), [vec![2]]);
        assert!(venues(&bcd[1..]).is_empty(), "no venue left to ask");
        assert!(venues(&[leg(3, "binance", Kind::Deposit, "coin:red-pulse", "1", "2021-06-01 10:00:00")]).is_empty());
    }

    /// PLAN-venue-prices S3: a coin's venue history is asked of every venue that touched it, in first-touch order, with each
    /// venue's key, over its coin as its one asset; a coin id two assets carry gets no venue history.
    #[test]
    fn a_coins_venue_history_asks_its_venues_in_first_touch_order() {
        let c = install();
        c.execute_batch("INSERT INTO exchanges VALUES (2, 'Exchanges::Kraken');").unwrap();
        let rows = [leg(2, "kraken", Kind::Deposit, "BTC", "1", "2026-09-01 10:00:00"), bought("BTC")];
        let planned = plan(&c, 1, &rows, day("2026-09-01"), day("2026-09-03")).unwrap();
        let venue: Vec<&VenueHistory> = planned.fetches.iter().filter_map(|f| match f { Close::Venue(v) => Some(v), _ => None }).collect();
        assert_eq!(venue.len(), 1);
        assert_eq!((venue[0].key.as_str(), venue[0].sources.clone()), ("BTC", vec![(2, None), (1, Some(1))]));
        assert_eq!(venue[0].segments.iter().map(|s| (s.asset, s.from, s.to)).collect::<Vec<_>>(), vec![(1, day("2026-09-01"), day("2026-09-03"))]);
        c.execute("INSERT INTO assets VALUES (9, 'bitcoin', 'Cryptocurrency', 'WBTC', NULL)", []).unwrap();
        let planned = plan(&c, 1, &rows, day("2026-09-01"), day("2026-09-03")).unwrap();
        assert!(!planned.fetches.iter().any(|f| matches!(f, Close::Venue(_))), "a coin id two assets carry is not guessed at");
    }

    /// PLAN-venue-prices S1: the sweep records, per venue, each holding it found no price for: a coin with no close, cash
    /// with no ECB rate, each by its account; a priced coin is not recorded.
    #[test]
    fn the_sweep_records_what_it_could_not_price_by_venue() {
        let c = install();
        c.execute("INSERT INTO historical_prices (asset, currency, date, price) VALUES ('BTC', 'USD', '2026-09-02', 60000)", []).unwrap();
        let rows = [bought("BTC"), leg(2, "alpaca", Kind::Deposit, "EUR", "100", "2026-09-02 10:00:00"), leg(3, "binance", Kind::Deposit, "DOGE", "5", "2026-09-02 10:00:00")];
        let planned = plan(&c, 1, &rows, day("2026-09-02"), day("2026-09-02")).unwrap();
        let prices = prices_by_day(&c, &planned, day("2026-09-02")).unwrap();
        let swept = sweep(&planned, &prices, &rows, &[], day("2026-09-02"), day("2026-09-02"), &super::super::fx::FxTable::default()).unwrap();
        assert_eq!(swept.unpriced, super::super::unpriced::ByVenue::from([(1, ["EUR".to_string()].into()), (2, ["DOGE".to_string()].into())]), "by account");
    }

    /// Calculation 9: an unknown cost (an incomplete term, with or without an opening) and a quantity below zero (history
    /// the venue never gave) leave the day whole; a crypto account has both for good, so neither may mark it partial.
    #[test]
    fn an_unknown_cost_or_a_quantity_below_zero_leaves_the_day_whole() {
        let term = |opens: Option<&str>| super::super::walk::Term { at: At::from_sql("2026-09-02 10:00:00").unwrap(), amount: Dec::zero(), complete: false,
                                                                    opens: opens.map(|s| (s.to_string(), Dec::one())), exchange: "1".into(), received: false };
        let rows = [leg(1, "alpaca", Kind::Withdrawal, "BTC", "1", "2026-09-02 10:00:00")];
        let swept = sweep(&Plan::default(), &Prices::new(), &rows, &[term(None), term(Some("USDT"))], day("2026-09-02"), day("2026-09-02"), &super::super::fx::FxTable::default()).unwrap();
        assert!(!swept.whole.is_empty() && swept.whole.iter().all(|(_, d)| !d.partial) && swept.venue.iter().all(|(_, _, d)| !d.partial));
        assert!(swept.unpriced.is_empty());
    }

    /// D-TAX-CFEE-MATCHED-FILL: a fee booked Monday for a Saturday buy leaves Saturday's and Sunday's closing quantities as
    /// they were (nothing moves across days); Monday's is the buy less the fee.
    #[test]
    fn a_weekend_booked_fee_leaves_the_weekend_as_it_was() {
        let raw = serde_json::json!({ "activity_type": "CFEE", "created_at": "2026-09-05T15:00:04Z", "symbol": "BTCUSD", "price": "1" });
        let fee = Stored { cfee: super::super::rows::Cfee { fee: true, charged: super::super::rows::charged(&raw), price: Some(Dec::one()), symbol: Some("BTCUSD".into()),
                                                            raw_price: super::super::rows::raw_price("BTC", &raw), ..Default::default() },
                           ..leg(2, "alpaca", Kind::Fee, "BTC", "0.25", "2026-09-07 00:00:00") };
        let buy = Stored { cfee: super::super::rows::Cfee { price: Some(Dec::one()), symbol: Some("BTC/USD".into()), ..Default::default() }, at: At::from_sql("2026-09-05 15:00:00").unwrap(), ..bought("BTC") };
        let mut rows = vec![buy, fee];
        super::super::rows::place_cfees(&mut rows).unwrap();
        assert_eq!((rows[1].cfee.fill, rows[1].date()), (Some(1), day("2026-09-07")));
        let plan = Plan { keys: HashMap::from([(("alpaca".to_string(), "BTC".to_string()), Some("BTC".to_string()))]), ..Plan::default() };
        let prices: Prices = HashMap::from([("BTC".to_string(), (5..=7).map(|n| (day(&format!("2026-09-0{n}")), Dec::one())).collect())]);
        let swept = sweep(&plan, &prices, &rows, &[], day("2026-09-05"), day("2026-09-07"), &super::super::fx::FxTable::default()).unwrap();
        assert_eq!(swept.whole.iter().map(|(_, d)| d.held_value.as_ref().unwrap().to_s_f()).collect::<Vec<_>>(), ["1.0", "1.0", "0.75"]);
    }

    /// §6 test 7 (#710 slice 5): an Alpaca account 2's stock is priced through the stock path (`stock:<symbol>`) as account
    /// 1's is, and its negative cash is owed to the broker (`LENDS_CASH`), not cash that was there.
    #[test]
    fn an_alpaca_account_2s_stock_is_priced_as_alpaca_prices_it() {
        let plan = Plan { keys: HashMap::from([(("alpaca".to_string(), "AAPL".to_string()), Some("stock:AAPL".to_string()))]), ..Plan::default() };
        let prices: Prices = HashMap::from([("stock:AAPL".to_string(), BTreeMap::from([(day("2026-09-02"), Dec::strict("150").unwrap())]))]);
        for account in [1, 2] {
            let buy = Stored { account, quote: Some("USD".into()), quote_amount: Some(Dec::strict("100").unwrap()), ..leg(1, "alpaca", Kind::Buy, "AAPL", "1", "2026-09-02 10:00:00") };
            let swept = sweep(&plan, &prices, &[buy], &[], day("2026-09-02"), day("2026-09-02"), &super::super::fx::FxTable::default()).unwrap();
            let (id, _, d) = &swept.venue[0];
            assert_eq!((*id, d.held_value.as_ref().unwrap().to_s_f(), d.value.to_s_f()), (account, "150.0".to_string(), "50.0".to_string()), "account {account}");
        }
    }

    /// Every day from the first transaction to yesterday, in both tables, a swept row each: the history a sweep writes.
    fn swept(c: &Connection) -> crate::crypto::Cipher {
        let cipher = crate::crypto::Cipher::new(&EncryptionKeys::resolve(&|_| None, "backfill-tests").unwrap());
        crate::app_config::set(c, &cipher, &history_key(1), &history_version(c, 1).unwrap(), "2026-09-23T03:00:00Z".parse().unwrap()).unwrap();
        mark_calculated(c, &cipher, 1, "2026-09-23T03:00:00Z".parse().unwrap()).unwrap();
        let mut d = day("2026-09-01");
        while d <= day("2026-10-01") {
            c.execute("INSERT INTO portfolio_snapshots (user_id, date, held_cost_usd, partial) VALUES (1, ?1, 400, 0)", [d.to_string()]).unwrap();
            c.execute("INSERT INTO exchange_account_snapshots (user_id, exchange_id, date, held_cost_usd, partial, account_id) VALUES (1, 1, ?1, 400, 0, -1)", [d.to_string()]).unwrap();
            d = d.succ_opt().unwrap();
        }
        cipher
    }

    /// A day of the sweep's window missing from either table wants a sweep, though nothing else moved: a week offline
    /// with no transactions; a venue's row missing beside the whole account's; a venue's history starting late; a venue
    /// day never swept; a partial day once prices have moved. A row before the first transaction, which no sweep reaches,
    /// never does, unswept or partial.
    #[test]
    fn a_missing_day_in_either_table_wants_a_sweep() {
        let today = day("2026-10-01");
        let c = install();
        let cipher = swept(&c);
        assert!(!wanted(&c, &cipher, 1, today).unwrap(), "every day stored, nothing moved");
        // Unswept and partial before the first transaction, the prices' generation never stamped: still nothing a sweep can reach.
        c.execute("INSERT INTO portfolio_snapshots (user_id, date, held_cost_usd, partial) VALUES (1, '2026-08-20', NULL, 1)", []).unwrap();
        c.execute("INSERT INTO exchange_account_snapshots (user_id, exchange_id, date, held_cost_usd, partial, account_id) VALUES (1, 1, '2026-08-25', 400, 0, -1)", []).unwrap();
        assert!(!wanted(&c, &cipher, 1, today).unwrap(), "rows before the first transaction");
        // A history another calculation swept (a 2.x install's, or this build's before D-TRACKER-COIN-QUOTE) is swept again.
        c.execute("DELETE FROM app_configs WHERE key = ?1", [calculation_key(1)]).unwrap();
        assert!(wanted(&c, &cipher, 1, today).unwrap(), "no calculation stamp");
        crate::app_config::set(&c, &cipher, &calculation_key(1), "1", "2026-09-23T03:00:00Z".parse().unwrap()).unwrap();
        assert!(wanted(&c, &cipher, 1, today).unwrap(), "an older calculation");
        // #1061: a history swept before a security's corporate action stopped restating a coin's lots is swept again.
        crate::app_config::set(&c, &cipher, &calculation_key(1), "4", "2026-09-23T03:00:00Z".parse().unwrap()).unwrap();
        assert!(wanted(&c, &cipher, 1, today).unwrap(), "the calculation before #1061");
        // D-TAX-CFEE-MATCHED-FILL: a history swept before a timed CFEE stood after its fill is swept again, once.
        crate::app_config::set(&c, &cipher, &calculation_key(1), "5", "2026-09-23T03:00:00Z".parse().unwrap()).unwrap();
        assert!(wanted(&c, &cipher, 1, today).unwrap(), "the calculation before D-TAX-CFEE-MATCHED-FILL");
        mark_calculated(&c, &cipher, 1, "2026-09-23T03:00:00Z".parse().unwrap()).unwrap();
        assert!(!wanted(&c, &cipher, 1, today).unwrap(), "this calculation's");
        // Plan r10 §1.7 loading gate: a current history is drawn; owed none (never swept under a calculation), drawn.
        assert_eq!(gate(&c, &cipher, 1).unwrap(), None);
        // Delisted coins (plan r10 §1.7): labels that resolve otherwise than the history's (a listing rebound) sweep it again.
        let at: chrono::DateTime<chrono::Utc> = "2026-09-24T03:00:00Z".parse().unwrap();
        let labels = crate::tracker::labels::Labels { coins: vec![("BTG".into(), "bitcoin-gold".into())], ..Default::default() };
        assert!(!note_identity(&c, 1, &labels, at).unwrap(), "the first fingerprint");
        assert!(!wanted(&c, &cipher, 1, today).unwrap(), "the first fingerprint clears nothing");
        assert!(!note_identity(&c, 1, &labels, at).unwrap(), "unchanged");
        let rebound = crate::tracker::labels::Labels { coins: vec![("BTG".into(), "openverse-network".into())], ..Default::default() };
        assert!(note_identity(&c, 1, &rebound, at).unwrap());
        assert!(wanted(&c, &cipher, 1, today).unwrap(), "the identities changed");
        // The chart waits for the recalculation; after GATE_ATTEMPTS sweeps that did not finish, it draws the stored days, stale.
        assert_eq!(gate(&c, &cipher, 1).unwrap(), Some(true));
        for _ in 0..GATE_ATTEMPTS { count_attempt(&c, &cipher, 1, at).unwrap(); }
        assert_eq!(gate(&c, &cipher, 1).unwrap(), Some(false), "the sweeps keep failing");
        mark_calculated(&c, &cipher, 1, at).unwrap();
        assert!(!wanted(&c, &cipher, 1, today).unwrap());
        assert_eq!(gate(&c, &cipher, 1).unwrap(), None, "swept: the gate ends");
        // An upgrade's older calculation is owed a sweep too.
        crate::app_config::set(&c, &cipher, &calculation_key(1), "6", at).unwrap();
        assert_eq!(gate(&c, &cipher, 1).unwrap(), Some(true));
        mark_calculated(&c, &cipher, 1, at).unwrap();
        for (why, change) in [("a week offline", "DELETE FROM portfolio_snapshots WHERE date BETWEEN '2026-09-23' AND '2026-09-30'"),
                              ("a venue's row missing", "DELETE FROM exchange_account_snapshots WHERE date = '2026-09-15'"),
                              ("a venue's history starting late", "DELETE FROM exchange_account_snapshots WHERE date BETWEEN '2026-09-01' AND '2026-09-03'"),
                              ("a venue day never swept", "UPDATE exchange_account_snapshots SET held_cost_usd = NULL WHERE date = '2026-09-10'"),
                              ("a partial day in the window, with prices since", "UPDATE portfolio_snapshots SET partial = 1 WHERE date = '2026-09-10'")] {
            let c = install();
            let cipher = swept(&c);
            c.execute(change, []).unwrap();
            assert!(wanted(&c, &cipher, 1, today).unwrap(), "{why}");
        }
    }

    fn leg(id: i64, venue: &str, kind: Kind, base: &str, amount: &str, at: &str) -> Stored {
        Stored { id, venue: venue.into(), kind, base: base.into(), amount: Dec::strict(amount).unwrap(), quote: None, quote_amount: None,
                 at: At::from_sql(at).unwrap(), account: if venue == "alpaca" { 1 } else { 2 }, ..bought("BTC") }
    }

    /// D-TRACKER-HISTORY-SELL-FEE: a coin's own fee on its sale leaves on top, as the ledger takes it; a cash sale with a quote
    /// keeps 2.x's reading (the fee inside).
    #[test]
    fn a_coin_sale_s_own_fee_leaves_the_history() {
        let fee = |r: Stored, c: &str, a: &str| Stored { fee_currency: Some(c.into()), fee_amount: Some(Dec::strict(a).unwrap()), ..r };
        let quoted = |r: Stored, c: &str, a: &str| Stored { quote: Some(c.into()), quote_amount: Some(Dec::strict(a).unwrap()), ..r };
        let rows = [leg(1, "binance", Kind::Deposit, "BTC", "1", "2026-09-01 10:00:00"),
                    fee(quoted(leg(2, "binance", Kind::Sell, "BTC", "0.5", "2026-09-02 10:00:00"), "USDT", "15000"), "BTC", "0.01")];
        let h = held(&rows).unwrap();
        assert_eq!((h["2"]["BTC"].to_s_f(), h["2"]["USDT"].to_s_f()), ("0.49".to_string(), "15000.0".to_string()), "2.x: 0.5");
        let rows = [leg(1, "binance", Kind::Deposit, "USDT", "100", "2026-09-01 10:00:00"),
                    fee(quoted(leg(2, "binance", Kind::Sell, "USDT", "50", "2026-09-02 10:00:00"), "USD", "50"), "USDT", "1")];
        assert_eq!(held(&rows).unwrap()["2"]["USDT"].to_s_f(), "50.0");
    }

    /// D-TRACKER-COIN-QUOTE: USDT sold for BTC in one row, a 10 USDT fee on top, on a venue that lends no cash: read as its
    /// legs, the history takes the fee in its holdings and reads the 10 USDT short as cash that was there (V8e).
    #[test]
    fn a_cash_sale_for_a_coin_takes_its_fee_in_the_history_s_holdings_and_shortfall() {
        let sale = Stored { quote: Some("BTC".into()), quote_amount: Some(Dec::one()), fee_currency: Some("USDT".into()), fee_amount: Some(Dec::strict("10").unwrap()),
                            ..leg(2, "binance", Kind::Sell, "USDT", "50000", "2026-09-01 11:00:00") };
        let rows = vec![leg(1, "binance", Kind::Deposit, "USDT", "50000", "2026-09-01 10:00:00"), sale, leg(3, "binance", Kind::Deposit, "USDT", "10", "2026-09-02 10:00:00")];
        let legs = super::super::rows::split_coin_quoted_trades(rows, true).unwrap();
        let swept = sweep(&Plan::default(), &Prices::new(), &legs, &[], day("2026-09-01"), day("2026-09-02"), &super::super::fx::FxTable::default()).unwrap();
        let cash: Vec<String> = swept.whole.iter().map(|(_, d)| (&d.value - d.held_value.as_ref().unwrap()).unwrap().to_s_f()).collect();
        assert_eq!(cash, ["0.0", "10.0"], "the shortfall is cash that was there; then 10 arrive");
        assert_eq!(held(&legs).unwrap()["2"]["BTC"].to_s_f(), "1.0");
    }

    /// Planning many distinct symbols is linear work, each row and instrument a step: refused under an allowance it
    /// exceeds.
    #[test]
    fn many_symbols_plan_in_linear_work_within_the_allowance() {
        let c = install();
        let rows: Vec<Stored> = (0..3000).map(|i| Stored { id: i, base: format!("S{i}").into(), ..bought("BTC") }).collect();
        let (out, used) = budget::scope(budget::FIGURE, || plan(&c, 1, &rows, day("2026-09-02"), day("2026-09-30")));
        assert_eq!(out.unwrap().instruments.len(), 3000);
        assert!(used.steps >= 6_000 && used.steps < 1_000_000, "{} steps", used.steps);
        let (out, _) = budget::scope(budget::Limits { steps: 1_000, held: budget::FIGURE.held }, || plan(&c, 1, &rows, day("2026-09-02"), day("2026-09-30")));
        assert!(matches!(out, Err(FiguresError::NotComputed(ref m)) if m == crate::figures::OVER_BUDGET));
    }

    /// The closes are held only for the days that have one (a close carried at most CARRY_LIMIT days), and every day
    /// walked is a step: instruments × days with no closes hold nothing, and are refused under a limit they exceed.
    #[test]
    fn the_closes_by_day_hold_only_prices_and_every_day_walked_is_charged() {
        let c = install();
        c.execute("INSERT INTO historical_prices (asset, currency, date, price) VALUES ('stock:AAPL', 'USD', '2026-09-01', 228.5)", []).unwrap();
        let instrument = |n: usize| { let symbol = if n == 0 { "AAPL".to_string() } else { format!("S{n}") }; Instrument { key: format!("stock:{symbol}"), symbol, stock: true, from: day("2016-10-01"), venue: Venue { id: 1, name_id: "alpaca".into(), stock: true }, coin: None, sources: vec![] } };
        let plan = Plan { instruments: (0..500).map(instrument).collect(), ..Plan::default() };
        let (by_day, used) = budget::scope(budget::FIGURE, || prices_by_day(&c, &plan, day("2026-09-30")));
        let by_day = by_day.unwrap();
        assert_eq!(by_day.values().map(BTreeMap::len).sum::<usize>(), 1 + CARRY_LIMIT, "AAPL's close and the days it is carried");
        assert!(used.steps >= 500 * 3_652, "{} steps", used.steps);
        let (out, _) = budget::scope(budget::Limits { steps: 1_000_000, held: budget::FIGURE.held }, || prices_by_day(&c, &plan, day("2026-09-30")));
        assert!(matches!(out, Err(FiguresError::NotComputed(ref m)) if m == crate::figures::OVER_BUDGET));
    }

    /// The sweep of 100,000 symbols finds each balance through an index, every add and every balance a day reads a
    /// step: bounded, and refused under an allowance it exceeds.
    #[test]
    fn many_symbols_sweep_in_linear_work_within_the_allowance() {
        let rows: Vec<Stored> = (0..100_000).map(|i| Stored { id: i, base: format!("S{i}").into(), ..bought("BTC") }).collect();
        let sweep_in = |limits| budget::scope(limits, || sweep(&Plan::default(), &Prices::new(), &rows, &[], day("2026-09-02"), day("2026-09-03"), &super::super::fx::FxTable::default()));
        let (out, used) = sweep_in(budget::FIGURE);
        assert_eq!(out.unwrap().whole.len(), 2);
        assert!(used.steps >= 400_000 && used.steps < budget::FIGURE.steps / 10, "{} steps", used.steps);
        assert!(matches!(sweep_in(budget::Limits { steps: 50_000, held: budget::FIGURE.held }).0, Err(FiguresError::NotComputed(ref m)) if m == crate::figures::OVER_BUDGET));
    }

    /// A symbol first traded today, swept to yesterday, with a close already stored: its window is empty (2.x selects
    /// no prices from a reversed range), so the sweep runs and values nothing of it, and nothing panics.
    #[test]
    fn a_symbol_first_traded_today_has_no_prices_in_the_sweep() {
        let c = install();
        c.execute_batch("INSERT INTO assets VALUES (3, 'AAPL.US', 'Stock', 'AAPL', NULL); INSERT INTO tickers VALUES (2, 1, 'AAPL', 3);
                         INSERT INTO historical_prices (asset, currency, date, price) VALUES ('stock:AAPL', 'USD', '2026-09-30', 228.5);").unwrap();
        let deposit = Stored { kind: Kind::Deposit, base: "USD".into(), amount: Dec::from_i64(1000), quote: None, quote_amount: None,
                               at: At::from_sql("2026-09-01 14:00:00").unwrap(), ..bought("USD") };
        let today = Stored { id: 2, at: At::from_sql("2026-10-01 14:30:00").unwrap(), ..bought("AAPL") };
        let rows = [deposit, today];
        let (first, last) = (day("2026-09-01"), day("2026-09-30"));
        let plan = plan(&c, 1, &rows, first, last).unwrap();
        assert!(plan.instruments.iter().any(|i| i.key == "stock:AAPL" && i.from == day("2026-10-01")));
        assert!(prices_by_day(&c, &plan, last).unwrap()["stock:AAPL"].is_empty(), "no AAPL price on any swept day");
        let swept = sweep(&plan, &prices_by_day(&c, &plan, last).unwrap(), &rows, &[], first, last, &super::super::fx::FxTable::default()).unwrap();
        assert_eq!(swept.whole.len(), 30);
    }

    /// The start wakes the sweep of each user whose chart would wait for a recalculation, and only those: an upgrade's
    /// older calculation, or a history whose coin identities changed; not a current one, one never swept, or one whose
    /// sweeps keep failing. One user's unreadable stamp leaves the others' wakes.
    #[test]
    fn the_start_wakes_the_sweep_of_each_user_whose_chart_waits_for_a_recalculation() {
        let c = install();
        let cipher = crate::crypto::Cipher::new(&EncryptionKeys::resolve(&|_| None, "backfill-tests").unwrap());
        let at: chrono::DateTime<chrono::Utc> = "2026-12-02T23:51:00Z".parse().unwrap();
        c.execute_batch("CREATE TABLE users (id INTEGER PRIMARY KEY); INSERT INTO users VALUES (0), (1), (2), (3), (4), (5), (6), (7);").unwrap();
        // 0: never a user scope, whatever is stored for it.
        crate::app_config::set(&c, &cipher, &calculation_key(0), "8", at).unwrap();
        // 1: the calculation before this build's.
        crate::app_config::set(&c, &cipher, &calculation_key(1), "8", at).unwrap();
        // 2: current. 3: never swept.
        mark_calculated(&c, &cipher, 2, at).unwrap();
        // 4: the identities changed (`note_identity` cleared the stamp and opened the gate).
        crate::app_config::set_plain(&c, &attempt_key(4), "0", at).unwrap();
        // 5: an older calculation whose sweeps keep failing: drawn stale, not woken again at every start.
        crate::app_config::set(&c, &cipher, &calculation_key(5), "8", at).unwrap();
        crate::app_config::set_plain(&c, &attempt_key(5), &GATE_ATTEMPTS.to_string(), at).unwrap();
        // 6: a stamp another install's key wrote, which this one cannot read. 7: an older calculation after it.
        let other = crate::crypto::Cipher::new(&EncryptionKeys::resolve(&|_| None, "another-install").unwrap());
        crate::app_config::set(&c, &other, &calculation_key(6), "8", at).unwrap();
        crate::app_config::set(&c, &cipher, &calculation_key(7), "8", at).unwrap();
        let owed = owed_at_start(&c, &cipher).unwrap();
        assert_eq!(owed.users, [1, 4, 7]);
        assert_eq!(owed.unreadable.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [6]);
    }
}
