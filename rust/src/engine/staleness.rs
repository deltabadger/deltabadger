//! Reference data only a 2.x job refreshes. While the engine owns an install, 2.x is stopped
//! and its recurring jobs do not run, so each source the tick reads is trusted only within a bound of about two missed
//! refreshes of the job that refreshes it. Past it the engine refuses the bot's tick (tick.rs); `check` and the takeover
//! (eligibility::check_install_at) note it and admit the bot (D-UPGRADE-FRESHNESS-AT-TICK: only this engine's scheduler,
//! which starts after the claim, can refresh it). A source 2.x stamps nowhere is `Unknown`: noted at the door too.
//! After the takeover a source is as fresh as its job's last complete run here (jobs::state), never its column's newest
//! stamp, which a partial import of this engine may have moved; `check` reports every source (`report`).
use super::model::{self, Bot};
use super::EngineError;
use crate::codec::{format_time, parse_time};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension};

pub struct Source {
    pub name: &'static str,
    pub column: &'static str,
    pub refreshed_by: &'static str,
    pub max_age_secs: i64,
    /// The scheduler job that refreshes it: its record (`rust_job.<name>`) is the source's freshness after the takeover.
    pub job: &'static str,
    /// The column's newest stamp; `?1` is the exchange id when `per_exchange`.
    pub newest_sql: &'static str,
    pub per_exchange: bool,
    /// The `app_configs` row only a successful 2.x sync writes: without it the column measures nothing (Unknown).
    pub gate: Option<&'static str>,
}

/// About two missed refreshes: two of the refreshing job's periods, plus one hour for a late run. The hour covers the
/// widest late-run window of any job here: the stock jitter (up to 15 min), the stock retry chain (3 + 18 + 83 + 258 s),
/// the indices retry chain (3 x 15 min), and Solid Queue's 1 h concurrency lease. tests/staleness.rs pins every bound
/// against its job's schedule (jobs::reference::specs).
pub const fn bound_secs(period_hours: i64) -> i64 { (2 * period_hours + 1) * 3600 }

/// D-BROKER-BUNDLE-BOUND: a broker catalogue fed by the bundle or the public snapshot (jobs::reference::BOOTSTRAP,
/// REFRESH; its record's `catalogue` flag) is trusted for 30 days from its newest evidence: such an install refreshes
/// daily or with each release. Delistings in between are caught at order time.
pub const CATALOGUE_BOUND_SECS: i64 = 30 * 24 * 3600;

/// A source's newest complete refresh and the bound it is judged by.
type Clock = (DateTime<Utc>, i64);

/// The clock that expires later.
fn newest(a: Option<Clock>, b: Option<Clock>) -> Option<Clock> {
    match (a, b) {
        (Some(x), Some(y)) => Some(if x.0 + chrono::Duration::seconds(x.1) >= y.0 + chrono::Duration::seconds(y.1) { x } else { y }),
        (x, y) => x.or(y),
    }
}

/// The Alpaca crypto catalog: each pair's available and trading_enabled flags, its decimals and minimum sizes, which the tick
/// derives members, sizes, minimums and the cap's precision floor from. Its stamp is the newest `exchange_assets.updated_at`
/// among the Alpaca exchange's Cryptocurrency assets, NOT `tickers.updated_at`: Ticker::TechnicallyAnalyzable writes a
/// ticker's all-time high with `update!`, which moves `tickers.updated_at` without any sync.
/// `exchange_assets` rows are written by MarketData.import_tickers! alone (`ExchangeAsset.upsert_all`
/// with `updated_at: now`, which rewrites an unchanged row too), and for this exchange's crypto assets import_tickers! is
/// reached only from MarketData.sync_alpaca_crypto_listings_from_deltabadger! (:659), after its degraded-payload guard
/// (:647). Asset::SyncAlpacaCryptoFromDeltabadgerJob runs it daily at 10:15 UTC. The generic
/// venue sync skips Alpaca (Exchange::SyncTickersAndAssetsJob returns for a stock venue; Exchange::SyncAllTickersAndAssetsJob
/// excludes Exchange::STOCK_TYPES), Alpaca's fee fetch writes nothing, and the self-hosted
/// Exchange::SyncAlpacaAssetsJob only creates rows (`find_or_create_by!`).
///
/// Whether this install runs that sync at all: the `app_configs` row `alpaca_crypto_listings_last_good_count`, which only a
/// successful run writes. Without it (a self-hosted install, or one that never synced) no stamp
/// measures the catalog: the verdict is Unknown.
///
/// Bound: two missed daily refreshes (2 × 24 h), plus 1 h for a late run (its retry_on chain takes about 6 minutes; its
/// concurrency lease is 1 h): 49 h.
pub const ALPACA_CRYPTO_TICKERS: Source = Source {
    name: "Alpaca crypto tickers", column: "exchange_assets.updated_at",
    refreshed_by: "Asset::SyncAlpacaCryptoFromDeltabadgerJob, daily at 10:15 UTC", max_age_secs: bound_secs(24),
    job: crate::jobs::reference::ALPACA_CRYPTO,
    newest_sql: "SELECT max(ea.updated_at) FROM exchange_assets ea JOIN assets a ON a.id = ea.asset_id \
                 WHERE ea.exchange_id = ?1 AND a.category = 'Cryptocurrency'",
    per_exchange: true, gate: Some(ALPACA_CRYPTO_SYNCED_KEY),
};
/// MarketData::ALPACA_CRYPTO_LISTINGS_LAST_GOOD_KEY.
pub const ALPACA_CRYPTO_SYNCED_KEY: &str = "alpaca_crypto_listings_last_good_count";

pub struct Stale { pub source: &'static str, pub message: String }

/// What the engine knows of a bot's reference data at `now`.
pub enum Verdict { Fresh, Stale(Stale), Unknown(Stale) }


/// Alpaca's stock and ETF listings: sync_alpaca_listings_from_deltabadger! upserts the exchange asset of every listing it
/// resolves (import_tickers!) and writes `alpaca_listings_last_good_count` only on success
/// (:575). Daily at 10:00 + up to 15 min.
pub const ALPACA_STOCK_TICKERS: Source = Source {
    name: "Alpaca stock tickers", column: "exchange_assets.updated_at",
    refreshed_by: "Asset::SyncStocksFromDeltabadgerJob, daily at 10:00 UTC + up to 15 min", max_age_secs: bound_secs(24),
    job: crate::jobs::reference::STOCKS,
    newest_sql: "SELECT max(ea.updated_at) FROM exchange_assets ea JOIN assets a ON a.id = ea.asset_id \
                 WHERE ea.exchange_id = ?1 AND a.category = 'Stock'",
    per_exchange: true, gate: Some("alpaca_listings_last_good_count"),
};

/// A crypto venue's catalogue (import_tickers!), every 4 h at :15.
/// ponytail: no gate row exists for it, and other jobs may touch a venue's exchange_assets; `check` reports it, nothing
/// refuses on it until the engine runs bots on those venues.
pub const VENUE_TICKERS: Source = Source {
    name: "venue tickers", column: "exchange_assets.updated_at",
    refreshed_by: "Exchange::SyncAllTickersAndAssetsJob, every 4 h at :15 UTC", max_age_secs: bound_secs(4),
    job: crate::jobs::reference::TICKERS,
    newest_sql: "SELECT max(updated_at) FROM exchange_assets WHERE exchange_id = ?1", per_exchange: true, gate: None,
};

/// Index membership and weights (import_indices!), daily at 10:30.
pub const INDICES: Source = Source {
    name: "Indices", column: "indices.updated_at",
    refreshed_by: "Index::SyncFromCoingeckoJob, daily at 10:30 UTC", max_age_secs: bound_secs(24),
    job: crate::jobs::reference::INDICES, newest_sql: "SELECT max(updated_at) FROM indices", per_exchange: false, gate: None,
};

/// D-INDEX-TOP-N: a category refresh cannot make an unchanged Top Coins ranking fresh.
pub const TOP_COINS: Source = Source {
    name: "Top Coins", column: "top-coins indices.updated_at",
    newest_sql: "SELECT max(updated_at) FROM indices WHERE external_id='top-coins'",
    ..INDICES
};

/// The crypto catalogue's market caps (import_assets!), daily at 00:20 + up to 5 min.
pub const CRYPTO_ASSETS: Source = Source {
    name: "Crypto assets", column: "assets.updated_at",
    refreshed_by: "Asset::FetchAllAssetsDataFromCoingeckoJob, daily at 00:20 UTC + up to 5 min", max_age_secs: bound_secs(24),
    job: crate::jobs::reference::ASSETS,
    newest_sql: "SELECT max(updated_at) FROM assets WHERE category = 'Cryptocurrency'", per_exchange: false, gate: None,
};

pub const SOURCES: [&Source; 6] = [&ALPACA_CRYPTO_TICKERS, &ALPACA_STOCK_TICKERS, &VENUE_TICKERS, &INDICES, &CRYPTO_ASSETS, &TOP_COINS];

/// 2.x's last ownership window runs from `HANDED_BACK_AT` (written in the handback's own transaction) to `TAKEN_OVER_AT`
/// (written with the claim). Both are plain `app_configs` rows owned by `lease.rs`.
pub use crate::lease::{HANDED_BACK_AT, TAKEN_OVER_AT};

/// 2.x's rule: the newest stamp of the column, where the install runs the sync at all (its gate row exists).
fn column_at(c: &Connection, s: &Source, exchange_id: Option<i64>) -> Result<Option<DateTime<Utc>>, EngineError> {
    if let Some(key) = s.gate {
        if !c.query_row("SELECT EXISTS (SELECT 1 FROM app_configs WHERE key = ?1)", [key], |r| r.get::<_, bool>(0))? { return Ok(None); }
    }
    let text: Option<String> = match exchange_id {
        Some(id) if s.per_exchange => c.query_row(s.newest_sql, [id], |r| r.get(0))?,
        _ => c.query_row(s.newest_sql, [], |r| r.get(0))?,
    };
    text.map(|t| parse_time(&t).map_err(|e| EngineError::Data(format!("{}: {e:?}", s.column)))).transpose()
}

/// 2.x's column, where it can be trusted: always while the job has no import of this engine left incomplete
/// (`incomplete_since`, set before an import's first unit, cleared with its success); otherwise only a stamp 2.x made
/// inside its last ownership window: after the last handback and, once this engine has taken the install over again, not
/// after that takeover. Without a handback stamp: None, freshness is the record alone.
/// A catalogue-fed source's own imports stamp the column with when they ran, never with their evidence: there, as for an
/// incomplete import, only a 2.x refresh inside 2.x's last ownership window counts.
fn trusted_column(c: &Connection, s: &Source, exchange_id: Option<i64>) -> Result<Option<Clock>, EngineError> {
    let record = crate::jobs::state::find(c, s.job, None).map_err(EngineError::Data)?;
    let at = column_at(c, s, exchange_id)?;
    let clock = |at: Option<DateTime<Utc>>| at.map(|at| (at, s.max_age_secs));
    if record.is_none_or(|st| st.incomplete_since.is_none() && !st.catalogue) { return Ok(clock(at)); }
    let Some(back) = crate::lease::plain_at(c, HANDED_BACK_AT)? else { return Ok(None) };
    let taken = crate::lease::plain_at(c, TAKEN_OVER_AT)?.filter(|t| *t > back); // older: 2.x owns the install now
    Ok(clock(at.filter(|a| *a > back && taken.is_none_or(|t| *a <= t))))
}

/// The source's last complete refresh by this engine's record: None without a record (no takeover yet); else the newer of
/// the job's last success, which the runner writes only once the whole import has published, and 2.x's baseline read at
/// the takeover (`seed`). A run that fails after committing some units moves neither. A catalogue-fed
/// source's evidence is judged by CATALOGUE_BOUND_SECS, and the clock expiring later counts.
fn record_at(c: &Connection, s: &Source) -> Result<Option<Option<Clock>>, EngineError> {
    let row_at = if s.name == TOP_COINS.name { Some(column_at(c,s,None)?) } else { None };
    Ok(crate::jobs::state::find(c, s.job, None).map_err(EngineError::Data)?.map(|st| {
        let catalogue = st.source_at.filter(|_| st.catalogue).map(|at| (at, CATALOGUE_BOUND_SECS));
        let hosted = st.last_success_at.max(st.v2_at);
        let hosted = match row_at { Some(row) => hosted.zip(row).map(|(run,row)|run.min(row)), None => hosted };
        newest(hosted.map(|at| (at, s.max_age_secs)), catalogue)
    }))
}

/// "; <job>: <its state>" for a refusal or a report line.
fn job_state(c: &Connection, s: &Source) -> String {
    match crate::jobs::state::find(c, s.job, None) {
        Ok(Some(st)) if st.last_success_at.is_some() || st.last_error_at.is_some() => format!("; {}: {}", s.job, st.describe()),
        _ => format!("; {}: never run here", s.job),
    }
}

/// Past its bound at `now`, refreshed (completely) at `at`.
fn judge(c: &Connection, s: &Source, (at, bound): Clock, now: DateTime<Utc>) -> Option<Stale> {
    let age = (now - at).num_seconds();
    (age > bound).then(|| Stale { source: s.name, message: format!(
        "reference data stale: {} ({}, newest complete refresh {}) is {}h {}m old, over its {}h bound; refreshed by {}{}; \
         the bot does not tick until it is refreshed", s.name, s.column, format_time(at), age / 3600, age % 3600 / 60,
        bound / 3600, s.refreshed_by, job_state(c, s)) })
}

/// The door (`check` and the takeover, through eligibility::check_install_at): the newer of the job record and 2.x's
/// column where it is trusted, so a takeover after 2.x refreshed the data is admitted even when a record from an earlier
/// takeover is older, and a partial import of this engine never is. With neither, Unknown. Either verdict is noted at the
/// door, never refused there (D-UPGRADE-FRESHNESS-AT-TICK); the tick refuses a stale bot (`stale`).
fn source_verdict(c: &Connection, bot: &Bot, s: &Source, now: DateTime<Utc>) -> Result<Verdict, EngineError> {
    match newest(record_at(c, s)?.flatten(), trusted_column(c, s, s.per_exchange.then_some(bot.exchange_id))?) {
        Some(at) => Ok(judge(c, s, at, now).map_or(Verdict::Fresh, Verdict::Stale)),
        None => Ok(Verdict::Unknown(Stale { source: s.name, message: format!(
            "reference data unknown: {} has no sync stamp on this install (no app_configs {ALPACA_CRYPTO_SYNCED_KEY}, or no {} row); \
             not refused; after the takeover only the engine's own completed run of its job can show it fresh{}", s.name, s.column, job_state(c, s)) })),
    }
}

/// The tick (tick.rs). Once the job has a record (seeded at the takeover), only its completed runs count: no complete
/// refresh at all is stale. Before any takeover, the door's verdict (Unknown is not stale).
fn source_stale(c: &Connection, bot: &Bot, s: &Source, now: DateTime<Utc>) -> Result<Option<Stale>, EngineError> {
    Ok(match record_at(c, s)? {
        Some(Some(at)) => judge(c, s, at, now),
        Some(None) => Some(Stale { source: s.name, message: format!(
            "reference data stale: {} ({}) has had no complete refresh since this engine took the install over; refreshed by {}{}; \
             the bot does not tick until it is refreshed", s.name, s.column, s.refreshed_by, job_state(c, s)) }),
        None => match source_verdict(c, bot, s, now)? { Verdict::Stale(x) => Some(x), Verdict::Fresh | Verdict::Unknown(_) => None },
    })
}

/// A source this install has: the source, its venue for a per-venue source, and a label for `check`.
type Target = (&'static Source, Option<i64>, String);

fn targets(c: &Connection) -> Result<Vec<Target>, EngineError> {
    let mut targets: Vec<Target> = vec![];
    if let Some(alpaca) = c.query_row("SELECT id FROM exchanges WHERE type = 'Exchanges::Alpaca' ORDER BY id LIMIT 1", [], |r| r.get::<_, i64>(0)).optional()? {
        targets.push((&ALPACA_CRYPTO_TICKERS, Some(alpaca), String::new()));
        targets.push((&ALPACA_STOCK_TICKERS, Some(alpaca), String::new()));
    }
    let mut s = c.prepare(&format!("SELECT id, type FROM exchanges WHERE available = 1 AND type NOT IN ({}) ORDER BY id", crate::venue::registry::stock_types_sql()))?;
    for venue in s.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
        let (id, ty) = venue?;
        targets.push((&VENUE_TICKERS, Some(id), format!(" ({})", crate::jobs::reference::name_id(&ty))));
    }
    targets.push((&INDICES, None, String::new()));
    targets.push((&TOP_COINS, None, String::new()));
    targets.push((&CRYPTO_ASSETS, None, String::new()));
    Ok(targets)
}

/// The takeover (handover::take_over, in the claim's transaction): every source's job without a record gets one holding
/// 2.x's baseline, the column as 2.x left it (`column_at`; for a per-venue source the oldest venue's, none where a venue
/// has no stamp). A job with a record keeps it: once this engine has run it, only its completed runs count.
pub fn seed(c: &Connection, now: DateTime<Utc>) -> Result<(), EngineError> {
    let targets = targets(c)?;
    for s in SOURCES {
        let mut baseline: Option<Option<DateTime<Utc>>> = None;
        for (src, exchange, _) in targets.iter().filter(|(src, ..)| src.name == s.name) {
            let at = column_at(c, src, *exchange)?;
            baseline = Some(baseline.map_or(at, |b| b.min(at)));
        }
        crate::jobs::state::seed(c, s.job, baseline.flatten(), now).map_err(EngineError::Data)?;
    }
    Ok(())
}

/// `deltabadger check`: each source this install has, its last complete refresh as the door reads it, its age against
/// its bound, and its job's state. Informational: a source an eligible bot depends on is a `note:` line there
/// (check_install_at), and its tick is refused until the source is refreshed.
pub fn report(c: &Connection, now: DateTime<Utc>) -> Result<Vec<String>, EngineError> {
    let mut lines = vec![];
    for (src, exchange, label) in targets(c)? {
        lines.push(match newest(record_at(c, src)?.flatten(), trusted_column(c, src, exchange)?) {
            None => format!("{}{label}: no row ({}){}", src.name, src.column, job_state(c, src)),
            Some((at, bound)) => {
                let age = (now - at).num_seconds().max(0);
                let verdict = if age > bound { ", STALE" } else { "" };
                format!("{}{label}: newest complete refresh {}, {}h {}m old, {}h bound{verdict}{}", src.name, format_time(at),
                        age / 3600, age % 3600 / 60, bound / 3600, job_state(c, src))
            }
        });
    }
    let mut holds = c.prepare("SELECT id,json_extract(transient_data,'$.rust_split_hold.reason') FROM bots WHERE json_extract(transient_data,'$.rust_split_hold.reason') IS NOT NULL ORDER BY id")?;
    for line in holds.query_map([], |r| Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?)))? {
        let (id,reason)=line?; lines.push(format!("bot {id}: last split refusal: {reason}; stop the engine, run sync ledger, correct the ledger with the 2.x grouping fix if still inconsistent, then restart; no trade is needed"));
    }
    Ok(lines)
}


/// The source name of an index bot's ranking refusal (`ranking_stale`).
pub const RANKING_SOURCE: &str = "Index ranking";

/// D-INDEX-FRESH-PER-ROW: an index bot's ranking is fresh by the row it composes from (index::ranked_row), ranked within
/// 49 h, whatever the INDICES job's record or the table's other rows say. A row with the followed id that none usable
/// selects (unattested, another provider's or configuration's, or old) is Stale; no row with the id at all is the
/// composition's own "Index not found" (None here).
pub fn ranking_stale(c: &Connection, bot: &Bot, now: DateTime<Utc>) -> Result<Option<Stale>, EngineError> {
    if !bot.has_groups() { return Ok(None); }
    // Any followed id: the first stale one, in stored order, holds the bot.
    for id in bot.index_external_ids() {
        if let Some(stale) = id_stale(c, &id, now)? { return Ok(Some(stale)); }
    }
    Ok(None)
}

fn id_stale(c: &Connection, id: &str, now: DateTime<Utc>) -> Result<Option<Stale>, EngineError> {
    // D-INDEX-RETIRED-KEPT: a retired index is never refreshed; the composition keeps or refuses (index::RETIRED).
    if super::index::retired(c, id)? { return Ok(None); }
    if !c.query_row("SELECT EXISTS (SELECT 1 FROM indices WHERE external_id = ?1)", [id], |r| r.get::<_, bool>(0))? { return Ok(None); }
    let why = match super::index::ranked_row(c, id)? {
        Some(r) if super::index::usable(&r, now) => return Ok(None),
        Some(r) => format!("was ranked at {}, over its {}h bound", r.ranked_at, bound_secs(24) / 3600),
        None => "has no ranking by this install's index provider under its current configuration".into(),
    };
    Ok(Some(Stale { source: RANKING_SOURCE, message: format!(
        "reference data stale: the index {id} {why}; refreshed by {}; the bot does not tick until it is ranked again", INDICES.refreshed_by) }))
}

/// Only sources this bot sizes from; index candidates can include both stocks and crypto. A crypto venue's index bot
/// sizes from its ranking (`ranking_stale`, never a source here) and, on data-api, the crypto market caps; a CoinGecko
/// ranking carries its own caps. Its venue tickers are not refused on (VENUE_TICKERS).
fn bot_sources(c: &Connection, bot: &Bot) -> Result<Vec<&'static Source>, EngineError> {
    if bot.stored_groups() { return grouped_sources(c, bot); }
    let index = bot.has_groups();
    let ids = bot.index_external_ids();
    // A market-cap basket sizes from its crypto members' caps as an index bot does (Bots::DcaMultiAsset#apply_market_cap_weights).
    // A retired index's bot keeps its stored weights (D-INDEX-RETIRED-KEPT) and reads no market cap either. Slice 2a: one
    // group, read in the base order (a CoinGecko key short-circuits the retirement query).
    let own_caps = index && (super::provider::coingecko_key(c)?.is_some() || all_retired(c, &ids)?);
    let market_cap = bot.bot_type == "Bots::DcaMultiAsset" && bot.weighting() == "market_cap";
    let crypto_member = || -> Result<bool, EngineError> {
        let ids = serde_json::to_string(&bot.asset_ids()).map_err(|_| EngineError::Data("unreadable allocations".into()))?;
        Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM assets WHERE category = 'Cryptocurrency' AND id IN (SELECT value FROM json_each(?1)))", [ids], |r| r.get(0))?)
    };
    let venue = model::exchange_type(c, bot)?;
    if venue != "Exchanges::Alpaca" {
        // A broker with its own listing (`jobs::broker_listings`) trades no crypto: the crypto assets' age says nothing of it.
        return Ok(if own_caps || crate::venue::registry::stock_broker(&venue) { vec![] } else if index || (market_cap && crypto_member()?) { vec![&CRYPTO_ASSETS] } else { vec![] });
    }
    let mut sources = vec![];
    // Retirement is read again here, after the venue: one retired since the read above is judged by its held members.
    let (stocks, crypto): (bool, bool) = if index && all_retired(c, &ids)? {
        // D-INDEX-RETIRED-KEPT: no ranking any more; the bot trades the members it holds, so their catalogues stay judged.
        c.query_row("SELECT coalesce(max(a.category != 'Cryptocurrency'),0), coalesce(max(a.category = 'Cryptocurrency'),0) \
                     FROM bot_index_assets m JOIN assets a ON a.id = m.asset_id WHERE m.bot_id = ?1 AND m.in_index = 1", [bot.id], |r| Ok((r.get(0)?, r.get(1)?)))?
    } else if index {
        let pairs = serde_json::to_string(&super::index::candidate_pairs(c, bot)?).map_err(|e| EngineError::Data(e.to_string()))?;
        c.query_row("SELECT coalesce(max(a.category != 'Cryptocurrency'),0), coalesce(max(a.category = 'Cryptocurrency'),0) \
                     FROM tickers t JOIN assets a ON a.id=t.base_asset_id WHERE t.exchange_id=?1 AND t.quote_asset_id=?2 \
                     AND t.ticker IN (SELECT value FROM json_each(?3)) AND t.available=1 AND t.trading_enabled=1",
            rusqlite::params![bot.exchange_id, bot.quote_asset_id(), pairs], |r| Ok((r.get(0)?, r.get(1)?)))?
    } else {
        let ids = serde_json::to_string(&bot.asset_ids()).map_err(|_| EngineError::Data("unreadable allocations".into()))?;
        c.query_row("SELECT coalesce(max(category != 'Cryptocurrency'),0), coalesce(max(category = 'Cryptocurrency'),0) \
                     FROM assets WHERE id IN (SELECT value FROM json_each(?1))", [ids], |r| Ok((r.get(0)?, r.get(1)?)))?
    };
    if stocks { sources.push(&ALPACA_STOCK_TICKERS); }
    if crypto { sources.push(&ALPACA_CRYPTO_TICKERS); }
    if (index || market_cap) && crypto && !own_caps { sources.push(&CRYPTO_ASSETS); }
    Ok(sources)
}

/// PLAN index-as-ingredient §4: a grouped bot under top-level market cap sizes its ingredient shares from the crypto asset
/// catalogue's caps, in its closing write (the background resync included).
pub(crate) fn caps_stale(c: &Connection, bot: &Bot, now: DateTime<Utc>) -> Result<Option<Stale>, EngineError> { source_stale(c, bot, &CRYPTO_ASSETS, now) }

/// The catalogue one liquidation leg sells through on a grouped bot: its pair's venue listing, never a group's ranking,
/// provider or other catalogue (PLAN index-as-ingredient §3.4). Leg-specific: a stale one skips that leg only. The account
/// ledger is the whole batch's (`ledger_stale`).
pub fn leg_catalogue_stale(c: &Connection, bot: &Bot, ticker: &model::Ticker, now: DateTime<Utc>) -> Result<Option<Stale>, EngineError> {
    let source: Option<&'static Source> = match model::exchange_type(c, bot)?.as_str() {
        "Exchanges::Alpaca" => Some(if ticker.crypto { &ALPACA_CRYPTO_TICKERS } else { &ALPACA_STOCK_TICKERS }),
        _ => None,
    };
    match source { Some(s) => source_stale(c, bot, s, now), None => Ok(None) }
}

/// `bot_sources` of a basket stored with index groups: the catalogues over the union of its named assets, each live group's
/// candidates and each frozen group's own rows; the crypto caps for a live data-api group or top-level market cap.
fn grouped_sources(c: &Connection, bot: &Bot) -> Result<Vec<&'static Source>, EngineError> {
    let venue = model::exchange_type(c, bot)?;
    let coingecko = super::provider::coingecko_key(c)?.is_some();
    let mut ids: Vec<i64> = bot.asset_ids();
    let mut live = false;
    for id in bot.index_external_ids() {
        if super::index::retired(c, &id)? {
            let mut s = c.prepare("SELECT asset_id FROM rust_bot_group_members WHERE bot_id = ?1 AND index_external_id = ?2 AND composed = 1")?;
            for a in s.query_map(rusqlite::params![bot.id, id], |r| r.get::<_, i64>(0))? { ids.push(a?); }
        } else { live = true; }
    }
    if live {
        let pairs = serde_json::to_string(&super::index::candidate_pairs(c, bot)?).map_err(|e| EngineError::Data(e.to_string()))?;
        let mut s = c.prepare("SELECT t.base_asset_id FROM tickers t WHERE t.exchange_id = ?1 AND t.quote_asset_id = ?2 AND t.ticker IN (SELECT value FROM json_each(?3)) \
                               AND t.available = 1 AND t.trading_enabled = 1")?;
        for a in s.query_map(rusqlite::params![bot.exchange_id, bot.quote_asset_id(), pairs], |r| r.get::<_, i64>(0))? { ids.push(a?); }
    }
    let ids = serde_json::to_string(&ids).map_err(|_| EngineError::Data("unreadable member ids".into()))?;
    let (stocks, crypto): (bool, bool) = c.query_row("SELECT coalesce(max(category != 'Cryptocurrency'),0), coalesce(max(category = 'Cryptocurrency'),0) \
                                                      FROM assets WHERE id IN (SELECT value FROM json_each(?1))", [ids], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let caps = crypto && ((live && !coingecko) || bot.weighting() == "market_cap");
    let mut sources = vec![];
    if venue == "Exchanges::Alpaca" {
        if stocks { sources.push(&ALPACA_STOCK_TICKERS); }
        if crypto { sources.push(&ALPACA_CRYPTO_TICKERS); }
    }
    if caps { sources.push(&CRYPTO_ASSETS); }
    Ok(sources)
}

/// Every followed id is retired (none followed: false). Slice 2b judges the union per group instead.
fn all_retired(c: &Connection, ids: &[String]) -> Result<bool, EngineError> {
    for id in ids { if !super::index::retired(c, id)? { return Ok(false); } }
    Ok(!ids.is_empty())
}

/// The source name of the account-ledger refusal: run.rs releases a retrying bot's stale wait on it once the ledger is fresh.
pub const LEDGER_SOURCE: &str = "Alpaca account ledger";

pub fn ledger_stale(c: &Connection, bot: &Bot, now: DateTime<Utc>) -> Result<Option<Stale>, EngineError> {
    // Timestamp, incomplete marker, producer stamp and current ciphertext share one read snapshot.
    // Placement already calls this inside its intent transaction; other callers get the same consistency.
    if c.is_autocommit() {
        let tx = c.unchecked_transaction()?;
        let stale = ledger_stale(&tx, bot, now)?;
        tx.commit()?;
        return Ok(stale);
    }
    let venue = model::exchange_type(c, bot)?;
    let Some(row) = crate::venue::registry::row(&venue).filter(|r| r.stocks) else { return Ok(None) };
    if model::all_crypto(c, bot)? { return Ok(None); }
    let key: Option<i64> = c.query_row(&format!("SELECT id FROM api_keys k WHERE {} AND key_type=0 ORDER BY id LIMIT 1", model::bot_keys(c, bot)?), [], |r| r.get(0)).optional()?;
    if let Some(key) = key.filter(|_| row.sandbox_resets) {
        if paper(c, key)? { return sandbox_stale(c, bot, row.name, key, now); }
    }
    let state = match key {
        Some(key) => crate::jobs::state::read(c, "ledger_sync", Some(&key.to_string())).map_err(EngineError::Data)?,
        None => crate::jobs::state::JobState::default(),
    };
    let produced_by_current = match key {
        Some(id) => crate::sync::cache::ledger_current_for(c,id)?,
        None => false,
    };
    if produced_by_current && state.incomplete_since.is_none() && state.last_success_at.is_some_and(|at| at <= now && (now-at).num_seconds() <= bound_secs(24)) { return Ok(None); }
    let provenance = if produced_by_current { "" } else { "credential provenance missing or changed; " };
    Ok(Some(Stale { source: LEDGER_SOURCE, message: format!("reference data stale: {} account ledger; ledger_sync:{}: {provenance}{}; a complete ledger refresh is required before this bot can trade", row.name, key.map_or_else(|| "missing".into(), |k| k.to_string()), state.describe_venue()) }))
}

/// Whether a key trades on paper, as its adapter reads it (`alpaca::is_live`: no stored mode is paper). A mode that cannot be
/// decrypted, here or at all, is not taken for paper.
fn paper(c: &Connection, key: i64) -> Result<bool, EngineError> {
    let bound: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM pragma_function_list WHERE name = 'rust_index_decrypt')", [], |r| r.get(0))?;
    if !bound { return Ok(false); }
    let (none, mode): (bool, Option<String>) = c.query_row("SELECT passphrase IS NULL, rust_index_decrypt(passphrase) FROM api_keys WHERE id = ?1", [key], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok((none || mode.is_some()) && !crate::venue::alpaca::is_live(mode.as_deref()))
}

/// `ledger_stale` for a paper key of a broker whose sandbox drops its history (`Row::sandbox_resets`): no ledger there is ever
/// complete, so the key has to be correct (its account check) and its account's balances read completely by the current key.
fn sandbox_stale(c: &Connection, bot: &Bot, name: &str, key: i64, now: DateTime<Utc>) -> Result<Option<Stale>, EngineError> {
    let correct: bool = c.query_row("SELECT status = 1 FROM api_keys WHERE id = ?1", [key], |r| r.get(0))?;
    let account = match crate::identity::account_of_bot(c, bot.id)? { Some(id) => crate::identity::AccountRow::by_id(c, id)?, None => None };
    let read = match account { Some(a) => crate::sync::cache::balances_read_at(c, &a)?, None => None };
    if correct && read.is_some_and(|at| at <= now && (now - at).num_seconds() <= bound_secs(24)) { return Ok(None); }
    let at = read.map_or_else(|| "never".to_string(), |t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    Ok(Some(Stale { source: LEDGER_SOURCE, message: format!("reference data stale: {name} paper account; key {key}{}, balances read {at}; a correct key and a fresh balance refresh are required before this bot can trade",
        if correct { "" } else { " is not checked" }) }))
}

pub fn verdict(c: &Connection, bot: &Bot, now: DateTime<Utc>) -> Result<Verdict, EngineError> {
    // A restart must be able to start the index refresher. Runtime stale() still refuses all orders.
    if let Some(s) = super::provider::stale(c, bot)? { return Ok(Verdict::Unknown(s)); }
    // Only this engine's own pull or pass ranks an index row (a takeover clears every ranking): noted, never refused.
    let mut unknown = ranking_stale(c, bot, now)?;
    for source in bot_sources(c, bot)? {
        match source_verdict(c, bot, source, now)? {
            Verdict::Stale(s) => return Ok(Verdict::Stale(s)),
            Verdict::Unknown(s) => { if unknown.is_none() { unknown = Some(s); } }
            Verdict::Fresh => {}
        }
    }
    // At the door an unstamped ledger must allow takeover: only the running scheduler can refresh it.
    if let Some(s) = ledger_stale(c, bot, now)? { unknown = Some(s); }
    Ok(unknown.map_or(Verdict::Fresh, Verdict::Unknown))
}

pub fn stale(c: &Connection, bot: &Bot, now: DateTime<Utc>) -> Result<Option<Stale>, EngineError> {
    if let Some(s) = reference_stale(c, bot, now)? { return Ok(Some(s)); }
    ledger_stale(c, bot, now)
}

/// `stale` but the rankings: what a grouped bot's pending rebalance still needs fresh to settle a fill it already has
/// (Codex 2b r2: an expired ranking holds new orders only).
pub fn stale_but_ranking(c: &Connection, bot: &Bot, now: DateTime<Utc>) -> Result<Option<Stale>, EngineError> {
    if let Some(s) = super::provider::stale(c, bot)? { return Ok(Some(s)); }
    for source in bot_sources(c, bot)? { if let Some(s) = source_stale(c, bot, source, now)? { return Ok(Some(s)); } }
    ledger_stale(c, bot, now)
}

/// `stale` without the account ledger: the signal and API order paths (signal.rs), which never sized from the ledger and so
/// never waited for its sync (D-UPGRADE-FRESHNESS-AT-TICK).
pub fn reference_stale(c: &Connection, bot: &Bot, now: DateTime<Utc>) -> Result<Option<Stale>, EngineError> {
    if let Some(s) = super::provider::stale(c, bot)? { return Ok(Some(s)); }
    if let Some(s) = ranking_stale(c, bot, now)? { return Ok(Some(s)); }
    for source in bot_sources(c, bot)? { if let Some(s) = source_stale(c, bot, source, now)? { return Ok(Some(s)); } }
    Ok(None)
}
