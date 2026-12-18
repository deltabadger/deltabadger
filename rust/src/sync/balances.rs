//! AccountBalance::SyncJob for an Alpaca key: Exchanges::Alpaca#get_balances (GET /v2/account, GET /v2/positions),
//! then AccountBalance::Sync#sync! (USD prices, the account's `exchange_account_balances` rows, removal of what is gone, the key's
//! `balances_synced_at`). 2.x is the oracle (rust/tests/sync_parity.rs).
//!
//! Where a USD price comes from, as on a hosted instance:
//! - cash (asset category Fiat or Currency): USD is 1;
//! - a stock or ETF (category Stock): Alpaca's own latest trade, GET /v2/stocks/snapshots on data.alpaca.markets;
//! - everything else (coins), and a stock Alpaca gave no snapshot or no latest trade for: the market-data source, by `assets.external_id`
//!   (hosted: the data API's GET api/v1/prices).
use super::activities::Raw;
use crate::jobs::coingecko::CoinGecko;
use crate::jobs::data_api::{ApiError, PriceFuture, PriceSource, RateCache};
use crate::jobs::market::Feed;
use crate::market_data::Settings;
use crate::jobs::Db;
use super::wire::{self, Budget, Node};
use super::{ load_key, number, parsed, phase, record_sync_error, sql_time, venue_failure, Failure, SyncError, Unread};
use crate::crypto::Credentials;
use crate::engine::Clock;
use crate::v2::BigDec;
use crate::venue::alpaca::AlpacaVenue;
use crate::venue::binance;
use crate::venue::http::Transport;
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;

pub const SNAPSHOTS_PATH: &str = "/v2/stocks/snapshots";
pub const PRICES_PATH: &str = "/api/v1/prices";
pub const EXCHANGE_RATES_PATH: &str = "/api/v1/exchange_rates";
/// MarketData.get_prices' failure on a hosted instance whose data API did not answer (no CoinGecko key to fall to).
pub const NO_PROVIDER: &str = "No market data provider available for prices";
/// What one answer may hold, in bytes: the account is one small object; the positions and the snapshots have one
/// entry per holding. Past it, or past `MAX_POSITIONS` positions, the sync fails and nothing is written.
pub const MAX_ACCOUNT_BYTES: usize = 64 * 1024;
pub const MAX_LIST_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_POSITIONS: usize = 5_000;
/// The values and keys one answer may hold, counted while it is read: an account has about 150, a position about 30.
pub const MAX_ACCOUNT_NODES: usize = 2_000;
pub const MAX_LIST_NODES: usize = 300_000;
/// Balance rows per write transaction.
pub const BATCH: usize = 100;
/// #710 7b rule 14: the most rows one balance set writes (in its one transaction): any list the parsers admit
/// (`MAX_LIST_NODES`), so a valid account is never refused here (branch r1 #15: 5,000 positions and cash are 5,001 rows).
pub const MAX_SET: usize = MAX_LIST_NODES;
/// Fiat::CATEGORIES: the two asset categories that mean cash.
const CASH_CATEGORIES: [&str; 2] = ["Fiat", "Currency"];

/// No market-data source connected: every lookup fails as 2.x's does with no provider.
#[derive(Clone, Copy)]
pub struct NoPrices;
impl PriceSource for NoPrices {
    fn prices<'a>(&'a self, _: &'a [String], _: &'a str) -> PriceFuture<'a> {
        Box::pin(async { Err(ApiError::Failed { status: None, message: NO_PROVIDER.into() }) })
    }
}

/// AccountBalance::Sync's market source on any provider: MarketData.get_prices and get_exchange_rates
/// over the run's feed, with 2.x's CoinGecko fallback as its own contract, here only (never on the FX path):
/// - the deltabadger provider: data-api's `Failure` answer (an HTTP error, an unreadable body, a permanent transport
///   failure) is asked once of CoinGecko when a key is set (`Settings::fallback_key`); a transient failure (2.x raises)
///   and a successful partial answer are not;
/// - no provider selected: CoinGecko is asked directly when a key is set;
/// - the coingecko provider: the feed itself (a blank key fails without a request).
///
/// The exchange rates come from the feed only; a CoinGecko answer is held 60 s in the engine's rate cache
/// (Coingecko#get_exchange_rates).
/// `venue`: the venue's own prices for what the provider left unpriced (D-VENUE-PRICE-FALLBACK), none unless set.
pub struct MarketPrices<T: Transport> { feed: Option<Feed<T>>, fallback: Option<Feed<T>>, rates: Arc<RateCache>, venue: Option<Box<dyn super::venue_quotes::VenueQuotes>> }

impl<T: Transport> MarketPrices<T> {
    /// `fallback`: a CoinGecko client for `settings.fallback_key`, made only where 2.x would fall back.
    pub fn new(settings: &Settings, feed: Option<Feed<T>>, coingecko: impl FnOnce(&str) -> CoinGecko<T>, rates: Arc<RateCache>) -> Self {
        let fallback = match (&feed, &settings.fallback_key) {
            (Some(Feed::CoinGecko(_)), _) | (_, None) => None,
            (_, Some(key)) => Some(Feed::CoinGecko(coingecko(key))),
        };
        Self { feed, fallback, rates, venue: None }
    }
    /// With the venue's own prices as the provider's fallback.
    pub fn with_venue_quotes(mut self, venue: Option<Box<dyn super::venue_quotes::VenueQuotes>>) -> Self { self.venue = venue; self }
}

impl MarketPrices<crate::jobs::market::Live> {
    /// The live source of a run: the feed `settings` name and its fallback.
    pub fn live(settings: &Settings, rates: Arc<RateCache>) -> Self {
        use crate::jobs::{coingecko::LiveTransport, market::Live};
        let feed = Feed::live(settings, rates.clone());
        Self::new(settings, feed, |key| CoinGecko::new(key, Live::CoinGecko(LiveTransport::new(key))), rates)
    }
}

/// `{id: {cur: p}}` read as MarketData.get_prices reads it (`to_f`, absent when missing).
fn read_feed_prices(answer: Value, ids: &[String], currency: &str) -> Result<BTreeMap<String, f64>, ApiError> {
    crate::jobs::data_api::read_prices(&serde_json::json!({ "data": answer }), &ids.iter().map(String::as_str).collect::<Vec<_>>(), currency)
}

impl<T: Transport> PriceSource for MarketPrices<T> {
    fn prices<'a>(&'a self, ids: &'a [String], currency: &'a str) -> PriceFuture<'a> {
        Box::pin(async move {
            let answer = match (&self.feed, &self.fallback) {
                (Some(feed @ Feed::DataApi(_)), fallback) => match (feed.prices(ids, currency).await, fallback) {
                    (Err(ApiError::Failed { .. }), Some(fallback)) => fallback.prices(ids, currency).await,
                    (other, _) => other,
                },
                (Some(feed), _) | (None, Some(feed)) => feed.prices(ids, currency).await,
                (None, None) => Err(ApiError::Failed { status: None, message: NO_PROVIDER.into() }),
            };
            read_feed_prices(answer?, ids, currency)
        })
    }
    fn exchange_rates<'a>(&'a self, now: DateTime<Utc>) -> crate::jobs::data_api::RatesFuture<'a> {
        Box::pin(async move {
            match &self.feed {
                Some(feed @ Feed::CoinGecko(_)) => {
                    if let Some(held) = self.rates.coingecko_rates(now) { return Ok(held); }
                    let rates = feed.exchange_rates().await?;
                    self.rates.put_coingecko_rates(rates.clone(), now);
                    Ok(rates)
                }
                Some(feed) => feed.exchange_rates().await,
                None => Err(ApiError::Failed { status: None, message: "No market data provider configured".into() }),
            }
        })
    }
    fn rate_cache(&self) -> Option<&RateCache> { Some(&self.rates) }
    fn venue_quotes(&self) -> Option<&dyn super::venue_quotes::VenueQuotes> { self.venue.as_deref() }
}

/// The data API's answer to GET api/v1/prices, read as MarketData.get_prices reads it: `data[id]["usd"]`, `to_f`,
/// absent when missing or null.
pub fn parse_prices(body: &Value, external_ids: &[String]) -> Result<BTreeMap<String, f64>, ApiError> {
    crate::jobs::data_api::read_prices(body, &external_ids.iter().map(String::as_str).collect::<Vec<_>>(), "usd")
}

/// Recorded answers for "GET /api/v1/prices", in the shape of http::ScriptedTransport's script (the parity harness
/// serves the same replies beneath 2.x's Clients::MarketData). The last reply repeats; an unscripted call panics.
#[derive(Default)]
pub struct ScriptedPrices { replies: RefCell<VecDeque<Value>>, requests: RefCell<Vec<Vec<String>>>, rates: RefCell<VecDeque<Value>>, rate_requests: RefCell<usize>,
                            rate_cache: Arc<crate::jobs::data_api::RateCache> }

impl ScriptedPrices {
    pub fn from_script(script: &Value) -> Self {
        let replies = |path: &str| RefCell::new(script[format!("GET {path}")].as_array().cloned().unwrap_or_default().into());
        Self { replies: replies(PRICES_PATH), requests: RefCell::default(), rates: replies(EXCHANGE_RATES_PATH), rate_requests: RefCell::default(), rate_cache: Arc::default() }
    }
    /// The rate cache one run of syncs shares (2.x's cache store across the steps of one scenario).
    pub fn with_rate_cache(mut self, cache: Arc<crate::jobs::data_api::RateCache>) -> Self { self.rate_cache = cache; self }
    /// The id lists asked for, in order.
    pub fn requests(&self) -> Vec<Vec<String>> { self.requests.borrow().clone() }
    /// How many times the exchange rates were asked for.
    pub fn rate_requests(&self) -> usize { *self.rate_requests.borrow() }
}

/// A scripted reply: a network failure, an HTTP failure, or the body.
fn scripted(reply: &Value) -> Result<&Value, ApiError> {
    let message = reply["message"].as_str().unwrap_or_default().to_string();
    match (reply["network"].as_str(), reply["status"].as_u64().unwrap_or(200)) {
        // A certificate failure is returned by 2.x's client, not raised.
        (Some("permanent"), _) => Err(ApiError::Failed { status: None, message }),
        (Some(_), _) => Err(ApiError::Transient(message)),
        (None, status) if !(200..300).contains(&status) => Err(ApiError::Failed { status: Some(status as u16), message: reply["body"].to_string() }),
        (None, _) => Ok(&reply["body"]),
    }
}

fn next_reply(q: &RefCell<VecDeque<Value>>, path: &str) -> Value {
    let mut q = q.borrow_mut();
    if q.is_empty() { panic!("unscripted call GET {path}"); }
    if q.len() > 1 { q.pop_front().unwrap_or(Value::Null) } else { q[0].clone() }
}

impl PriceSource for ScriptedPrices {
    fn prices<'a>(&'a self, external_ids: &'a [String], _currency: &'a str) -> PriceFuture<'a> {
        Box::pin(async move {
            self.requests.borrow_mut().push(external_ids.to_vec());
            let reply = next_reply(&self.replies, PRICES_PATH);
            scripted(&reply).and_then(|body| parse_prices(body, external_ids))
        })
    }
    fn exchange_rates<'a>(&'a self, _now: DateTime<Utc>) -> crate::jobs::data_api::RatesFuture<'a> {
        Box::pin(async move {
            *self.rate_requests.borrow_mut() += 1;
            let reply = next_reply(&self.rates, EXCHANGE_RATES_PATH);
            scripted(&reply).map(|body| body["data"].clone())
        })
    }
    fn rate_cache(&self) -> Option<&crate::jobs::data_api::RateCache> { Some(&self.rate_cache) }
}

/// AccountBalance::Sync::Summary.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Summary {
    pub synced: usize,
    pub priced_fresh: usize,
    pub priced_stale: usize,
    pub unpriced: usize,
    /// Why the venue's or the market's prices could not be read, when the sync went on without them.
    pub pricing_error: Option<String>,
}

pub struct Catalog {
    exchange_id: i64,
    /// `exchange.assets.pluck(:id)`: the assets the venue lists, in the order the rows are written.
    asset_ids: Vec<i64>,
    /// Venue asset class + native symbol, including unavailable listings; ambiguity stays unresolved.
    by_symbol: HashMap<(String, String), HashSet<i64>>,
    cash_ids: Vec<i64>,
}

struct Asset { id: i64, external_id: String, symbol: Option<String>, category: Option<String> }

/// A fresh price as 2.x holds it: the market's is a Float, the venue's and cash are BigDecimals.
enum Price { Float(f64), Decimal(BigDec) }

/// The account as #get_balances needs it: an object whose `cash` is a number. A missing or null `cash` is a
/// malformed answer, here and in 2.x (`the account has no cash figure`). The outer error
/// is an answer that could not be read at all; the inner one is the account's shape, judged once both answers are in.
pub(crate) fn account(text: &str) -> Result<Result<BigDec, String>, Unread> {
    let node = wire::read(text, &mut Budget(MAX_ACCOUNT_NODES), None).map_err(|r| Unread::refused(r, "an account"))?;
    let cash = |account: Raw| account.number("cash")?.ok_or_else(|| "the account has no cash figure".to_string());
    Ok(Raw::from_node(&node).map_err(|_| "unreadable account".to_string()).and_then(cash))
}

/// The positions as #get_balances needs them: an array of at most `MAX_POSITIONS` objects (the reader stops at the
/// next one). Unsupported classes are logged and carried as `Unsupported`, which no catalogue entry names (skipped, and recorded). A supported position with no symbol fails the
/// response, here and in 2.x (`a position without a symbol`): skipped, its holding would read as 0 and its stored
/// balance be deleted. For a supported identity a missing/unreadable quantity fails it too; it is never manufactured as zero.
pub(crate) type Position = (String, String, Node);

/// The positions the trading readers use (split reconciliation, the venue's `positions`, MCP): the supported classes
/// only, as before #710.
pub(crate) fn positions(text: &str) -> Result<Result<Vec<Position>, String>, Unread> {
    Ok(balance_positions(text)?.map(|all| all.into_iter().filter(|(category, _, _)| category != "Unsupported").collect()))
}
/// The balance read's positions: every one, an unsupported class carried as `Unsupported` so the read records it as
/// skipped (identity only).
pub(crate) fn balance_positions(text: &str) -> Result<Result<Vec<Position>, String>, Unread> {
    let node = match wire::read_identity(text, &mut Budget(MAX_LIST_NODES), Some(MAX_POSITIONS)) {
        Err(wire::Refused::TooManyItems) => return Err(Unread::Raised(format!("more than {MAX_POSITIONS} positions"))),
        other => other.map_err(|r| Unread::refused(r, "positions"))?,
    };
    let Node::Array(items) = node else { return Ok(Err("unreadable positions".into())) };
    Ok(items.iter().map(|item| {
        let Node::Object(fields) = item else { return Err("unreadable position".to_string()); };
        let identity = |key: &str| fields.iter().find(|(name, _)| name == key).and_then(|(_, value)| {
            if let Node::Scalar(token) = value { serde_json::from_str::<String>(token).ok() } else { None }
        });
        let category = match identity("asset_class").as_deref() {
            Some("us_equity") => "Stock", Some("crypto") => "Cryptocurrency",
            // A class this build does not hold (an option): carried on, so the catalogue skips it and the read records it.
            _ => { crate::eline!("Alpaca position skipped: unsupported class"); return Ok(("Unsupported".to_string(), identity("symbol").unwrap_or_else(|| "unnamed position".into()), item.clone())); }
        };
        let Some(symbol) = identity("symbol").filter(|s| !s.trim().is_empty()) else {
            return Err("a position without a symbol".to_string());
        };
        // Keep the whole row raw until the catalog resolves its class and native symbol.
        Ok((category.to_string(), symbol, item.clone()))
    }).collect())
}

/// One balance sync of one Alpaca key, as AccountBalance::SyncJob runs it for that key. Idempotent: the rows are
/// upserted on (user, exchange, asset) and a second run at the same instant changes nothing.
///
/// `Ok(Err(failure))`: the balances or a price could not be read; no row was touched, `balances_synced_at` did not
/// move, the key's `last_sync_error` holds `failure.error`, and an "unauthorized" answer has marked the key incorrect.
/// A balance sync never clears `last_sync_error` (the ledger sync does).
///
/// The account and numeric/structural validity are checked before a row is written. Unresolvable position identities
/// are individually excluded; other malformed data still fails the sync. The set is written in one transaction with
/// `balances_synced_at` (D-BALANCE-SET-ATOMIC).
pub async fn sync<T: Transport>(db: &Db, venue: &AlpacaVenue<T>, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials, clock: &dyn Clock)
                                -> Result<Result<Summary, Failure>, SyncError> {
    let version = super::capture_bound_version(db, key_id, credentials).await?;
    sync_captured(db, venue, prices, key_id, credentials, clock, &version).await
}

/// Test boundary after the balance set's one commit (D-BALANCE-SET-ATOMIC: there is no earlier one).
pub type BalanceStep<'a> = dyn Fn(usize) -> std::pin::Pin<Box<dyn std::future::Future<Output=()> + 'a>> + 'a;
#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub async fn sync_with_steps<T:Transport>(db:&Db,venue:&AlpacaVenue<T>,prices:&dyn PriceSource,key_id:i64,credentials:&Credentials,clock:&dyn Clock,step:&BalanceStep<'_>)->Result<Result<Summary,Failure>,SyncError>{
    let version=super::capture_bound_version(db,key_id,credentials).await?;
    sync_steps(db,venue,prices,key_id,credentials,clock,&version,Some(step)).await
}

pub(crate) async fn sync_captured<T: Transport>(db: &Db, venue: &AlpacaVenue<T>, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials, clock: &dyn Clock, version: &crate::engine::model::CredentialVersion)
                                -> Result<Result<Summary, Failure>, SyncError> {
    sync_steps(db,venue,prices,key_id,credentials,clock,version,None).await
}
#[allow(clippy::too_many_arguments)]
async fn sync_steps<T:Transport>(db:&Db,venue:&AlpacaVenue<T>,prices:&dyn PriceSource,key_id:i64,credentials:&Credentials,clock:&dyn Clock,version:&crate::engine::model::CredentialVersion,step:Option<&BalanceStep<'_>>)->Result<Result<Summary,Failure>,SyncError>{
    let captured_handle=crate::venue::alpaca::Captured::new(venue,version.clone());
    let venue=&captured_handle;
    let version=venue.origin();
    let catalog = phase(db, move |c| catalog(c, key_id)).await?;
    // A failure the job only records (`condemn`: #handle_api_key_failure marks a key Alpaca calls unauthorized incorrect).
    let fail = |text: String, condemn: bool| {
        let (creds, now) = (credentials.clone(), clock.now());
        async move {
            let error = super::commit_for(db, version, move |c| {
                // A reader its account no longer reads with writes nothing, a failure included.
                if super::jobs::superseded(c, key_id)?.is_some() { return Err(SyncError(super::jobs::SUPERSEDED.into())); }
                if condemn && text.contains("unauthorized") {
                    crate::identity::write_status(c, key_id, 2, &sql_time(now), true, false)?;
                }
                record_sync_error(c, key_id, &text, &creds)
            }).await?;
            Ok::<_, SyncError>(Err(Failure { error, raised: false }))
        }
    };

    // #get_balances: the account, then the positions. A failed request, or an answer that is not JSON, ends it there
    // (a failure the venue returned is its word on the key, `condemn`; a transport failure is not). Both answers are
    // then validated whole, the account first, as 2.x raises only once it uses them.
    let cash = venue.read(false, "/v2/account", vec![], MAX_ACCOUNT_BYTES).await;
    // The read's time: its first answer's (the cash), the earliest of its requests, before the quotes and prices.
    let received = clock.now();
    let cash = match cash.value.map_err(venue_failure) {
        Err((text, raised)) => return fail(text, !raised).await,
        Ok(body) => match parsed(body, account).await { Ok(checked) => checked, Err((text, raised)) => return fail(text, !raised).await },
    };
    let held = match venue.read(false, "/v2/positions", vec![], MAX_LIST_BYTES).await.value.map_err(venue_failure) {
        Err((text, raised)) => return fail(text, !raised).await,
        Ok(body) => match parsed(body, balance_positions).await { Ok(checked) => checked, Err((text, raised)) => return fail(text, !raised).await },
    };
    let (cash, held) = match (cash, held) {
        (Ok(cash), Ok(held)) => (cash, held),
        (Err(why), _) | (_, Err(why)) => return fail(why, false).await,
    };
    let (held, skipped) = match complete_balances_skipping(&catalog, cash, held) {
        Ok((rows, mut skipped)) => {
            // A short (a mapped position below zero) is no complete read: recorded with it (identity only).
            for (id, free, locked) in &rows { if (free + locked) < BigDec::zero() { skipped.push(format!("asset {id}")); } }
            (rows.into_iter().filter(|(_, free, locked)| (free + locked).is_positive()).collect::<Vec<_>>(), skipped)
        }
        Err(why) => return fail(why, false).await,
    };
    // Recorded with the read's last commit, cleared by a read that skipped none.
    let at = clock.now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let record = vec![(format!("rust_sync.skipped:{key_id}"), (!skipped.is_empty()).then(|| serde_json::json!({ "codes": skipped, "at": at }).to_string()))];

    let ids: Vec<i64> = held.iter().map(|(id, _, _)| *id).collect();
    let assets = Arc::new(phase(db, move |c| assets(c, &ids)).await?);

    // The venue's own quotes for stocks; a failure there sends the stocks to the market source with everything else.
    let mut fresh: HashMap<String, Price> = HashMap::new();
    let mut errors: Vec<String> = vec![];
    let mut symbols: Vec<String> = assets.iter().filter(|a| a.category.as_deref() == Some("Stock")).filter_map(|a| a.symbol.clone()).collect();
    symbols.sort_unstable();
    symbols.dedup();
    if !symbols.is_empty() {
        let read = match venue.read(true, SNAPSHOTS_PATH, vec![("symbols", symbols.join(","))], MAX_LIST_BYTES).await.value.map_err(venue_failure) {
            Err(failure) => Err(failure),
            Ok(body) => parsed(body, move |text| snapshot_prices(text, &symbols)).await,
        };
        match read {
            Ok(prices) => {
                for a in assets.iter().filter(|a| a.category.as_deref() == Some("Stock")) {
                    if let Some(price) = a.symbol.as_ref().and_then(|s| prices.get(s)) { fresh.insert(a.external_id.clone(), Price::Decimal(price.clone())); }
                }
            }
            Err((text, true)) => return fail(text, false).await,
            Err((text, false)) => errors.push(text),
        }
    }
    match finish(db, version, &catalog, held, assets, fresh, errors, prices, key_id, clock, step, record, &[], received).await? {
        Ok(summary) => Ok(Ok(summary)),
        Err(why) => fail(why, false).await,
    }
}

/// GET /api/v3/account with `omitZeroBalances`: Exchanges::Binance#get_balances.
pub const BINANCE_ACCOUNT_PATH: &str = "/api/v3/account";
/// What a Binance account answer may hold: one entry per asset held (a few hundred at most), and its permissions.
pub const MAX_BINANCE_ACCOUNT_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_BINANCE_ACCOUNT_NODES: usize = 300_000;

/// One balance sync of one Binance or Binance.US key, as AccountBalance::SyncJob runs it for that key: `transport`
/// reaches the venue (through the configured proxy, `jobs`), the key's exchange type picks the host. Read only: one
/// signed GET. What it writes and when is the Alpaca sync's (`sync`): nothing until the answer is read whole and every
/// number in it checked; a failure records the venue's text, and Binance's invalid-key words mark the key incorrect.
pub async fn sync_binance<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials, clock: &dyn Clock)
                                        -> Result<Result<Summary, Failure>, SyncError> {
    let version = super::capture_bound_version(db, key_id, credentials).await?;
    let host = |t: &str| binance::host(t).map(|(base, _)| base.to_string());
    sync_binance_captured(db, transport, &host, prices, key_id, credentials, clock, &version).await
}

/// `host`: the base URL for the key's exchange type (`Connect::binance_base`).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn sync_binance_captured<T: Transport>(db: &Db, transport: T, host: &dyn Fn(&str) -> Option<String>, prices: &dyn PriceSource, key_id: i64,
                                                        credentials: &Credentials, clock: &dyn Clock, version: &crate::engine::model::CredentialVersion)
                                                        -> Result<Result<Summary, Failure>, SyncError> {
    let (secret, now) = (credentials.secret.clone(), clock.now());
    let read = move |exchange_type: String| async move {
        let base = host(&exchange_type).ok_or_else(|| SyncError(format!("api key {key_id} is not a Binance key")))?;
        let venue = binance::BinanceVenue::new(transport, &base, &secret).background();
        let query = vec![("omitZeroBalances", "true".to_string()), ("recvWindow", binance::READ_RECV_WINDOW.to_string())];
        Ok(venue.signed_get(BINANCE_ACCOUNT_PATH, query, now, MAX_BINANCE_ACCOUNT_BYTES).await)
    };
    // #handle_api_key_failure then #record_failure: Binance's invalid-key words condemn the key; nothing else does.
    let venue = VenueBalances { kept: None, names: binance_names, record: None, types: &[binance::BINANCE, binance::BINANCE_US], failure_text: binance::error_message, condemns: |_, messages| messages.iter().any(|m| binance::condemns(m)),
                                held: |text, names, ids| binance_held(text, names, ids).map(|held| held.map_err(|why| (why, vec![]))) };
    sync_venue(db, version, prices, key_id, credentials, clock, venue, read).await
}

/// What KuCoin's trade-account answer may hold: one row per currency held.
pub const KUCOIN_ACCOUNTS_PATH: &str = "/api/v1/accounts";
/// A UTA's unified account (D-KUCOIN-UTA-BALANCES).
pub const KUCOIN_UTA_BALANCE_PATH: &str = "/api/ua/v2/unified/account/balance";

/// One balance sync of one KuCoin key, as AccountBalance::SyncJob runs it for that key: Exchanges::Kucoin#get_balances
/// (the classic `trade` account, as 2.x reads it; an HF account's `trade_hf`) then AccountBalance::Sync. Read only: one signed GET. A failure records
/// the venue's text; KuCoin's invalid-key words mark the key incorrect unless they name a missing permission
/// (ApiKeyFailureHandling#failure_reason).
pub async fn sync_kucoin<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials, clock: &dyn Clock)
                                       -> Result<Result<Summary, Failure>, SyncError> {
    let version = super::capture_bound_version(db, key_id, credentials).await?;
    sync_kucoin_captured(db, transport, prices, key_id, credentials, clock, &version).await
}

pub(crate) async fn sync_kucoin_captured<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials,
                                                       clock: &dyn Clock, version: &crate::engine::model::CredentialVersion)
                                                       -> Result<Result<Summary, Failure>, SyncError> {
    use crate::venue::kucoin::{KucoinVenue, KUCOIN, URL};
    let captured = version.clone();
    let seen: Arc<std::sync::Mutex<Option<crate::venue::kucoin_account::AccountMode>>> = Default::default();
    let saw = seen.clone();
    let read = move |_: String| async move {
        use crate::venue::kucoin_account::AccountMode;
        let venue = KucoinVenue::new(transport, URL).with_account_context(captured, crate::venue::kucoin_account::Resolver::shared());
        if let Ok(mode) = venue.account_mode().await { *saw.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(mode); }
        // D-KUCOIN-HF-LEDGER: an HF account's funds are its trade_hf account's; a UTA's its unified account's
        // (D-KUCOIN-UTA-BALANCES). No detection is refused.
        let kind = match venue.account_mode().await {
            Ok(AccountMode::ClassicLf) => "trade",
            Ok(AccountMode::ClassicHf) => "trade_hf",
            Ok(AccountMode::Uta) => return Ok(venue.read_text_in_order(KUCOIN_UTA_BALANCE_PATH, vec![], MAX_BINANCE_ACCOUNT_BYTES).await),
            Err(e) => return Ok(Err(e.message())),
        };
        Ok(venue.read_text(KUCOIN_ACCOUNTS_PATH, vec![("type", kind.to_string())], MAX_BINANCE_ACCOUNT_BYTES).await)
    };
    let venue = VenueBalances { kept: Some(kucoin_kept), names: binance_names, record: None, types: &[KUCOIN], failure_text: str::to_string, condemns: |venue, text| condemns(&crate::engine::venue_rules::KUCOIN, venue, text), held: kucoin_held };
    let out = sync_venue(db, version, prices, key_id, credentials, clock, venue, read).await?;
    // UTA r2.2: the mode this sync detected is recorded on a managed history (HF, UTA, or marked), whatever the read did.
    let mode = *seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(mode) = mode {
        let now = clock.now();
        super::commit_for(db, version, move |c| {
            // A reader its account no longer reads with writes nothing, its mode observation included.
            if super::jobs::superseded(c, key_id)?.is_some() { return Ok(()); }
            let key = super::load_key_of(c, key_id, &[KUCOIN])?;
            if mode != crate::venue::kucoin_account::AccountMode::ClassicLf || super::kucoin_hf::enabled(c, &key.scope)? { super::kucoin_hf::observe_mode(c, &key, mode, now)?; }
            Ok(())
        }).await?;
    }
    Ok(out)
}

/// One balance sync of one Bitvavo key, as AccountBalance::SyncJob runs it for that key: Exchanges::Bitvavo#get_balances
/// (GET /v2/balance) then AccountBalance::Sync. Read only: one signed GET. A failure records the venue's text; Bitvavo's
/// invalid-key words mark the key incorrect unless they name a missing permission (307/310/311/312).
pub async fn sync_bitvavo<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials, clock: &dyn Clock)
                                        -> Result<Result<Summary, Failure>, SyncError> {
    let version = super::capture_bound_version(db, key_id, credentials).await?;
    sync_bitvavo_captured(db, transport, prices, key_id, credentials, clock, &version).await
}

pub(crate) async fn sync_bitvavo_captured<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials,
                                                        clock: &dyn Clock, version: &crate::engine::model::CredentialVersion)
                                                        -> Result<Result<Summary, Failure>, SyncError> {
    use crate::venue::bitvavo::{BitvavoVenue, BALANCE_PATH, BITVAVO, URL};
    let read = move |_: String| async move { Ok(BitvavoVenue::new(transport, URL).read_text(BALANCE_PATH, vec![], MAX_BINANCE_ACCOUNT_BYTES).await) };
    let venue = VenueBalances { kept: None, names: binance_names, record: None, types: &[BITVAVO], failure_text: str::to_string, condemns: |venue, text| condemns(&crate::engine::venue_rules::BITVAVO, venue, text), held: bitvavo_held };
    sync_venue(db, version, prices, key_id, credentials, clock, venue, read).await
}

/// One balance sync of one MEXC key, as AccountBalance::SyncJob runs it for that key: Exchanges::Mexc#get_balances (GET
/// /api/v3/account, the gem's recvWindow) then AccountBalance::Sync. Read only: one signed GET. A failure records
/// #parse_error_message's text; MEXC's invalid-key words mark the key incorrect unless they name a missing permission.
pub async fn sync_mexc<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials, clock: &dyn Clock)
                                     -> Result<Result<Summary, Failure>, SyncError> {
    let version = super::capture_bound_version(db, key_id, credentials).await?;
    sync_mexc_captured(db, transport, prices, key_id, credentials, clock, &version).await
}

pub(crate) async fn sync_mexc_captured<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials,
                                                     clock: &dyn Clock, version: &crate::engine::model::CredentialVersion)
                                                     -> Result<Result<Summary, Failure>, SyncError> {
    use crate::venue::mexc::{MexcVenue, ACCOUNT_PATH, MEXC, RECV_WINDOW, URL};
    let (secret, now) = (credentials.secret.clone(), clock.now());
    let read = move |_: String| async move {
        let venue = MexcVenue::new(transport, URL, &secret);
        Ok(venue.read_text(&venue.signed("GET", ACCOUNT_PATH, vec![("recvWindow", RECV_WINDOW.to_string())], now), MAX_BINANCE_ACCOUNT_BYTES).await)
    };
    // The account answer is Binance's shape (`binance_held`).
    let venue = VenueBalances { kept: None, names: binance_names, record: None, types: &[MEXC], failure_text: binance::error_message, condemns: |venue, text| condemns(&crate::engine::venue_rules::MEXC, venue, text),
                                held: |text, names, ids| binance_held(text, names, ids).map(|held| held.map_err(|why| (why, vec![]))) };
    sync_venue(db, version, prices, key_id, credentials, clock, venue, read).await
}

pub async fn sync_bitrue<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials, clock: &dyn Clock)
                                     -> Result<Result<Summary, Failure>, SyncError> {
    let version = super::capture_bound_version(db, key_id, credentials).await?;
    sync_bitrue_captured(db, transport, prices, key_id, credentials, clock, &version).await
}

pub(crate) async fn sync_bitrue_captured<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials,
                                                     clock: &dyn Clock, version: &crate::engine::model::CredentialVersion)
                                                     -> Result<Result<Summary, Failure>, SyncError> {
    use crate::venue::bitrue::{BitrueVenue, ACCOUNT_PATH, BITRUE, RECV_WINDOW, URL};
    let (secret, now) = (credentials.secret.clone(), clock.now());
    let read = move |_: String| async move {
        let venue = BitrueVenue::new(transport, URL, &secret);
        Ok(venue.read_text(&venue.signed("GET", ACCOUNT_PATH, vec![("recvWindow", RECV_WINDOW.to_string())], now), MAX_BINANCE_ACCOUNT_BYTES).await)
    };
    // The account answer is Binance's shape (`binance_held`).
    let venue = VenueBalances { kept: None, names: binance_names, record: None, types: &[BITRUE], failure_text: binance::error_message, condemns: |venue, text| condemns(&crate::engine::venue_rules::BITRUE, venue, text),
                                held: |text, names, ids| account_held(text, names, ids, str::to_uppercase).map(|held| held.map_err(|why| (why, vec![]))) };
    sync_venue(db, version, prices, key_id, credentials, clock, venue, read).await
}

pub async fn sync_bingx<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials, clock: &dyn Clock)
                                     -> Result<Result<Summary, Failure>, SyncError> {
    let version = super::capture_bound_version(db, key_id, credentials).await?;
    sync_bingx_captured(db, transport, prices, key_id, credentials, clock, &version).await
}

pub(crate) async fn sync_bingx_captured<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials,
                                                     clock: &dyn Clock, version: &crate::engine::model::CredentialVersion)
                                                     -> Result<Result<Summary, Failure>, SyncError> {
    use crate::venue::bingx::{BingxVenue, ACCOUNT_PATH, BINGX, URL};
    let (secret, now) = (credentials.secret.clone(), clock.now());
    let read = move |_: String| async move {
        let venue = BingxVenue::new(transport, URL, &secret);
        Ok(venue.read_text(&venue.signed("GET", ACCOUNT_PATH, vec![], now), MAX_BINANCE_ACCOUNT_BYTES).await)
    };
    // The account answer is Binance's shape (`binance_held`).
    let venue = VenueBalances { kept: None, names: binance_names, record: None, types: &[BINGX], failure_text: binance::error_message, condemns: |venue, text| condemns(&crate::engine::venue_rules::BINGX, venue, text),
                                held: |text, names, ids| {
        let node = wire::read(text, &mut Budget(MAX_BINANCE_ACCOUNT_NODES), None).map_err(|r| Unread::refused(r, "an account"))?;
        let Ok(raw) = Raw::from_node(&node) else { return Ok(Err(("unreadable account".into(), vec![]))) };
        if crate::venue::bingx::code(&raw.value) != Some(0) { return Ok(Err(read_by_key(raw.value["msg"].as_str().unwrap_or("unreadable BingX account").into()))); }
        let Some(data) = raw.member("data") else { return Ok(Err(("KeyError: Key path data not found".into(), vec![]))) };
        binance_held(&data.text(), names, ids).map(|held| held.map_err(|why| (why, vec![])))
    } };
    sync_venue(db, version, prices, key_id, credentials, clock, venue, read).await
}

pub async fn sync_okx<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials, clock: &dyn Clock)
                                    -> Result<Result<Summary, Failure>, SyncError> {
    let version = super::capture_bound_version(db, key_id, credentials).await?;
    sync_okx_captured(db, transport, prices, key_id, credentials, clock, &version).await
}

/// PLAN-okx D9: an OKX key's holdings are its trading account (GET /api/v5/account/balance) and its funding account (GET
/// /api/v5/asset/balances, where deposits land): trading cash (`trading_holdings`), funding `availBal` free and `frozenBal`
/// locked, summed per currency. Both reads
/// must succeed: the first failure is the sync's, and nothing is written from half the account.
pub(crate) async fn sync_okx_captured<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials,
                                                    clock: &dyn Clock, version: &crate::engine::model::CredentialVersion)
                                                    -> Result<Result<Summary, Failure>, SyncError> {
    use crate::venue::okx::{OkxVenue, BALANCE_PATH, FUNDING_BALANCE_PATH, FUNDING_BILLS_PATH, OKX};
    let base = crate::venue::okx::base(credentials.okx_region);
    let read = move |_: String| async move {
        let venue = OkxVenue::new(transport, base);
        let read = |path: &'static str, query: Vec<(&'static str, String)>| venue.read_text(path, query, MAX_BINANCE_ACCOUNT_BYTES);
        // PLAN-okx B7: a transfer between the two accounts while they are read would count it twice or not at all. The
        // funding account is read on both sides of the trading one, and every transfer is a funding bill, so the snapshot is
        // kept only when neither the funding balances nor the newest bill moved (a few tries).
        for _ in 0..3 {
            let before = match read(FUNDING_BILLS_PATH, vec![("limit", "1".into())]).await { Ok(t) => okx_newest_bill(&t), Err(why) => return Ok(Err(why)) };
            let funding = match read(FUNDING_BALANCE_PATH, vec![]).await { Ok(t) => t, Err(why) => return Ok(Err(why)) };
            let trading = match read(BALANCE_PATH, vec![]).await { Ok(t) => t, Err(why) => return Ok(Err(why)) };
            let again = match read(FUNDING_BALANCE_PATH, vec![]).await { Ok(t) => t, Err(why) => return Ok(Err(why)) };
            let after = match read(FUNDING_BILLS_PATH, vec![("limit", "1".into())]).await { Ok(t) => okx_newest_bill(&t), Err(why) => return Ok(Err(why)) };
            // A refused read is the sync's failure as OKX words it (`okx_held`), never a retry.
            let refused = serde_json::from_str::<Value>(&funding).ok().is_some_and(|v| v["code"].as_str().is_some_and(|c| c != "0"));
            if refused || (before.is_some() && before == after && okx_funding_same(&funding, &again)) {
                return Ok(Ok(format!("{{\"trading\":{trading},\"funding\":{funding}}}")));
            }
        }
        Ok(Err("OKX balances kept moving between the trading and funding accounts while read".into()))
    };
    let venue = VenueBalances { kept: None, names: binance_names, record: None, types: &[OKX], failure_text: str::to_string,
                                condemns: |venue, text| condemns(&crate::engine::venue_rules::OKX, venue, text), held: okx_held };
    sync_venue(db, version, prices, key_id, credentials, clock, venue, read).await
}

/// Whether two funding reads hold the same balances (unreadable is never the same).
fn okx_funding_same(a: &str, b: &str) -> bool {
    let rows = |t: &str| serde_json::from_str::<Value>(t).ok().and_then(|v| crate::venue::okx::funding_balances(&v).ok());
    matches!((rows(a), rows(b)), (Some(a), Some(b)) if a == b)
}

/// The newest funding bill's id of a GET /api/v5/asset/bills?limit=1 answer ("" for an account without one); None unreadable.
fn okx_newest_bill(text: &str) -> Option<String> {
    let v: Value = serde_json::from_str(text).ok()?;
    if v["code"].as_str() != Some("0") { return None; }
    match v["data"].as_array()?.first() { None => Some(String::new()), Some(row) => row["billId"].as_str().map(str::to_string) }
}

/// The two OKX answers `sync_okx_captured` joins: each envelope's code "0" (else the venue's error, read by the key's
/// failure handling), every row's `ccy`, `availBal` and `frozenBal`; a currency naming no listed asset is skipped.
fn okx_held(text: &str, names: &HashMap<String, i64>, asset_ids: &[i64]) -> Result<Result<Vec<Held>, Failed>, Unread> {
    use crate::venue::okx::{funding_balances, trading_holdings};
    let node = wire::read(text, &mut Budget(MAX_BINANCE_ACCOUNT_NODES), None).map_err(|r| Unread::refused(r, "an account"))?;
    let Ok(body) = Raw::from_node(&node) else { return Ok(Err(("unreadable account".into(), vec![]))) };
    let rows = match (trading_holdings(&body.value["trading"]), funding_balances(&body.value["funding"])) {
        (Ok(trading), Ok(funding)) => trading.into_iter().chain(funding),
        (Err(e), _) | (_, Err(e)) => return Ok(Err(read_by_key(e.message()))),
    };
    let mut found: HashMap<i64, (BigDec, BigDec)> = HashMap::new();
    for (ccy, free, locked) in rows {
        let Some(asset) = names.get(&ccy).filter(|id| asset_ids.contains(id)) else { continue };
        let slot = found.entry(*asset).or_insert_with(|| (BigDec::zero(), BigDec::zero()));
        *slot = (&slot.0 + &free, &slot.1 + &locked);
    }
    Ok(Ok(asset_ids.iter().filter_map(|id| found.remove(id).map(|(free, locked)| (*id, free, locked))).filter(holding).collect()))
}

/// One balance sync of one Kraken key, as AccountBalance::SyncJob runs it for that key: Exchanges::Kraken#get_balances (one
/// signed POST BalanceEx) then AccountBalance::Sync. A failure records the venue's first error; Kraken's invalid-key words
/// mark the key incorrect, `EGeneral:Permission denied` does not.
pub async fn sync_kraken<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials, clock: &dyn Clock)
                                       -> Result<Result<Summary, Failure>, SyncError> {
    let version = super::capture_bound_version(db, key_id, credentials).await?;
    sync_kraken_captured(db, transport, prices, key_id, credentials, clock, &version).await
}

pub(crate) async fn sync_kraken_captured<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials,
                                                       clock: &dyn Clock, version: &crate::engine::model::CredentialVersion)
                                                       -> Result<Result<Summary, Failure>, SyncError> {
    use crate::venue::kraken::{KrakenVenue, BALANCE_EX};
    let read = move |_: String| async move { Ok(KrakenVenue::new(transport).read_text(BALANCE_EX, MAX_BINANCE_ACCOUNT_BYTES).await) };
    let venue = VenueBalances { kept: None, names: |c, exchange_id| super::kraken_ledger::KrakenIdentity::load(c, exchange_id), types: &["Exchanges::Kraken"],
                                failure_text: str::to_string, condemns: |venue, text| condemns(&crate::engine::venue_rules::KRAKEN, venue, text),
                                held: |text, names, ids| kraken_read(text, names, ids).map(|read| read.map(|(held, _)| held)),
                                record: Some(("rust_sync.kraken_unresolved", |text, names| kraken_read(text, names, &[]).ok().and_then(Result::ok).map(|(_, codes)| codes).unwrap_or_default())) };
    sync_venue(db, version, prices, key_id, credentials, clock, venue, read).await
}

/// Exchanges::Kraken#get_balances then AccountBalance::Sync's `nonzero`, with the plan's divergences. A missing `error` or
/// `result` is 2.x's KeyError; a non-empty `error` is the venue's failure: its first entry shown, every entry read by the
/// key's failure handling. Each code is named by `KrakenIdentity` (D-KR-2, D-KR-3, D-KR-6: every listing, no availability or
/// exchange-asset filter). Per asset, over every code naming it (D-KR-1; 2.x keeps the last): `free += balance −
/// hold_trade`, `locked += hold_trade` (`.F` is spendable per Kraken's docs). `credit` is a credit line, never a holding. A
/// named code missing either number is 2.x's KeyError; a quantity that is no number fails the sync. Also returned: the
/// codes with a positive balance that name no asset, in the answer's order. The rows come in `asset_ids` order, then by id.
/// The held balances and the positive codes no asset is named by.
type KrakenHeld = (Vec<Held>, Vec<String>);
fn kraken_read(text: &str, names: &super::kraken_ledger::KrakenIdentity, asset_ids: &[i64]) -> Result<Result<KrakenHeld, Failed>, Unread> {
    let node = wire::read(text, &mut Budget(MAX_BINANCE_ACCOUNT_NODES), None).map_err(|r| Unread::refused(r, "an account"))?;
    let Ok(body) = Raw::from_node(&node) else { return Ok(Err(("unreadable account".into(), vec![]))) };
    match body.value.get("error") {
        None | Some(Value::Null) => return Ok(Err(("KeyError: Key path error not found".into(), vec![]))),
        Some(Value::Array(errors)) if !errors.is_empty() => {
            let all: Vec<String> = errors.iter().map(|e| e.as_str().map_or_else(|| e.to_string(), str::to_string)).collect();
            return Ok(Err((all[0].clone(), all)));
        }
        Some(Value::Array(_)) => {}
        Some(_) => return Ok(Err(("unreadable balances".into(), vec![]))),
    }
    let entries = match body.member("result") {
        None => return Ok(Err(("KeyError: Key path result not found".into(), vec![]))),
        Some(Node::Scalar(token)) if token == "null" => return Ok(Err(("KeyError: Key path result not found".into(), vec![]))),
        Some(Node::Object(entries)) => entries,
        Some(_) => return Ok(Err(("unreadable balances".into(), vec![]))),
    };
    let (mut found, mut unresolved): (HashMap<i64, (BigDec, BigDec)>, Vec<String>) = (HashMap::new(), vec![]);
    for (code, entry) in entries {
        let Ok(entry) = Raw::from_node(entry) else { return Ok(Err(("unreadable balance".into(), vec![]))) };
        let quantity = |key: &str| match entry.number(key) {
            _ if entry.value[key].as_str().is_some_and(|s| s.trim().is_empty()) => Err(format!("unreadable {key}: not a plain decimal number")),
            Ok(Some(n)) => Ok(n),
            Ok(None) => Err(format!("KeyError: Key path {key} not found")),
            Err(why) => Err(why),
        };
        // Credit used (a liability BalanceEx reports beside the balance) is no complete read: recorded as skipped with its
        // amount, for the identity checks only.
        if let Some(used) = entry.number("credit_used").ok().flatten().filter(|u| !u.is_zero()) {
            SKIPPED.with(|s| s.borrow_mut().push(format!("{code} credit_used {}", used.to_s_f())));
        }
        let Some(asset) = names.asset_id(code) else {
            // A holding it cannot name is an unresolved code (compared, and the tracker's warning); a debt it cannot name is no
            // complete read, recorded as skipped with its sign (never compared as a code, never a sync warning).
            match entry.number("balance").ok().flatten() {
                Some(b) if b.is_positive() => unresolved.push(code.clone()),
                Some(b) if !b.is_zero() => SKIPPED.with(|s| s.borrow_mut().push(format!("{code} {}", b.to_s_f()))),
                _ => {}
            }
            continue;
        };
        let (balance, hold) = match (quantity("balance"), quantity("hold_trade")) {
            (Ok(balance), Ok(hold)) => (balance, hold),
            (Err(why), _) | (_, Err(why)) => return Ok(Err((why, vec![]))),
        };
        let sum = found.entry(asset).or_insert_with(|| (BigDec::zero(), BigDec::zero()));
        *sum = (&sum.0 + &(&balance - &hold), &sum.1 + &hold);
    }
    let mut order: Vec<i64> = asset_ids.iter().copied().filter(|id| found.contains_key(id)).collect();
    let mut rest: Vec<i64> = found.keys().copied().filter(|id| !asset_ids.contains(id)).collect();
    rest.sort_unstable();
    order.extend(rest);
    let held = order.into_iter().filter_map(|id| found.remove(&id).map(|(free, locked)| (id, free, locked))).filter(holding).collect();
    Ok(Ok((held, unresolved)))
}

/// ApiKeyFailureHandling#failure_reason's :invalid over every message: the venue's invalid-key words, unless any message
/// names a missing permission (:permission wins).
fn condemns(rules: &crate::engine::venue_rules::VenueRules, venue: &str, messages: &[String]) -> bool {
    !messages.iter().any(|m| crate::tracker::import::run::missing_permission(venue, Some(m))) && rules.is_invalid_key(messages)
}

/// A balance read's failure: the text recorded on the key, and the messages its failure handling reads (none: it never
/// condemns the key).
type Failed = (String, Vec<String>);
/// A failure the key's failure handling reads as its one message.
fn read_by_key(text: String) -> Failed { (text.clone(), vec![text]) }

/// A venue's balance read as `sync_venue` runs it (plan VB §1.6): the key's exchange types, the failure text of an answer
/// that failed or is no JSON, whether a failure condemns the key (exchange type, text), and how the answer is read:
/// the held balances, or the failure (`Failed`).
/// `record`: a venue that keeps the codes it could not name (D-KR-6): the `app_configs` key prefix, and how the answer
/// names them; written (or removed when there are none) in the sync's last commit.
/// `kept`: a venue whose answer can name assets whose stored rows stay as they are, and why (`KeptRead`).
struct VenueBalances<N = HashMap<String, i64>> { names: NamesRead<N>, types: &'static [&'static str], failure_text: fn(&str) -> String, condemns: fn(&str, &[String]) -> bool,
                                                 held: HeldRead<N>, record: Option<(&'static str, CodesRead<N>)>, kept: Option<KeptRead<N>> }
/// The assets an answer keeps at their stored rows, with the sync error that names them (D-KUCOIN-UTA-BALANCES).
type KeptRead<N> = fn(&str, &N, &[i64]) -> (Vec<i64>, Option<String>);
/// The codes of a venue's answer that name no asset.
type CodesRead<N> = fn(&str, &N) -> Vec<String>;
/// A venue's answer read into its held balances, or its failure.
type HeldRead<N> = fn(&str, &N, &[i64]) -> Result<Result<Vec<Held>, Failed>, Unread>;
/// How the venue's names (exchange id) map to assets: Exchange#asset_from_symbol (`binance_names`), IBKR's conids, or
/// Kraken's identity.
type NamesRead<N> = fn(&Connection, i64) -> Result<N, SyncError>;

/// One venue's balance sync for one key, as AccountBalance::SyncJob runs it: `read` (given the key's exchange
/// type) sends the one signed GET; nothing is written until its answer is read whole and every number in it checked; then
/// AccountBalance::Sync (`finish`). A failure records the venue's text and, where `condemns`, marks the key incorrect.
#[allow(clippy::too_many_arguments)]
async fn sync_venue<R, N: Send + 'static>(db: &Db, version: &crate::engine::model::CredentialVersion, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials,
                       clock: &dyn Clock, venue: VenueBalances<N>, read: impl FnOnce(String) -> R) -> Result<Result<Summary, Failure>, SyncError>
where R: std::future::Future<Output = Result<Result<String, String>, SyncError>> {
    let (types, names_of) = (venue.types, venue.names);
    let (catalog, names, exchange_type) = phase(db, move |c| {
        let key = super::load_key_of(c, key_id, types)?;
        if key.status != 1 || key.key_type == 1 { return Err(SyncError(format!("api key {key_id} is not a reading key"))); }
        Ok((catalog_for(c, key.user_id, key.exchange_id)?, names_of(c, key.exchange_id)?, key.exchange_type))
    }).await?;
    let condemning = venue.condemns;
    let fail = |(text, messages): Failed| {
        let (creds, now, venue_type) = (credentials.clone(), clock.now(), exchange_type.clone());
        async move {
            let error = super::commit_for(db, version, move |c| {
                if super::jobs::superseded(c, key_id)?.is_some() { return Err(SyncError(super::jobs::SUPERSEDED.into())); }
                if !messages.is_empty() && condemning(&venue_type, &messages) {
                    crate::identity::write_status(c, key_id, 2, &sql_time(now), true, false)?;
                }
                record_sync_error(c, key_id, &text, &creds)
            }).await?;
            Ok::<_, SyncError>(Err(Failure { error, raised: false }))
        }
    };
    // The read's time: no later than its first answer (a read of several requests, KuCoin's mode then its balances, is as
    // old as the earliest), before any price lookup; freshness and comparability read it.
    let received = clock.now();
    let text = match read(exchange_type.clone()).await? {
        Ok(text) => text,
        Err(text) => return fail(read_by_key((venue.failure_text)(&text))).await,
    };
    let (asset_ids, held, record, kept) = (catalog.asset_ids.clone(), venue.held, venue.record, venue.kept);
    let read = tokio::task::spawn_blocking(move || {
        let _ = take_skipped();
        let read = held(&text, &names, &asset_ids);
        let skipped = take_skipped();
        match read {
            Ok(Ok(rows)) => Ok(Ok((rows, record.map(|(prefix, codes)| (prefix, codes(&text, &names))), kept.map(|k| k(&text, &names, &asset_ids)).unwrap_or_default(), skipped))),
            Ok(Err(failure)) => Ok(Err(failure)),
            Err(unread) => Err((unread, text)),
        }
    }).await.unwrap_or_else(|_| Err((Unread::Raised("reading the venue's answer was interrupted".into()), String::new())));
    let (held, record, (kept, kept_error), skipped) = match read {
        Ok(Ok(held)) => held,
        Ok(Err(failed)) => return fail(failed).await,
        // A 2xx body that is not JSON: 2.x's failure is the body itself, read as any failure is.
        Err((Unread::NotJson, body)) => return fail(read_by_key((venue.failure_text)(&body))).await,
        Err((Unread::Raised(why), _)) => return fail((why, vec![])).await,
    };
    let ids: Vec<i64> = held.iter().map(|(id, _, _)| *id).collect();
    let assets = Arc::new(phase(db, move |c| assets(c, &ids)).await?);
    let at = clock.now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let record = record.map(|(prefix, codes)| (format!("{prefix}:{key_id}"), (!codes.is_empty()).then(|| serde_json::json!({ "codes": codes, "at": at }).to_string())));
    let skipped = (format!("rust_sync.skipped:{key_id}"), (!skipped.is_empty()).then(|| serde_json::json!({ "codes": skipped, "at": at }).to_string()));
    match finish(db, version, &catalog, held, assets, HashMap::new(), vec![], prices, key_id, clock, None, record.into_iter().chain([skipped]).collect(), &kept, received).await? {
        // The rows it kept are named after the success commit; a balance sync never clears the error (the ledger does).
        Ok(summary) => {
            if let Some(text) = kept_error {
                let credentials = credentials.clone();
                super::commit_for(db, version, move |c| {
                    // A reader its account no longer reads with writes nothing, this warning included.
                    if super::jobs::superseded(c, key_id)?.is_some() { return Ok(String::new()); }
                    record_sync_error(c, key_id, &text, &credentials)
                }).await?;
            }
            Ok(Ok(summary))
        }
        Err(why) => fail((why, vec![])).await,
    }
}

/// Exchanges::Bitvavo#get_balances then AccountBalance::Sync's `nonzero`: each row's `symbol` (#asset_from_symbol: a row
/// naming no listed asset, or none, is skipped), its `available` and `inOrder` read for the rest (2.x's KeyError when
/// absent), a later row for the same asset winning. A quantity that is no number fails the sync (2.x reads it as 0: the
/// Binance sync's listed divergence). An answer that is not a list is unreadable.
fn bitvavo_held(text: &str, names: &HashMap<String, i64>, asset_ids: &[i64]) -> Result<Result<Vec<Held>, Failed>, Unread> {
    let node = wire::read(text, &mut Budget(MAX_BINANCE_ACCOUNT_NODES), None).map_err(|r| Unread::refused(r, "an account"))?;
    let Node::Array(rows) = node else { return Ok(Err(("unreadable balances".into(), vec![]))) };
    let mut found: HashMap<i64, (BigDec, BigDec)> = HashMap::new();
    let mut seen: HashSet<String> = HashSet::new();
    for row in &rows {
        let Ok(row) = Raw::from_node(row) else { return Ok(Err(("unreadable balance".into(), vec![]))) };
        twice(&mut seen, row.value["symbol"].as_str().and_then(|c| names.get(c)).copied(), row.value["symbol"].as_str().unwrap_or("?"));
        let Some(asset) = row.value["symbol"].as_str().and_then(|c| names.get(c)).filter(|id| asset_ids.contains(id)) else {
            skip(&row, row.value["symbol"].as_str().unwrap_or("?"), &["available", "inOrder"]); continue
        };
        let quantity = |key: &str| match row.number(key) {
            _ if row.value[key].as_str().is_some_and(|s| s.trim().is_empty()) => Err(format!("unreadable {key}: not a plain decimal number")),
            Ok(Some(n)) => Ok(n),
            Ok(None) => Err(format!("KeyError: Key path {key} not found")),
            Err(why) => Err(why),
        };
        let (free, locked) = match (quantity("available"), quantity("inOrder")) {
            (Ok(free), Ok(locked)) => (free, locked),
            (Err(why), _) | (_, Err(why)) => return Ok(Err((why, vec![]))),
        };
        found.insert(*asset, (free, locked));
    }
    Ok(Ok(asset_ids.iter().filter_map(|id| found.remove(id).map(|(free, locked)| (*id, free, locked))).filter(holding).collect()))
}

/// Exchanges::Kucoin#get_balances then AccountBalance::Sync's `nonzero`. Only the success code with `data` means balances,
/// else "Failed to get KuCoin balances: <code> <msg>" (a Failure the key's failure handling reads: `true`). Each row's
/// `currency` must be there; a row naming no listed asset is skipped; `available` and `locked` (before KuCoin's
/// 2026-08-27 rename `holds`) are read for the rest, a later row for the same asset winning. A missing field is 2.x's
/// KeyError; a quantity that is no number fails the sync (2.x reads it as 0: the Binance sync's listed divergence).
fn kucoin_held(text: &str, names: &HashMap<String, i64>, asset_ids: &[i64]) -> Result<Result<Vec<Held>, Failed>, Unread> {
    let node = wire::read(text, &mut Budget(MAX_BINANCE_ACCOUNT_NODES), None).map_err(|r| Unread::refused(r, "an account"))?;
    let Ok(body) = Raw::from_node(&node) else { return Ok(Err(("unreadable account".into(), vec![]))) };
    let part = |v: &Value| match v { Value::Null => None, Value::String(s) => Some(s.clone()), other => Some(other.to_string()) };
    let code = part(&body.value["code"]);
    let rows = match body.member("data") {
        Some(Node::Array(rows)) if code.as_deref() == Some("200000") => rows,
        Some(Node::Scalar(token)) if token != "null" && code.as_deref() == Some("200000") => return Ok(Err(("unreadable balances".into(), vec![]))),
        Some(Node::Object(_)) if code.as_deref() == Some("200000") && body.value["data"]["accountType"] == "UNIFIED" => {
            let rows = match uta_currencies(&body) { Ok(rows) => rows, Err(failed) => return Ok(Err(failed)) };
            let mut found: HashMap<i64, (BigDec, BigDec)> = HashMap::new();
            for (code, held) in rows {
                match (names.get(&code).filter(|id| asset_ids.contains(id)), held) {
                    (Some(id), Some(held)) => { found.insert(*id, held); }
                    (None, Some((free, locked))) if !(&free + &locked).is_zero() => SKIPPED.with(|s| s.borrow_mut().push(code)),
                    // A liability (listed or not): its rows stay as they were, so this read is no complete account.
                    (_, None) => SKIPPED.with(|s| s.borrow_mut().push(code)),
                    _ => {}
                }
            }
            return Ok(Ok(asset_ids.iter().filter_map(|id| found.remove(id).map(|(free, locked)| (*id, free, locked))).filter(holding).collect()));
        }
        Some(Node::Object(_)) if code.as_deref() == Some("200000") => return Ok(Err(("unreadable balances".into(), vec![]))),
        _ => {
            let detail: Vec<String> = [code, part(&body.value["msg"])].into_iter().flatten().collect();
            return Ok(Err(read_by_key(format!("Failed to get KuCoin balances: {}", detail.join(" ")))));
        }
    };
    let mut found: HashMap<i64, (BigDec, BigDec)> = HashMap::new();
    let mut seen: HashSet<String> = HashSet::new();
    for row in rows {
        let Ok(row) = Raw::from_node(row) else { return Ok(Err(("unreadable balance".into(), vec![]))) };
        let Some(currency) = row.value.get("currency").filter(|v| !v.is_null()) else { return Ok(Err(("KeyError: Key path currency not found".into(), vec![]))) };
        twice(&mut seen, currency.as_str().and_then(|c| names.get(c)).copied(), currency.as_str().unwrap_or("?"));
        let Some(asset) = currency.as_str().and_then(|c| names.get(c)).filter(|id| asset_ids.contains(id)) else {
            skip(&row, currency.as_str().unwrap_or("?"), &["available", "locked", "holds", "balance"]); continue
        };
        let quantity = |key: &str| match row.number(key) {
            _ if row.value[key].as_str().is_some_and(|s| s.trim().is_empty()) => Err(format!("unreadable {key}: not a plain decimal number")),
            Ok(Some(n)) => Ok(n),
            Ok(None) => Err(format!("KeyError: Key path {key} not found")),
            Err(why) => Err(why),
        };
        let free = match quantity("available") { Ok(n) => n, Err(why) => return Ok(Err((why, vec![]))) };
        // `balance.fetch('locked') { dig_or_raise('holds') }.to_d`: a present null is nil.to_d, 0.
        let locked = match row.member("locked") {
            Some(Node::Scalar(token)) if token == "null" => BigDec::zero(),
            Some(_) => match quantity("locked") { Ok(n) => n, Err(why) => return Ok(Err((why, vec![]))) },
            None => match quantity("holds") { Ok(n) => n, Err(why) => return Ok(Err((why, vec![]))) },
        };
        found.insert(*asset, (free, locked));
    }
    Ok(Ok(asset_ids.iter().filter_map(|id| found.remove(id).map(|(free, locked)| (*id, free, locked))).filter(holding).collect()))
}

/// D-KUCOIN-UTA-BALANCES: each currency of a UTA's unified account (`data.accounts[].currencies[]`). Holdings are
/// `balance` (free `balance − hold`, locked `hold`), never less a liability; a currency with a liability or a negative
/// balance is a debt (None), which keeps its previous row (UTA r6.2). An unreadable amount, a hold outside
/// `[0, balance]` or a currency listed twice fails the read.
type UtaRow = (String, Option<(BigDec, BigDec)>);
fn uta_currencies(body: &Raw) -> Result<Vec<UtaRow>, Failed> {
    let unreadable = || ("unreadable balances".to_string(), vec![]);
    let data = body.object("data").ok().flatten().ok_or_else(unreadable)?;
    let Some(Node::Array(accounts)) = data.member("accounts") else { return Err(unreadable()) };
    let mut out: Vec<UtaRow> = vec![];
    for account in accounts {
        let account = Raw::from_node(account).map_err(|_| unreadable())?;
        let Some(Node::Array(currencies)) = account.member("currencies") else { return Err(unreadable()) };
        for row in currencies {
            let row = Raw::from_node(row).map_err(|_| unreadable())?;
            let Some(currency) = row.value["currency"].as_str().map(str::to_string) else { return Err(("KeyError: Key path currency not found".into(), vec![])) };
            let quantity = |key: &str| match row.number(key) {
                _ if row.value[key].as_str().is_some_and(|s| s.trim().is_empty()) => Err(format!("unreadable {key}: not a plain decimal number")),
                Ok(Some(n)) => Ok(n),
                Ok(None) => Err(format!("KeyError: Key path {key} not found")),
                Err(why) => Err(why),
            };
            let (balance, hold, liability) = match (quantity("balance"), quantity("hold"), quantity("liability")) {
                (Ok(b), Ok(h), Ok(l)) => (b, h, l),
                (Err(why), _, _) | (_, Err(why), _) | (_, _, Err(why)) => return Err((why, vec![])),
            };
            if out.iter().any(|(c, _)| *c == currency) { return Err((format!("KuCoin lists {currency} twice"), vec![])); }
            let debt = balance < BigDec::zero() || liability.is_positive();
            if !debt && (hold < BigDec::zero() || hold > balance) { return Err((format!("unreadable hold of {currency}"), vec![])); }
            out.push((currency, (!debt).then(|| (&balance - &hold, hold))));
        }
    }
    Ok(out)
}

/// The listed assets a UTA answer shows a debt in, whose rows stay, and the sync error naming every debt (UTA r6.2).
fn kucoin_kept(text: &str, names: &HashMap<String, i64>, asset_ids: &[i64]) -> (Vec<i64>, Option<String>) {
    let Some(Ok(body)) = Raw::parse(text) else { return (vec![], None) };
    if body.value["data"]["accountType"] != "UNIFIED" { return (vec![], None); }
    let Ok(rows) = uta_currencies(&body) else { return (vec![], None) };
    // Every debt is named; only a listed asset has a row to keep.
    let codes: Vec<String> = rows.into_iter().filter(|(_, held)| held.is_none()).map(|(code, _)| code).collect();
    let kept = codes.iter().filter_map(|code| names.get(code).filter(|id| asset_ids.contains(id)).copied()).collect();
    let codes: Vec<&str> = codes.iter().map(String::as_str).collect();
    let error = match codes.as_slice() {
        [] => None,
        [one] => Some(format!("KuCoin shows a debt in {one}. Its last balance is kept until the debt is gone.")),
        many => Some(format!("KuCoin shows a debt in {}. Their last balances are kept until the debts are gone.", many.join(", "))),
    };
    (kept, error)
}

/// One balance sync of one Gemini key, as AccountBalance::SyncJob runs it for that key: Exchanges::Gemini#get_balances
/// (Clients::Gemini#get_raw_balances, one signed POST) then AccountBalance::Sync. A failure records the venue's text;
/// Gemini's invalid-key reasons mark the key incorrect unless they name a missing role (ApiKeyFailureHandling#failure_reason).
pub async fn sync_gemini<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials, clock: &dyn Clock)
                                       -> Result<Result<Summary, Failure>, SyncError> {
    let version = super::capture_bound_version(db, key_id, credentials).await?;
    sync_gemini_captured(db, transport, prices, key_id, credentials, clock, &version).await
}

pub(crate) async fn sync_gemini_captured<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials,
                                                       clock: &dyn Clock, version: &crate::engine::model::CredentialVersion)
                                                       -> Result<Result<Summary, Failure>, SyncError> {
    use crate::venue::gemini::{GeminiVenue, BALANCES, GEMINI, URL};
    let read = move |_: String| async move { Ok(GeminiVenue::new(transport, URL).read_text(BALANCES, vec![], MAX_BINANCE_ACCOUNT_BYTES).await) };
    let venue = VenueBalances { kept: None, names: binance_names, record: None, types: &[GEMINI], failure_text: str::to_string, condemns: |venue, text| condemns(&crate::engine::venue_rules::GEMINI, venue, text), held: gemini_held };
    sync_venue(db, version, prices, key_id, credentials, clock, venue, read).await
}

/// Exchanges::Gemini#get_balances then AccountBalance::Sync's `nonzero`. A null answer is "Failed to get Gemini balances" (a
/// Failure the key's failure handling reads: `true`); anything but a list 2.x cannot walk. Each row's `currency` must be
/// there, upcased to name its asset; a row naming no listed asset is skipped; `available` is free and `amount - available`
/// locked, a later row for the same asset winning. A missing field is 2.x's KeyError; a quantity that is no number fails
/// the sync (2.x reads it as 0: the Binance sync's listed divergence).
fn gemini_held(text: &str, names: &HashMap<String, i64>, asset_ids: &[i64]) -> Result<Result<Vec<Held>, Failed>, Unread> {
    let node = wire::read(text, &mut Budget(MAX_BINANCE_ACCOUNT_NODES), None).map_err(|r| Unread::refused(r, "an account"))?;
    let rows = match &node {
        Node::Array(rows) => rows,
        Node::Scalar(token) if token == "null" => return Ok(Err(read_by_key("Failed to get Gemini balances".into()))),
        _ => return Ok(Err(("unreadable balances".into(), vec![]))),
    };
    let mut found: HashMap<i64, (BigDec, BigDec)> = HashMap::new();
    let mut seen: HashSet<String> = HashSet::new();
    for row in rows {
        let Ok(row) = Raw::from_node(row) else { return Ok(Err(("unreadable balance".into(), vec![]))) };
        let Some(currency) = row.value.get("currency").filter(|v| !v.is_null()) else { return Ok(Err(("KeyError: Key path currency not found".into(), vec![]))) };
        let Some(currency) = currency.as_str() else { return Ok(Err(("unreadable balance currency".into(), vec![]))) };
        twice(&mut seen, names.get(&currency.to_uppercase()).copied(), &currency.to_uppercase());
        let Some(asset) = names.get(&currency.to_uppercase()).filter(|id| asset_ids.contains(id)) else { skip(&row, currency, &["available", "amount"]); continue };
        let quantity = |key: &str| match row.number(key) {
            _ if row.value[key].as_str().is_some_and(|s| s.trim().is_empty()) => Err(format!("unreadable {key}: not a plain decimal number")),
            Ok(Some(n)) => Ok(n),
            Ok(None) => Err(format!("KeyError: Key path {key} not found")),
            Err(why) => Err(why),
        };
        let free = match quantity("available") { Ok(n) => n, Err(why) => return Ok(Err((why, vec![]))) };
        let amount = match quantity("amount") { Ok(n) => n, Err(why) => return Ok(Err((why, vec![]))) };
        found.insert(*asset, (free.clone(), &amount - &free));
    }
    Ok(Ok(asset_ids.iter().filter_map(|id| found.remove(id).map(|(free, locked)| (*id, free, locked))).filter(holding).collect()))
}

/// One balance sync of one Bitget key, as AccountBalance::SyncJob runs it for that key: Exchanges::Bitget#get_balances
/// (GET /api/v2/spot/account/assets) then AccountBalance::Sync. Read only: one signed GET. A failure records the venue's text;
/// Bitget's invalid-key words mark the key incorrect unless they name a missing permission (40014/40025).
pub async fn sync_bitget<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials, clock: &dyn Clock)
                                       -> Result<Result<Summary, Failure>, SyncError> {
    let version = super::capture_bound_version(db, key_id, credentials).await?;
    sync_bitget_captured(db, transport, prices, key_id, credentials, clock, &version).await
}

pub(crate) async fn sync_bitget_captured<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials,
                                                       clock: &dyn Clock, version: &crate::engine::model::CredentialVersion)
                                                       -> Result<Result<Summary, Failure>, SyncError> {
    use crate::venue::bitget::{BitgetVenue, ASSETS_PATH, BITGET, URL};
    let read = move |_: String| async move { Ok(BitgetVenue::new(transport, URL).read_text(ASSETS_PATH, vec![], MAX_BINANCE_ACCOUNT_BYTES).await) };
    let venue = VenueBalances { kept: None, names: binance_names, record: None, types: &[BITGET], failure_text: str::to_string, condemns: |venue, text| condemns(&crate::engine::venue_rules::BITGET, venue, text), held: bitget_held };
    sync_venue(db, version, prices, key_id, credentials, clock, venue, read).await
}

/// Exchanges::Bitget#get_balances then AccountBalance::Sync's `nonzero`. Only the success code (`code.to_s == "00000"`) with
/// `data` means balances, else "Failed to get Bitget balances: <code> <msg>" (a Failure the key's failure handling reads:
/// `true`). Each row's `coin` must be there (as 2.x spells it: AUDIT-bitget S4, ported as is); a row naming no listed asset
/// is skipped; `available` and `frozen` are read for the rest, a later row for the same asset winning (the fiat merchant's
/// `locked` is not read, S5). A missing field is 2.x's KeyError; a quantity that is no number fails the sync (2.x reads it
/// as 0: the Binance sync's listed divergence).
fn bitget_held(text: &str, names: &HashMap<String, i64>, asset_ids: &[i64]) -> Result<Result<Vec<Held>, Failed>, Unread> {
    let node = wire::read(text, &mut Budget(MAX_BINANCE_ACCOUNT_NODES), None).map_err(|r| Unread::refused(r, "an account"))?;
    let Ok(body) = Raw::from_node(&node) else { return Ok(Err(("unreadable account".into(), vec![]))) };
    let part = |v: &Value| match v { Value::Null => None, Value::String(s) => Some(s.clone()), other => Some(other.to_string()) };
    let code = part(&body.value["code"]);
    let rows = match body.member("data") {
        Some(Node::Array(rows)) if code.as_deref() == Some("00000") => rows,
        Some(Node::Scalar(token)) if token == "null" => return Ok(Err(read_by_key(failed_bitget(&body.value)))),
        Some(_) if code.as_deref() == Some("00000") => return Ok(Err(("unreadable balances".into(), vec![]))),
        _ => return Ok(Err(read_by_key(failed_bitget(&body.value)))),
    };
    let mut found: HashMap<i64, (BigDec, BigDec)> = HashMap::new();
    let mut seen: HashSet<String> = HashSet::new();
    for row in rows {
        let Ok(row) = Raw::from_node(row) else { return Ok(Err(("unreadable balance".into(), vec![]))) };
        let Some(coin) = row.value.get("coin").filter(|v| !v.is_null()) else { return Ok(Err(("KeyError: Key path coin not found".into(), vec![]))) };
        twice(&mut seen, coin.as_str().and_then(|c| names.get(c)).copied(), coin.as_str().unwrap_or("?"));
        let Some(asset) = coin.as_str().and_then(|c| names.get(c)).filter(|id| asset_ids.contains(id)) else {
            skip(&row, coin.as_str().unwrap_or("?"), &["available", "frozen", "locked"]); continue
        };
        let quantity = |key: &str| match row.number(key) {
            _ if row.value[key].as_str().is_some_and(|s| s.trim().is_empty()) => Err(format!("unreadable {key}: not a plain decimal number")),
            Ok(Some(n)) => Ok(n),
            Ok(None) => Err(format!("KeyError: Key path {key} not found")),
            Err(why) => Err(why),
        };
        let (free, locked) = match (quantity("available"), quantity("frozen")) {
            (Ok(free), Ok(locked)) => (free, locked),
            (Err(why), _) | (_, Err(why)) => return Ok(Err((why, vec![]))),
        };
        // The merchant `locked` the holding does not count: no complete read of the asset (identity only).
        if row.number("locked").ok().flatten().is_some_and(|n| !n.is_zero()) { skip(&row, coin.as_str().unwrap_or("?"), &["locked"]); }
        found.insert(*asset, (free, locked));
    }
    Ok(Ok(asset_ids.iter().filter_map(|id| found.remove(id).map(|(free, locked)| (*id, free, locked))).filter(holding).collect()))
}

/// Exchanges::Bitget#get_balances' failure: "Failed to get Bitget balances: " and the envelope's code and msg, as present.
fn failed_bitget(body: &Value) -> String {
    let part = |v: &Value| match v { Value::Null => None, Value::String(s) => Some(s.clone()), other => Some(other.to_string()) };
    let detail: Vec<String> = [part(&body["code"]), part(&body["msg"])].into_iter().flatten().collect();
    format!("Failed to get Bitget balances: {}", detail.join(" "))
}

/// One balance sync of one Hyperliquid key, as AccountBalance::SyncJob runs it for that key: Exchanges::Hyperliquid#get_balances
/// (Clients::Hyperliquid#spot_balances: POST /info spotClearinghouseState for the key's address) then AccountBalance::Sync. A
/// failure records the venue's text; "User or API Wallet" marks the key incorrect (ApiKeyFailureHandling#failure_reason).
pub async fn sync_hyperliquid<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials, clock: &dyn Clock)
                                            -> Result<Result<Summary, Failure>, SyncError> {
    let version = super::capture_bound_version(db, key_id, credentials).await?;
    sync_hyperliquid_captured(db, transport, prices, key_id, credentials, clock, &version).await
}

pub(crate) async fn sync_hyperliquid_captured<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials,
                                                            clock: &dyn Clock, version: &crate::engine::model::CredentialVersion)
                                                            -> Result<Result<Summary, Failure>, SyncError> {
    use crate::venue::hyperliquid::{HyperliquidVenue, HYPERLIQUID, URL};
    let user = credentials.key.clone();
    let read = move |_: String| async move {
        let venue = HyperliquidVenue::new(transport, URL, &user);
        Ok(venue.read_text("spotClearinghouseState", vec![("user", Value::from(user.clone()))], MAX_BINANCE_ACCOUNT_BYTES).await)
    };
    let venue = VenueBalances { kept: None, names: binance_names, record: None, types: &[HYPERLIQUID], failure_text: str::to_string, condemns: |venue, text| condemns(&crate::engine::venue_rules::HYPERLIQUID, venue, text),
                                held: hyperliquid_held };
    sync_venue(db, version, prices, key_id, credentials, clock, venue, read).await
}

/// Exchanges::Hyperliquid#get_balances then AccountBalance::Sync's `nonzero`: `data['balances'] || []`, each row's `coin`
/// naming its asset (#asset_from_symbol: a row naming none is skipped), free = total - hold and hold locked (an absent total
/// or hold is 0), a later row for the same asset winning. A quantity that is no number fails the sync (2.x reads it as 0:
/// the Binance sync's listed divergence). An answer 2.x cannot walk (not an object, balances that are no list of objects)
/// raises there; here it fails the sync.
fn hyperliquid_held(text: &str, names: &HashMap<String, i64>, asset_ids: &[i64]) -> Result<Result<Vec<Held>, Failed>, Unread> {
    let node = wire::read(text, &mut Budget(MAX_BINANCE_ACCOUNT_NODES), None).map_err(|r| Unread::refused(r, "an account"))?;
    let Ok(body) = Raw::from_node(&node) else { return Ok(Err(("unreadable balances".into(), vec![]))) };
    let rows = match body.member("balances") {
        None => vec![],
        Some(Node::Scalar(token)) if token == "null" => vec![],
        Some(Node::Array(rows)) => rows.clone(),
        Some(_) => return Ok(Err(("unreadable balances".into(), vec![]))),
    };
    let mut found: HashMap<i64, (BigDec, BigDec)> = HashMap::new();
    let mut seen: HashSet<String> = HashSet::new();
    for row in &rows {
        let Ok(row) = Raw::from_node(row) else { return Ok(Err(("unreadable balance".into(), vec![]))) };
        twice(&mut seen, row.value["coin"].as_str().and_then(|c| names.get(c)).copied(), row.value["coin"].as_str().unwrap_or("?"));
        let Some(asset) = row.value["coin"].as_str().and_then(|c| names.get(c)).filter(|id| asset_ids.contains(id)) else {
            skip(&row, row.value["coin"].as_str().unwrap_or("?"), &["total", "hold"]); continue
        };
        let quantity = |key: &str| match row.number(key) {
            _ if row.value[key].as_str().is_some_and(|s| s.trim().is_empty()) => Err(format!("unreadable {key}: not a plain decimal number")),
            Ok(n) => Ok(n.unwrap_or_else(BigDec::zero)),
            Err(why) => Err(why),
        };
        let (total, hold) = match (quantity("total"), quantity("hold")) {
            (Ok(total), Ok(hold)) => (total, hold),
            (Err(why), _) | (_, Err(why)) => return Ok(Err((why, vec![]))),
        };
        found.insert(*asset, (&total - &hold, hold));
    }
    Ok(Ok(asset_ids.iter().filter_map(|id| found.remove(id).map(|(free, locked)| (*id, free, locked))).filter(holding).collect()))
}

/// Exchange#asset_from_symbol: the venue's available tickers in id order, each naming its base asset and then its quote
/// asset by the ticker's own spelling; the first ticker to name a symbol wins it.
fn binance_names(c: &Connection, exchange_id: i64) -> Result<HashMap<String, i64>, SyncError> {
    let mut s = c.prepare("SELECT base, base_asset_id, quote, quote_asset_id FROM tickers WHERE exchange_id = ?1 AND available = 1 ORDER BY id")?;
    let rows = s.query_map([exchange_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?)))?.collect::<Result<Vec<_>, _>>()?;
    let mut names = HashMap::new();
    for (base, base_id, quote, quote_id) in rows {
        names.entry(base).or_insert(base_id);
        names.entry(quote).or_insert(quote_id);
    }
    Ok(names)
}

/// One held asset: its id, free and locked quantities.
type Held = (i64, BigDec, BigDec);

/// Exchanges::Binance#get_balances then AccountBalance::Sync's `nonzero`: per asset the venue lists, its free and locked
/// quantities (a later entry for the same asset wins), in the order of `asset_ids`, only those holding something. An
/// entry whose symbol names no listed asset is not a balance. A missing `balances` or a missing quantity is 2.x's
/// KeyError; a quantity that is no number, blank and whitespace included, fails the sync (2.x reads it as 0 and
/// deletes the stored balance: a listed divergence, D2b ruling Q10).
fn binance_held(text: &str, names: &HashMap<String, i64>, asset_ids: &[i64]) -> Result<Result<Vec<Held>, String>, Unread> {
    account_held(text, names, asset_ids, str::to_string)
}

fn account_held(text: &str, names: &HashMap<String, i64>, asset_ids: &[i64], code: impl Fn(&str) -> String) -> Result<Result<Vec<Held>, String>, Unread> {
    let node = wire::read(text, &mut Budget(MAX_BINANCE_ACCOUNT_NODES), None).map_err(|r| Unread::refused(r, "an account"))?;
    let Ok(account) = Raw::from_node(&node) else { return Ok(Err("unreadable account".into())) };
    let entries = match account.member("balances") {
        None => return Ok(Err("KeyError: Key path balances not found".into())),
        Some(Node::Scalar(token)) if token == "null" => return Ok(Err("KeyError: Key path balances not found".into())),
        Some(Node::Array(entries)) => entries,
        Some(_) => return Ok(Err("unreadable balances".into())),
    };
    let mut found: HashMap<i64, (BigDec, BigDec)> = HashMap::new();
    let mut seen: HashSet<String> = HashSet::new();
    for entry in entries {
        let Ok(entry) = Raw::from_node(entry) else { return Ok(Err("unreadable balance".into())) };
        twice(&mut seen, entry.value["asset"].as_str().and_then(|a| names.get(&code(a))).copied(), entry.value["asset"].as_str().unwrap_or("?"));
        let Some(asset) = entry.value["asset"].as_str().and_then(|a| names.get(&code(a))).filter(|id| asset_ids.contains(id)) else {
            skip(&entry, entry.value["asset"].as_str().unwrap_or("?"), &["free", "locked"]); continue
        };
        // number::json reads a blank string as 0 (String#to_d, which the Alpaca sync matches); here it is no number.
        let quantity = |key: &str| match entry.number(key) {
            _ if entry.value[key].as_str().is_some_and(|s| s.trim().is_empty()) => Err(format!("unreadable {key}: not a plain decimal number")),
            Ok(Some(n)) => Ok(n),
            Ok(None) => Err(format!("KeyError: Key path {key} not found")),
            Err(why) => Err(why),
        };
        let free = match quantity("free") { Ok(n) => n, Err(why) => return Ok(Err(why)) };
        let locked = match quantity("locked") { Ok(n) => n, Err(why) => return Ok(Err(why)) };
        found.insert(*asset, (free, locked));
    }
    Ok(Ok(asset_ids.iter().filter_map(|id| found.remove(id).map(|(free, locked)| (*id, free, locked))).filter(holding).collect()))
}

/// Utilities::Currency#fiat?'s asset half: the first asset by that symbol is of category Currency.
fn first_asset_is_currency(c: &Connection, symbol: &str) -> Result<bool, SyncError> {
    Ok(c.query_row("SELECT category FROM assets WHERE symbol = ?1 ORDER BY id LIMIT 1", [symbol], |r| r.get::<_, Option<String>>(0)).optional()?.flatten().as_deref() == Some("Currency"))
}

/// Utilities::Currency#fiat_to_fiat_rate into USD over MarketData.get_exchange_rates' `data`: both currencies' BTC-based
/// `value` read as Floats, both positive, USD's over the currency's; then `to_d` (Float#to_d). None where 2.x has a
/// Failure.
/// Err: a rate `to_f` refuses, named (the sync stops there rather than leave the cash at a stale price).
fn fiat_rate(rates: &Value, symbol: &str) -> Result<Option<BigDec>, String> {
    let value = |currency: &str| crate::jobs::data_api::to_f(&rates[currency]["value"]).map_err(|why| format!("unreadable exchange rate for {currency}: {why}"));
    let (Some(from), Some(to)) = (value(&symbol.to_lowercase())?, value("usd")?) else { return Ok(None) };
    if !(from > 0.0 && to > 0.0) { return Ok(None); }
    Ok(BigDec::from_f64(to / from).ok())
}

/// AccountBalance::Sync#sync! from the venue's balances on: other cash at its exchange rate, the market's prices, the
/// checks, then the set in one transaction (its rows, what is gone, the key's clock). `fresh` holds the venue's own quotes
/// (Alpaca's stocks), `errors` why some could not be read. `Ok(Err(text))`: the sync fails with `text`, nothing written.
/// `records`: `app_configs` rows the last commit sets to their value, or removes (None). `kept`: assets whose stored
/// rows stay as they are, never gone.
#[allow(clippy::too_many_arguments)]
async fn finish(db: &Db, version: &crate::engine::model::CredentialVersion, catalog: &Catalog, held: Vec<Held>, assets: Arc<Vec<Asset>>,
                mut fresh: HashMap<String, Price>, mut errors: Vec<String>, prices: &dyn PriceSource, key_id: i64, clock: &dyn Clock, step: Option<&BalanceStep<'_>>,
                records: Vec<(String, Option<String>)>, kept: &[i64], read_at: DateTime<Utc>) -> Result<Result<Summary, String>, SyncError> {
    // Cash is decided by category, never by symbol, and wins over every feed: a dollar is worth a dollar.
    // Other cash is converted at the market API's exchange rates (cash_prices_for); a currency with no rate is left out
    // and goes stale or unpriced, never to the coin market (where 2.x sends it: `usd` and `eur` are coin ids there too).
    let cash = |a: &Asset| a.category.as_deref().is_some_and(|c| CASH_CATEGORIES.contains(&c));
    let mut rated: HashMap<String, Price> = HashMap::new();
    for a in assets.iter().filter(|a| cash(a) && a.symbol.as_deref() != Some("USD")) {
        let Some(symbol) = a.symbol.as_deref().map(str::to_uppercase) else { continue };
        if let Some(Price::Decimal(rate)) = rated.get(&symbol) { fresh.insert(a.external_id.clone(), Price::Decimal(rate.clone())); continue; }
        let fiat = { let s = symbol.clone(); phase(db, move |c| first_asset_is_currency(c, &s)).await? } || crate::figures::totals::FIAT_SYMBOLS.contains(&symbol.as_str());
        if !fiat { continue; }
        // Utilities::Currency.exchange_rate: a rate computed within the last 12 hours is used as it is.
        if let Some(rate) = prices.rate_cache().and_then(|cache| cache.get(&symbol, clock.now())) {
            rated.insert(symbol, Price::Decimal(rate.clone()));
            fresh.insert(a.external_id.clone(), Price::Decimal(rate));
            continue;
        }
        match prices.exchange_rates(clock.now()).await {
            Ok(rates) => if let Some(rate) = match fiat_rate(&rates, &symbol) { Ok(rate) => rate, Err(refused) => return Ok(Err(refused)) } {
                if let Some(cache) = prices.rate_cache() { cache.put(&symbol, rate.clone(), clock.now()); }
                rated.insert(symbol, Price::Decimal(rate.clone()));
                fresh.insert(a.external_id.clone(), Price::Decimal(rate));
            },
            Err(ApiError::Transient(text)) => return Ok(Err(format!("Client::TransientNetworkError: {text}"))),
            Err(ApiError::Refused(text)) => return Ok(Err(text)),
            Err(ApiError::Failed { .. }) => {}
        }
    }
    let mut remaining: Vec<String> = vec![];
    for a in assets.iter().filter(|a| !cash(a) && !fresh.contains_key(&a.external_id)) {
        if !remaining.contains(&a.external_id) { remaining.push(a.external_id.clone()); }
    }
    if !remaining.is_empty() {
        match prices.prices(&remaining, "usd").await {
            Ok(found) => { for (id, p) in found { fresh.entry(id).or_insert(Price::Float(p)); } }
            // 2.x's client raises on a transport failure a retry could fix, and the job records it and stops.
            Err(ApiError::Transient(text)) => return Ok(Err(format!("Client::TransientNetworkError: {text}"))),
            // A price the engine will not read: the sync stops and says which, rather than go on at the last prices.
            Err(ApiError::Refused(text)) => return Ok(Err(text)),
            // Any other failure: hosted 2.x has no CoinGecko key to fall to, and goes on with its last prices.
            Err(ApiError::Failed { .. }) => errors.push(NO_PROVIDER.into()),
        }
    }
    // D-VENUE-PRICE-FALLBACK (Rust only): what the provider left unpriced, the venue's own prices are asked for (other
    // cash at the ECB's rate). Never a provider's price replaced; nothing it returns fails the sync.
    if let Some(venue) = prices.venue_quotes() {
        let wanted: Vec<super::venue_quotes::Wanted> = assets.iter()
            .filter(|a| !fresh.contains_key(&a.external_id) && a.symbol.as_deref() != Some("USD"))
            .filter_map(|a| held.iter().find(|(id, _, _)| *id == a.id).map(|(_, free, locked)| super::venue_quotes::Wanted {
                external_id: a.external_id.clone(), asset: a.id, cash: cash(a), total: free + locked }))
            .collect();
        if !wanted.is_empty() {
            for (id, p) in venue.prices(db, key_id, catalog.exchange_id, wanted, clock.now()).await { fresh.entry(id).or_insert(Price::Decimal(p)); }
        }
    }
    for a in assets.iter().filter(|a| cash(a) && a.symbol.as_deref() == Some("USD")) { fresh.insert(a.external_id.clone(), Price::Decimal(BigDec::one())); }

    // Every price, and every value a row will hold (from a fresh price or the last stored one), within a venue
    // number's caps before the first write. 2.x has no such check: a price of 1e300 on a billion coins would be
    // stored as an infinite value and reported as a success. Here the sync fails and writes no balance.
    if !fresh.values().all(|p| within(price_f(p))) { return Ok(Err(PRICE_OUT_OF_RANGE.into())); }
    // #710 slice 5: the key's account's rows and provenance; its number 1's row is made at the first write where it has none.
    let origin = version.clone();
    let (last, allow_old) = phase(db, move |c| {
        let Some(account) = crate::identity::AccountRow::of_key(c, key_id)? else { return Ok((HashMap::new(), false)) };
        let allowed = super::cache::produced_by(c, &account, &origin).map_err(|_| SyncError("cannot read balance cache origin".into()))?;
        Ok((if allowed {last_prices(c, account.id)?} else {HashMap::new()}, allowed))
    }).await?;
    for (asset_id, free, locked) in &held {
        let total = &(free + locked);
        let Some(asset) = assets.iter().find(|a| a.id == *asset_id) else { continue };
        let price = match fresh.get(&asset.external_id) {
            Some(Price::Float(f)) => BigDec::from_f64(*f).ok(),
            Some(Price::Decimal(d)) => Some(d.clone()),
            None => last.get(asset_id).cloned().flatten(),
        };
        if price.is_some_and(|p| !within(value_of(total, &p))) { return Ok(Err(VALUE_OUT_OF_RANGE.into())); }
    }

    // D-BALANCE-SET-ATOMIC (#710 7b rule 14): the whole set in one write, under one reading-key and generation check: the
    // origin, every row, what is gone, the key's clock and the completion. A reader sees the last complete set or this one,
    // never a mix (2.x and main wrote `BATCH` rows a unit). `BATCH` stays the unit `upsert` takes; a set past `MAX_SET`
    // rows (never a list the parsers admit) fails the sync with nothing written.
    let now = clock.now();
    if held.len() > MAX_SET { return Ok(Err(format!("more than {MAX_SET} balances in one read"))); }
    let (held, fresh) = (Arc::new(held), Arc::new(fresh));
    let origin = version.clone();
    let kept: HashSet<i64> = held.iter().map(|(id, _, _)| *id).chain(kept.iter().copied()).collect();
    let records: Vec<(String, Option<String>)> = records.into_iter().chain([(format!("rust_sync.read_at:{key_id}"), Some(sql_time(read_at)))]).collect();
    let rows = held.clone();
    let mut summary = super::commit_for(db, version, move |c| {
        // Only while its key is still its account's reading key (`jobs::superseded`).
        if super::jobs::superseded(c, key_id)?.is_some() { return Err(SyncError(super::jobs::SUPERSEDED.into())); }
        let account = crate::identity::AccountRow::ensure_of_key(c, key_id, now)?.ok_or_else(|| SyncError(format!("api key {key_id} has no account")))?;
        let mut summary = Summary::default();
        for from in (0..rows.len()).step_by(BATCH) { summary = upsert(c, &account, &rows[from..(from + BATCH).min(rows.len())], &assets, &fresh, summary, now, allow_old)?; }
        for id in gone(c, account.id, &kept)? { c.execute("DELETE FROM exchange_account_balances WHERE id = ?1", [id])?; }
        c.execute("UPDATE api_keys SET balances_synced_at = ?1 WHERE id = ?2", params![sql_time(now), key_id])?;
        super::cache::record_account(c, &account, &origin, true, now).map_err(|_| SyncError("cannot record balance cache origin".into()))?;
        for record in &records {
            match record {
                (key, Some(value)) => { c.execute("INSERT INTO app_configs (key, value, created_at, updated_at) VALUES (?1, ?2, ?3, ?3) \
                                                   ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at", params![key, value, sql_time(now)])?; }
                (key, None) => { c.execute("DELETE FROM app_configs WHERE key = ?1", [key])?; }
            }
        }
        Ok(summary)
    }).await?;
    if let Some(step) = step { step(1).await; }
    summary.synced = held.len();
    summary.pricing_error = (!errors.is_empty()).then(|| errors.join("; "));
    Ok(Ok(summary))
}


/// Alpaca's snapshots, reduced to the latest trade price of each asked symbol that has one. A snapshot with no latest
/// trade (or a price of 0) is no venue price: the stock is asked of the market source, like one with no snapshot.
/// 2.x reads it as 0 (`nil.to_d`) and values the holding at nothing with a fresh `priced_at` (a listed divergence).
fn snapshot_prices(text: &str, symbols: &[String]) -> Result<HashMap<String, BigDec>, Unread> {
    let node = wire::read(text, &mut Budget(MAX_LIST_NODES), None).map_err(|r| Unread::refused(r, "snapshots"))?;
    let snapshots = Raw::from_node(&node).map_err(|_| Unread::Raised("unreadable snapshots".into()))?;
    let mut prices = HashMap::new();
    for symbol in symbols {
        let unreadable = |_| Unread::Raised(format!("unreadable snapshot for {symbol}"));
        let Some(snapshot) = snapshots.object(symbol).map_err(unreadable)? else { continue };
        let Some(trade) = snapshot.object("latestTrade").map_err(unreadable)? else { continue };
        // 2.x omits just the symbol whose price is unreadable. Keep the healthy prices in this batch;
        // the omitted holding can use the market source or its previous price. Numeric caps still apply.
        if let Some(price) = trade.number("p").ok().flatten().filter(BigDec::is_positive) { prices.insert(symbol.clone(), price); }
    }
    Ok(prices)
}

fn catalog(c: &Connection, key_id: i64) -> Result<Catalog, SyncError> {
    let key = load_key(c, key_id)?;
    // AccountBalance::SyncJob syncs reading keys only: status correct, never a withdrawal key.
    if key.status != 1 || key.key_type == 1 { return Err(SyncError(format!("api key {key_id} is not a reading key"))); }
    catalog_for(c, key.user_id, key.exchange_id)
}

/// What #get_balances reads about the venue: the assets it lists and how a position's symbol names one.
pub(crate) fn catalog_for(c: &Connection, _user_id: i64, exchange_id: i64) -> Result<Catalog, SyncError> {
    let mut s = c.prepare("SELECT assets.id FROM assets INNER JOIN exchange_assets ON assets.id = exchange_assets.asset_id WHERE exchange_assets.exchange_id = ?1 ORDER BY exchange_assets.id")?;
    let asset_ids = s.query_map([exchange_id], |r| r.get(0))?.collect::<Result<Vec<i64>, _>>()?;
    let mut s = c.prepare("SELECT t.ticker, a.category, t.base_asset_id FROM tickers t JOIN assets a ON a.id=t.base_asset_id WHERE t.exchange_id = ?1 ORDER BY t.id")?;
    let tickers = s.query_map([exchange_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, i64>(2)?)))?.collect::<Result<Vec<_>, _>>()?;
    let mut s = c.prepare("SELECT DISTINCT a.id FROM assets a JOIN exchange_assets ea ON ea.asset_id=a.id WHERE ea.exchange_id=?1 AND a.category IN ('Fiat','Currency') AND a.symbol='USD'")?;
    let cash_ids = s.query_map([exchange_id], |r| r.get(0))?.collect::<Result<Vec<i64>, _>>()?;
    Ok(Catalog { exchange_id, ..Catalog::new(asset_ids, &tickers, cash_ids) })
}

impl Catalog {
    /// `exchange.assets.pluck(:id)`.
    pub(crate) fn asset_ids(&self) -> &[i64] { &self.asset_ids }
    /// Exchanges::Alpaca#live_ticker_index over `tickers` (native ticker, base category, base asset id): a Stock or
    /// Cryptocurrency position is named by its class and native spelling (crypto also without the slash). `asset_ids` is
    /// `exchange.assets`, `cash_ids` the USD cash assets among them.
    pub fn new(asset_ids: Vec<i64>, tickers: &[(String, Option<String>, i64)], cash_ids: Vec<i64>) -> Self {
        let mut by_symbol: HashMap<(String, String), HashSet<i64>> = HashMap::new();
        for (native, category, asset) in tickers {
            let Some(category) = category.as_ref().filter(|c| *c == "Stock" || *c == "Cryptocurrency") else { continue };
            let native = position_spelling(native).to_string();
            let mut names = vec![native.clone()];
            if category == "Cryptocurrency" { names.push(native.replace('/', "")); }
            for name in names { by_symbol.entry((category.clone(), name)).or_default().insert(*asset); }
        }
        Catalog { exchange_id: 0, asset_ids, by_symbol, cash_ids }
    }

    /// The distinct assets a position of this class and symbol could be (2.x's `candidates`, uniq by id).
    pub(crate) fn candidates(&self, category: &str, symbol: &str) -> Option<&HashSet<i64>> {
        self.by_symbol.get(&(category.to_string(), symbol.to_string()))
    }
}

pub(crate) fn position_spelling(native: &str) -> &str {
    native.strip_prefix("__stale_").and_then(|rest| {
        let (digits, name) = rest.split_once('_')?;
        (!digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit())).then_some(name)
    }).unwrap_or(native)
}

/// Unsupported/unmapped positions are individually excluded; cash and resolvable positions still publish.
/// Each held asset as (id, free, locked). A position's `qty` counts shares already committed to open sell orders and
/// `qty_available` what is left to sell: free is the second, locked the rest, so the holding stays whole. Both are
/// required, as in 2.x (`a position without a quantity`).
pub(crate) fn complete_balances(catalog: &Catalog, cash: BigDec, positions: Vec<Position>) -> Result<Vec<(i64, BigDec, BigDec)>, String> {
    complete_balances_skipping(catalog, cash, positions).map(|(rows, _)| rows)
}
/// `complete_balances`, and the symbols of the positions it skipped (#710: such a read is no complete account for the
/// identity checks, `rust_sync.skipped:<key>`).
#[allow(clippy::type_complexity)]
pub(crate) fn complete_balances_skipping(catalog: &Catalog, cash: BigDec, positions: Vec<Position>) -> Result<(Vec<(i64, BigDec, BigDec)>, Vec<String>), String> {
    let mut free: HashMap<i64, (BigDec, BigDec)> = HashMap::new();
    let mut skipped = vec![];
    if let [usd] = catalog.cash_ids.as_slice() { free.insert(*usd, (cash, BigDec::zero())); }
    else if !cash.is_zero() { return Err("Unmapped or ambiguous Alpaca cash asset".into()); }
    let mut seen: HashSet<String> = HashSet::new();
    for (category, symbol, raw) in positions {
        // An asset listed twice (its resolved id, else its symbol: `BTC/USD` and `BTCUSD` are one): the later stands, as on
        // main; recorded as skipped (identity only), as `twice` records.
        let ids = catalog.by_symbol.get(&(category, symbol.clone()));
        let resolved = ids.filter(|ids| ids.len() == 1).and_then(|ids| ids.iter().next()).map_or_else(|| symbol.clone(), |id| format!("#{id}"));
        if !seen.insert(resolved) { skipped.push(symbol.clone()); }
        let Some(asset) = ids.filter(|ids| ids.len() == 1).and_then(|ids| ids.iter().next()).copied().filter(|id| catalog.asset_ids.contains(id)) else {
            crate::eline!("Alpaca position skipped: unmapped or ambiguous identity");
            skipped.push(symbol);
            continue;
        };
        let position = Raw::from_node(&raw).map_err(|_| "unreadable position".to_string())?;
        let missing = || "a position without a quantity".to_string();
        let (qty, available) = (position.number("qty")?, position.number("qty_available")?);
        let (qty, available) = (qty.ok_or_else(missing)?, available.ok_or_else(missing)?);
        let locked = &qty - &available;
        free.insert(asset, (available, locked));
    }
    Ok((catalog.asset_ids.iter().filter_map(|id| free.remove(id).map(|(free, locked)| (*id, free, locked))).collect(), skipped))
}

fn assets(c: &Connection, ids: &[i64]) -> Result<Vec<Asset>, SyncError> {
    let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(", ");
    let mut s = c.prepare(&format!("SELECT id, external_id, symbol, category FROM assets WHERE id IN ({list}) ORDER BY id"))?;
    let rows = s.query_map([], |r| Ok(Asset { id: r.get(0)?, external_id: r.get(1)?, symbol: r.get(2)?, category: r.get(3)? }))?.collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// ActiveModel::Type::Decimal with a scale, for a BigDecimal: rounded half up to `scale` places.
pub fn cast_decimal(d: &BigDec, scale: i64) -> BigDec { d.round(places(scale)) }

/// `BigDec::round` takes its places as a u8 (since #451). The scales here are the schema's, 8 and 16.
fn places<T: TryInto<u8>>(scale: T) -> u8 { scale.try_into().unwrap_or(u8::MAX) }

/// How that type reads a stored value back: SQLite keeps a decimal as INTEGER or REAL, and a REAL is cast as a Float.
fn stored_decimal(v: rusqlite::types::ValueRef<'_>, scale: i32) -> Result<Option<BigDec>, SyncError> {
    Ok(match v {
        rusqlite::types::ValueRef::Real(f) => Some(cast_float(f, scale).ok_or_else(|| SyncError(format!("{f} in a decimal column")))?),
        other => number::stored(other).map_err(SyncError)?.map(|d| d.round(places(scale))),
    })
}

/// The same type for a Float (precision 20, so 16 significant digits): `BigDecimal(float.round(scale), 16)`, then the
/// scale. `None` for a float that is not finite.
pub fn cast_float(f: f64, scale: i32) -> Option<BigDec> {
    let rounded = float_round(f, scale);
    BigDec::parse(&format!("{rounded:.15e}")).ok().map(|d| d.round(places(scale)))
}

/// Float#round(ndigits) (numeric.c: flo_round): half up, in double arithmetic up to 14 digits, through the exact value beyond.
pub fn float_round(number: f64, ndigits: i32) -> f64 {
    if number == 0.0 || !number.is_finite() { return number; }
    let binexp = { // frexp's exponent: number = m × 2^binexp with 0.5 <= |m| < 1
        let e = ((number.to_bits() >> 52) & 0x7ff) as i32;
        if e == 0 { (((number * 2f64.powi(54)).to_bits() >> 52) & 0x7ff) as i32 - 1022 - 54 } else { e - 1022 }
    };
    if ndigits >= 17 - (if binexp > 0 { binexp / 4 } else { binexp / 3 - 1 }) { return number; } // more digits than a double holds
    if number > 0.0 && ndigits < -(if binexp > 0 { binexp / 3 + 1 } else { binexp / 4 }) { return 0.0; }
    // Beyond 14 digits 2.x takes the Rational path (float.c rb_flo_round_by_rational): the double's exact value, rounded
    // half up, back to the nearest double. The power-of-ten path below would bump 0.5 at 16 digits to 0.5000000000000001.
    if ndigits > 14 {
        use std::str::FromStr;
        let exact = bigdecimal::BigDecimal::from_str(&format!("{number:.1100}")).expect("a finite double's exact digits");
        return exact.with_scale_round(i64::from(ndigits), bigdecimal::RoundingMode::HalfUp).to_string().parse().unwrap_or(number);
    }
    let s = 10f64.powi(ndigits);
    let mut f = (number * s).round();
    if number > 0.0 { if (f + 0.5) / s <= number { f += 1.0; } } else if (f - 0.5) / s >= number { f -= 1.0; }
    f / s
}

/// The account's balance rows for assets no longer held: AccountBalance::Sync#sync! deletes them.
fn gone(c: &Connection, account: i64, kept: &HashSet<i64>) -> Result<Vec<i64>, SyncError> {
    let mut s = c.prepare("SELECT id, asset_id FROM exchange_account_balances WHERE account_id = ?1 ORDER BY id")?;
    let rows = s.query_map([account], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?.collect::<Result<Vec<_>, _>>()?;
    Ok(rows.into_iter().filter(|(_, asset)| !kept.contains(asset)).map(|(id, _)| id).collect())
}

/// What a sync fails with when a price, or a value computed from one, is not a number within a venue number's caps.
pub const PRICE_OUT_OF_RANGE: &str = "a price outside a venue number's range";
pub const VALUE_OUT_OF_RANGE: &str = "a balance value outside a venue number's range";

/// Finite, and zero or within a venue number's caps (`number::VENUE`: 10^±40, 64 significant digits).
fn within(f: f64) -> bool { f.is_finite() && (f == 0.0 || number::decimal(&format!("{f:e}"), &number::VENUE).is_ok()) }
fn price_f(p: &Price) -> f64 { match p { Price::Float(f) => *f, Price::Decimal(d) => d.to_f() } }
/// `usd_value` as the row stores it: quantity × price, rounded to the column's scale, as a double.
fn value_of(total: &BigDec, price: &BigDec) -> f64 { cast_decimal(&(total * price), 8).to_f() }
/// Whether a price and the value it gives `total` are within a venue number's caps (what `finish` checks before its
/// first write), so a fallback price can never make the sync refuse.
pub(crate) fn fits(total: &BigDec, price: &BigDec) -> bool { within(price.to_f()) && within(value_of(total, price)) }

/// The last stored price of each of the account's balances (the first row of an asset, as `upsert` reads it).
fn last_prices(c: &Connection, account: i64) -> Result<HashMap<i64, Option<BigDec>>, SyncError> {
    let mut s = c.prepare("SELECT asset_id, usd_price FROM exchange_account_balances WHERE account_id = ?1 ORDER BY id")?;
    let mut rows = s.query([account])?;
    let mut last = HashMap::new();
    while let Some(r) = rows.next()? {
        let asset: i64 = r.get(0)?;
        if let std::collections::hash_map::Entry::Vacant(e) = last.entry(asset) { e.insert(stored_decimal(r.get_ref(1)?, 8)?); }
    }
    Ok(last)
}

/// AccountBalance::Sync#sync!'s write for at most `BATCH` holdings: each upserted on (account, asset).
#[allow(clippy::too_many_arguments)]
fn upsert(c: &crate::engine::model::FencedTransaction<'_>, account: &crate::identity::AccountRow, held: &[(i64, BigDec, BigDec)], assets: &[Asset], fresh: &HashMap<String, Price>, mut summary: Summary,
          now: DateTime<Utc>, allow_old: bool) -> Result<Summary, SyncError> {
    let at = sql_time(now);
    for (asset_id, free, locked) in held {
        let total = &(free + locked);
        let Some(asset) = assets.iter().find(|a| a.id == *asset_id) else { continue };
        let existing = c.query_row("SELECT id, usd_price FROM exchange_account_balances WHERE account_id = ?1 AND asset_id = ?2 LIMIT 1",
                                   params![account.id, asset_id], |r| Ok((r.get::<_, i64>(0)?, stored_decimal(r.get_ref(1)?, 8)))).optional()?;
        let (id, old_price) = match existing { Some((id, price)) => (Some(id), if allow_old {price?} else {None}), None => (None, None) };
        let (free, locked) = (cast_decimal(free, 16).to_f(), cast_decimal(locked, 16).to_f());
        // Checked before the first unit; checked again here, so no unit ever writes a value that is no number.
        let value = |price: &BigDec| Some(value_of(total, price)).filter(|v| within(*v)).ok_or_else(|| SyncError(VALUE_OUT_OF_RANGE.into()));
        match (fresh.get(&asset.external_id), old_price) {
            (Some(price), _) => {
                summary.priced_fresh += 1;
                let (stored, exact) = match price {
                    Price::Float(f) => (cast_float(*f, 8), BigDec::from_f64(*f).ok()),
                    Price::Decimal(d) => (Some(cast_decimal(d, 8)), Some(d.clone())),
                };
                let (Some(stored), Some(exact)) = (stored, exact) else { return Err(SyncError(format!("a price for {} that is not a number", asset.external_id))) };
                match id {
                    Some(id) => c.execute("UPDATE exchange_account_balances SET free = ?1, locked = ?6, usd_price = ?2, priced_at = ?3, usd_value = ?4, synced_at = ?3, updated_at = ?3 WHERE id = ?5",
                                          params![free, stored.to_f(), at, value(&exact)?, id, locked])?,
                    None => c.execute("INSERT INTO exchange_account_balances (user_id, exchange_id, asset_id, free, locked, usd_price, priced_at, usd_value, synced_at, created_at, updated_at, account_id) \
                                       VALUES (?1, ?2, ?3, ?4, ?8, ?5, ?6, ?7, ?6, ?6, ?6, ?9)", params![account.user_id, account.exchange_id, asset_id, free, stored.to_f(), at, value(&exact)?, locked, account.id])?,
                };
            }
            // Stale: the last price and its time stay as they are; the value follows the new quantity.
            (None, Some(price)) => {
                summary.priced_stale += 1;
                c.execute("UPDATE exchange_account_balances SET free = ?1, locked = ?5, usd_value = ?2, synced_at = ?3, updated_at = ?3 WHERE id = ?4", params![free, value(&price)?, at, id, locked])?;
            }
            (None, None) => {
                summary.unpriced += 1;
                match id {
                    Some(id) => c.execute("UPDATE exchange_account_balances SET free = ?1, locked = ?4, usd_price = NULL, priced_at = NULL, usd_value = NULL, synced_at = ?2, updated_at = ?2 WHERE id = ?3",
                                          params![free, at, id, locked])?,
                    None => c.execute("INSERT INTO exchange_account_balances (user_id, exchange_id, asset_id, free, locked, synced_at, created_at, updated_at, account_id) VALUES (?1, ?2, ?3, ?4, ?6, ?5, ?5, ?5, ?7)",
                                      params![account.user_id, account.exchange_id, asset_id, free, at, locked, account.id])?,
                };
            }
        }
    }
    Ok(summary)
}

/// Exchanges::Bybit#get_balances through the common sync and credential fence.
pub async fn sync_bybit<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials, clock: &dyn Clock)
                                       -> Result<Result<Summary, Failure>, SyncError> {
    let version = super::capture_bound_version(db, key_id, credentials).await?;
    sync_bybit_captured(db, transport, prices, key_id, credentials, clock, &version).await
}
pub(crate) async fn sync_bybit_captured<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials,
                                                       clock: &dyn Clock, version: &crate::engine::model::CredentialVersion)
                                                       -> Result<Result<Summary, Failure>, SyncError> {
    use crate::venue::bybit::{BybitVenue, ASSETS_PATH, BYBIT, URL};
    let read = move |_: String| async move { Ok(BybitVenue::new(transport, URL).read_text(ASSETS_PATH, vec![("accountType", "UNIFIED".into())], MAX_BINANCE_ACCOUNT_BYTES).await) };
    let venue = VenueBalances { kept: None, names: binance_names, record: None, types: &[BYBIT], failure_text: crate::venue::bybit::failure_text, condemns: |venue, text| condemns(&crate::engine::venue_rules::BYBIT, venue, text), held: bybit_held };
    sync_venue(db, version, prices, key_id, credentials, clock, venue, read).await
}
fn bybit_held(text: &str, names: &HashMap<String, i64>, asset_ids: &[i64]) -> Result<Result<Vec<Held>, Failed>, Unread> {
    let node = wire::read(text, &mut Budget(MAX_BINANCE_ACCOUNT_NODES), None).map_err(|r| Unread::refused(r, "an account"))?;
    let Ok(body) = Raw::from_node(&node) else { return Ok(Err(("unreadable account".into(), vec![]))) };
    if body.value["retCode"].as_i64() != Some(0) { return Ok(Err(read_by_key(crate::venue::bybit::to_s(&body.value["retMsg"])))); }
    let result = match body.object("result") { Ok(Some(r)) => r, _ => return Ok(Err(("KeyError: Key path result.list not found".into(), vec![]))) };
    let Some(Node::Array(accounts)) = result.member("list") else { return Ok(Err(("KeyError: Key path result.list not found".into(), vec![]))) };
    let mut found = HashMap::new();
    let mut seen: HashSet<String> = HashSet::new();
    for account in accounts {
        let Ok(account) = Raw::from_node(account) else { return Ok(Err(("unreadable account".into(), vec![]))) };
        let Some(Node::Array(coins)) = account.member("coin") else { return Ok(Err(("KeyError: Key path coin not found".into(), vec![]))) };
        for coin in coins {
            let Ok(row) = Raw::from_node(coin) else { return Ok(Err(("unreadable balance".into(), vec![]))) };
            twice(&mut seen, row.value["coin"].as_str().and_then(|c| names.get(c)).copied(), row.value["coin"].as_str().unwrap_or("?"));
            let Some(asset) = row.value["coin"].as_str().and_then(|c| names.get(c)).filter(|id| asset_ids.contains(id)) else {
                skip(&row, row.value["coin"].as_str().unwrap_or("?"), &["walletBalance", "availableToWithdraw", "free", "locked", "spotBorrow"]); continue
            };
            let amounts = || -> Result<(BigDec, BigDec), String> {
                let present = |key: &str| row.value.get(key).is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| !crate::v2::blank(s)));
                let locked = row.decimal("locked")?;
                let free = if present("walletBalance") {
                    let free = &(&row.decimal("walletBalance")? - &locked) - &row.decimal("spotBorrow")?;
                    // Clamped at zero for the trading readers; a borrow beyond the wallet is no complete read (identity).
                    if free < BigDec::zero() { SKIPPED.with(|s| s.borrow_mut().push(row.value["coin"].as_str().unwrap_or("?").to_string())); }
                    free.max(BigDec::zero())
                }
                           else { row.decimal(if present("availableToWithdraw") { "availableToWithdraw" } else { "free" })? };
                Ok((free, locked))
            };
            match amounts() { Ok(amounts) => { found.insert(*asset, amounts); }, Err(e) => return Ok(Err((e, vec![]))) }
        }
    }
    Ok(Ok(asset_ids.iter().filter_map(|id| found.remove(id).map(|(free, locked)| (*id, free, locked))).filter(holding).collect()))
}

/// Coinbase reads key_permissions for portfolio_uuid, then that portfolio's spot positions.
pub async fn sync_coinbase<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials, clock: &dyn Clock)
    -> Result<Result<Summary, Failure>, SyncError> {
    let version = super::capture_bound_version(db, key_id, credentials).await?;
    sync_coinbase_captured(db, transport, prices, key_id, credentials, clock, &version).await
}
pub(crate) async fn sync_coinbase_captured<T: Transport>(db: &Db, transport: T, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials,
    clock: &dyn Clock, version: &crate::engine::model::CredentialVersion) -> Result<Result<Summary, Failure>, SyncError> {
    let read = move |_: String| async move { Ok(crate::venue::coinbase::CoinbaseVenue::new(transport, crate::venue::coinbase::URL).balances_text().await) };
    let venue = VenueBalances { kept: None, names: binance_names, record: None, types: &[crate::venue::coinbase::COINBASE], failure_text: str::to_string,
        condemns: |_, _| false, held: coinbase_held };
    sync_venue(db, version, prices, key_id, credentials, clock, venue, read).await
}
fn coinbase_held(text: &str, names: &HashMap<String,i64>, asset_ids: &[i64]) -> Result<Result<Vec<Held>, Failed>,Unread> {
    let node = wire::read(text, &mut Budget(MAX_BINANCE_ACCOUNT_NODES), None).map_err(|r| Unread::refused(r, "an account"))?;
    let parse = || -> Result<Vec<Held>, String> {
        let raw = Raw::from_node(&node)?;
        let breakdown = raw.object("breakdown")?.ok_or("KeyError: Key path breakdown not found")?;
        // A portfolio holding derivatives besides its spot positions is no complete read (identity only).
        for list in ["futures_positions", "perp_positions"] {
            if matches!(breakdown.member(list), Some(Node::Array(items)) if !items.is_empty()) { SKIPPED.with(|s| s.borrow_mut().push(list.to_string())); }
        }
        let rows = breakdown.member("spot_positions").ok_or("KeyError: Key path breakdown.spot_positions not found")?;
        let Node::Array(rows) = rows else { return Err("unreadable spot_positions".into()) };
        let mut found = HashMap::new();
        let mut seen: HashSet<String> = HashSet::new();
        for row in rows {
            let raw = Raw::from_node(row)?;
            twice(&mut seen, raw.value["asset"].as_str().and_then(|s| names.get(s)).copied(), raw.value["asset"].as_str().unwrap_or("?"));
            let Some(id) = raw.value["asset"].as_str().and_then(|s| names.get(s)).filter(|id|asset_ids.contains(id)) else {
                skip(&raw, raw.value["asset"].as_str().unwrap_or("?"), &["available_to_trade_crypto", "total_balance_crypto"]); continue
            };
            let free = raw.number("available_to_trade_crypto")?.ok_or("KeyError: Key path available_to_trade_crypto not found")?;
            let total = raw.number("total_balance_crypto")?.ok_or("KeyError: Key path total_balance_crypto not found")?;
            found.insert(*id,(free.clone(), &total - &free));
        }
        Ok(asset_ids.iter().filter_map(|id|found.remove(id).map(|(f,l)|(*id,f,l))).filter(holding).collect())
    };
    Ok(parse().map_err(|e|(e, vec![])))
}

/// The most position pages one IBKR balance read walks (IBKR answers a page at a time, an empty page past the last).
pub const IBKR_MAX_POSITION_PAGES: usize = 50;

/// One balance sync of one IBKR key, as AccountBalance::SyncJob runs it: Exchanges::Ibkr#get_balances (the account list,
/// the account's ledger, its positions), then AccountBalance::Sync. Read only, through the key's session (`login`).
/// - The account read is the one the key is bound to (D-IBKR-ACCOUNT); a login that no longer lists exactly it fails the
///   sync, nothing written.
/// - Every position page is read (D-IBKR-POSPAGES: 2.x reads page 0 only).
/// - A position is its asset by conid, through `ibkr_conids` only: an unknown conid is counted and logged, never matched by
///   its symbol (D-IBKR-POSCONID: 2.x falls back to the ticker's symbol).
/// - Cash is the ledger's `cashbalance` per currency, the USD asset (`usd`) or `<CCY>.FOREX`; the `BASE` total is skipped.
/// - IBKR names no invalid-key words (Exchanges::Ibkr::ERRORS[:invalid_key] is empty): a failure never condemns the key.
#[allow(clippy::too_many_arguments)]
pub async fn sync_ibkr<T: Transport>(db: &Db, transport: T, login: Arc<crate::venue::ibkr::Login>, prices: &dyn PriceSource, key_id: i64, credentials: &Credentials,
                                     clock: &dyn Clock) -> Result<Result<Summary, Failure>, SyncError> {
    let version = super::capture_bound_version(db, key_id, credentials).await?;
    sync_ibkr_captured(db, transport, login, prices, key_id, credentials, clock, &version).await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn sync_ibkr_captured<T: Transport>(db: &Db, transport: T, login: Arc<crate::venue::ibkr::Login>, prices: &dyn PriceSource, key_id: i64,
                                                     credentials: &Credentials, clock: &dyn Clock, version: &crate::engine::model::CredentialVersion)
                                                     -> Result<Result<Summary, Failure>, SyncError> {
    // A correct key with no binding (one 2.x left, D-IBKR-RECONNECT's working kind): the key check that binds runs first,
    // fenced like the validator's. A key it cannot bind is marked as that check marks it, and nothing else is written.
    let unbound = phase(db, move |c| Ok(crate::venue::ibkr_account::binding(c, key_id)?.is_none())).await?;
    if unbound {
        use crate::web::settings::key_check::{ibkr_check_taken, IbkrVerdict};
        // #710 7b §2: the check's read numbered in its login's order; its verdict is acted on only while it is the latest.
        let reads = { let credentials = credentials.clone(); db.run(move |c, cipher| Ok(crate::venue::ibkr_account::reads(c, cipher, &credentials))).await.unwrap_or_else(|_| Some(crate::venue::ibkr_account::Reads::closed())) };
        let digest = reads.as_ref().map(|r| r.digest.clone());
        let (verdict, taken) = ibkr_check_taken(&crate::venue::ibkr::Session::new(&transport, login.clone(), clock).with_reads(reads)).await;
        let read_verdict: crate::venue::ibkr_account::Verdict = digest.zip(taken);
        let (status, account, why) = match verdict {
            IbkrVerdict::Account(a) => (1, Some(a), None),
            IbkrVerdict::PendingActivation => (3, None, Some("the IBKR key awaits activation".to_string())),
            IbkrVerdict::Incorrect(why) => (2, None, Some(why.to_string())),
            // No verdict: nothing is written; the next sync checks again.
            IbkrVerdict::Failure(why) => return Ok(Err(Failure { error: transport.redact_diagnostic(&why), raised: false })),
        };
        let (at, produced) = (clock.now(), crate::engine::model::Produced::new(status, Some(version.clone())));
        let stored = super::commit_bots_for_ciphered(db, version, move |c, cipher| {
            if !crate::venue::ibkr_account::verdict_current(c, &read_verdict)? { return Ok((0, false)); }
            let named = account.as_deref().and_then(crate::identity::AccountId::ibkr);
            let status = crate::web::settings::keys::bound_status(c, cipher, key_id, produced, account.as_deref(), at)?;
            crate::venue::ibkr_account::commit_verdict(c, cipher, &read_verdict, named.as_ref())?;
            crate::web::settings::keys::store_status(c, &status, key_id, at)?;
            Ok((status.value, true))
        }).await?;
        if stored != 1 { return Ok(Err(Failure { error: why.unwrap_or_else(|| "the IBKR login names another account than this connection's".into()), raised: false })); }
    }
    // #710 7b rule 7: the one other account the login opens now, seen by this run's own accounts read (recorded after the
    // run's failure is).
    let seen: std::cell::RefCell<Option<crate::identity::AccountId>> = std::cell::RefCell::new(None);
    let seen_ref = &seen;
    let in_lock = std::cell::RefCell::new(false);
    let in_lock_ref = &in_lock;
    let read = move |_: String| async move {
        let bound = phase(db, move |c| {
            let enc: Option<String> = c.query_row("SELECT account_id_enc FROM ibkr_bindings WHERE api_key_id = ?1", [key_id], |r| r.get(0)).optional()?;
            Ok(enc)
        }).await?;
        let cipher_read = match bound {
            None => return Ok(Err("the IBKR connection has not named its account yet".to_string())),
            Some(enc) => db.run(move |_, cipher| cipher.decrypt(&enc).map_err(|_| "the bound IBKR account cannot be read".to_string())).await,
        };
        let account = match cipher_read { Ok(a) => a, Err(why) => return Ok(Err(why)) };
        // #710 7b rule 12: the balance job's hold is gated too (a queued read crossing a fence sends nothing); its accounts
        // read is an in-lock read that commits (r6), recording another account it sees there.
        let reads = { let credentials = credentials.clone(); db.run(move |c, cipher| Ok(crate::venue::ibkr_account::reads(c, cipher, &credentials))).await.unwrap_or_else(|_| Some(crate::venue::ibkr_account::Reads::closed())) };
        if reads.is_some() { *in_lock_ref.borrow_mut() = true; }
        match ibkr_read_observed(&transport, login, clock, &account, "", Some((reads, version))).await {
            Ok(text) => Ok(Ok(text)),
            Err((why, Some(other))) => { *seen_ref.borrow_mut() = Some(other); Ok(Err(why)) }
            Err((why, None)) => Ok(Err(why)),
        }
    };
    let venue = VenueBalances { kept: None, names: ibkr_names, record: None, types: &[crate::venue::ibkr::IBKR], failure_text: str::to_string, condemns: |_, _| false,
                                held: |text, names, ids| ibkr_held(text, names, ids).map(|held| held.map_err(|why| (why, vec![]))) };
    let synced = sync_venue(db, version, prices, key_id, credentials, clock, venue, read).await;
    // #710 7b rule 7 (D-IBKR-FENCE): the login opens one other account now. That read is the key's identity read: it fences
    // the key at once (its reader moves), and a check that finds its account again lifts it. Recorded as the key's own
    // check is (`commit_record_for`), after the run's failure.
    // An in-lock read recorded it already (r6); this is the unnumbered read's (an in-memory database).
    let other = seen.borrow_mut().take().filter(|_| !*in_lock.borrow());
    if let Some(other) = other {
        let (credentials, at, read_with) = (credentials.clone(), clock.now(), version.clone());
        let observed = crate::identity::Observed::Read(other);
        let recorded = super::commit_record_for(db, version, move |c, cipher| {
            crate::identity::record(c, cipher, key_id, &credentials, &read_with, &observed, at).map_err(SyncError)?;
            Ok(((), false))
        }).await;
        if let Err(e) = recorded { crate::engine::log(&format!("[IBKR] api_key={key_id} the other account's read was not recorded: {}", e.0)); }
    }
    synced
}

/// Exchanges::Ibkr#get_balances' reads for `account`, as one text: `{"ledger": …, "positions": [every page's rows]}`. Sent to
/// `base` (blank: IBKR's).
pub async fn ibkr_read<T: Transport, C: Clock + ?Sized>(transport: &T, login: Arc<crate::venue::ibkr::Login>, clock: &C, account: &str, base: &str) -> Result<String, String> {
    ibkr_read_observed(transport, login, clock, account, base, None).await.map_err(|(why, _)| why)
}
/// `ibkr_read` behind the post-lock gate (#710 7b rule 12): the login's `reads` (its database and digest), the key's
/// credential `version`.
#[allow(clippy::too_many_arguments)]
pub async fn ibkr_read_gated<T: Transport, C: Clock + ?Sized>(transport: &T, login: Arc<crate::venue::ibkr::Login>, clock: &C, account: &str, base: &str,
                                                              reads: Option<crate::venue::ibkr_account::Reads>, version: &crate::engine::model::CredentialVersion) -> Result<String, String> {
    ibkr_read_observed(transport, login, clock, account, base, Some((reads, version))).await.map_err(|(why, _)| why)
}
/// `ibkr_read`, its failure with the one other account the login opens now when that is why (#710 7b rule 7).
async fn ibkr_read_observed<T: Transport, C: Clock + ?Sized>(transport: &T, login: Arc<crate::venue::ibkr::Login>, clock: &C, account: &str, base: &str,
                                                             gate: Option<(Option<crate::venue::ibkr_account::Reads>, &crate::engine::model::CredentialVersion)>)
                                                             -> Result<String, (String, Option<crate::identity::AccountId>)> {
    use crate::venue::ibkr::Session;
    let session = Session::new(transport, login, clock).with_base(base);
    let session = match gate { Some((reads, version)) => session.with_gate(reads, version), None => session };
    let held = session.lock().await.map_err(|e| (e.message(), None))?;
    let get = |path: String| { let (s, h) = (&session, &held); async move { s.signed_request(h, "GET", &path, vec![], None).await.map_err(|e| (transport.redact_diagnostic(&e.message()), None)) } };
    let accounts = session.accounts(&held, Some(account)).await.0.map_err(|e| (transport.redact_diagnostic(&e.message()), None))?;
    if !crate::venue::ibkr_account::names_only(&accounts, account) {
        let other = match crate::venue::ibkr_account::listed(&accounts).as_slice() { [one] => one.as_str().and_then(crate::identity::AccountId::ibkr), _ => None };
        return Err(("the IBKR login no longer names the account this connection belongs to".into(), other));
    }
    let ledger = get(format!("/v1/api/portfolio/{account}/ledger")).await?;
    let mut positions = vec![];
    for page in 0..=IBKR_MAX_POSITION_PAGES {
        if page == IBKR_MAX_POSITION_PAGES { return Err((format!("more than {IBKR_MAX_POSITION_PAGES} pages of IBKR positions"), None)); }
        match get(format!("/v1/api/portfolio/{account}/positions/{page}")).await? {
            Value::Array(rows) if rows.is_empty() => break,
            Value::Array(rows) => positions.extend(rows),
            // An empty body (nil) ends the list as an empty page does.
            Value::Null => break,
            _ => return Err(("unreadable IBKR positions".into(), None)),
        }
    }
    // D-IBKR-ACCOUNT-ROWS (#710 7b rule 14): a row that names another account than the bound one rejects the whole read
    // (nothing published, the previous set kept). The accounts list stays the only identity source: nothing is fenced here.
    let foreign = positions.iter().any(|r| crate::venue::ibkr_account::names_other(r, "acctId", account))
        || ledger.as_object().is_some_and(|l| l.values().any(|r| crate::venue::ibkr_account::names_other(r, "acctcode", account)));
    if foreign {
        crate::engine::log(&format!("[IBKR] {}: the read is not used", crate::venue::ibkr_account::FOREIGN_ROWS));
        return Err((crate::venue::ibkr_account::FOREIGN_ROWS.into(), None));
    }
    Ok(serde_json::json!({ "ledger": ledger, "positions": positions }).to_string())
}

/// IBKR's names: `conid:<n>` for each conid `ibkr_conids` maps, `cash:<CCY>` for each currency's asset (`usd`, else
/// `<CCY>.FOREX`), the first asset by id winning.
pub(crate) fn ibkr_names(c: &Connection, _exchange_id: i64) -> Result<HashMap<String, i64>, SyncError> {
    let mut names = HashMap::new();
    let mut s = c.prepare("SELECT conid, asset_id FROM ibkr_conids")?;
    for row in s.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? { let (conid, asset) = row?; names.insert(format!("conid:{conid}"), asset); }
    let mut s = c.prepare("SELECT id, external_id FROM assets WHERE external_id = 'usd' OR external_id LIKE '%.FOREX' ORDER BY id")?;
    for row in s.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
        let (id, external) = row?;
        let currency = if external == "usd" { "USD".to_string() } else { external.trim_end_matches(".FOREX").to_uppercase() };
        names.entry(format!("cash:{currency}")).or_insert(id);
    }
    Ok(names)
}

/// Exchanges::Ibkr#apply_cash_balances then #apply_position_balances over `ibkr_read`'s text: each currency's `cashbalance`
/// (BASE, the account's total in its base currency, skipped) and each position's `position`, all free, a later row for the
/// same asset winning, only assets the venue lists, in their order, only those holding something. A position whose conid
/// `ibkr_conids` does not map is skipped and counted. A quantity that is no number fails the sync. Stored balances are
/// holdings only (positive); `ibkr_balances` is the live answer.
pub(crate) fn ibkr_held(text: &str, names: &HashMap<String, i64>, asset_ids: &[i64]) -> Result<Result<Vec<Held>, String>, Unread> {
    Ok(ibkr_balances(text, names, asset_ids)?.map(|all| all.into_iter().filter(holding).collect()))
}

/// `ibkr_held` before the holdings filter: every balance the account states, a short position and a cash loan (negative)
/// included, as Exchanges::Ibkr#get_balances returns them (BotApi::Exchanges::Balances#build_balances drops only zeros).
pub(crate) fn ibkr_balances(text: &str, names: &HashMap<String, i64>, asset_ids: &[i64]) -> Result<Result<Vec<Held>, String>, Unread> {
    let node = wire::read(text, &mut Budget(MAX_BINANCE_ACCOUNT_NODES), None).map_err(|r| Unread::refused(r, "an account"))?;
    let Ok(read) = Raw::from_node(&node) else { return Ok(Err("unreadable IBKR balances".into())) };
    let mut found: HashMap<i64, BigDec> = HashMap::new();
    if let Some(Node::Object(ledger)) = read.member("ledger") {
        for (currency, row) in ledger {
            if currency.eq_ignore_ascii_case("BASE") { continue; }
            let Ok(row) = Raw::from_node(row) else { continue };
            let Some(asset) = names.get(&format!("cash:{}", currency.to_uppercase())).filter(|id| asset_ids.contains(id)) else { skip(&row, currency, &["cashbalance"]); continue };
            match row.number("cashbalance") { Ok(Some(n)) => { found.insert(*asset, n); } Ok(None) => {} Err(why) => return Ok(Err(why)) }
        }
    }
    let mut unknown = 0;
    if let Some(Node::Array(rows)) = read.member("positions") {
        for row in rows {
            let Ok(row) = Raw::from_node(row) else { return Ok(Err("unreadable IBKR position".into())) };
            let conid = match &row.value["conid"] { Value::Number(n) => n.to_string(), Value::String(s) => s.trim().to_string(), _ => String::new() };
            let Some(asset) = names.get(&format!("conid:{conid}")).copied().filter(|a| asset_ids.contains(a)) else { unknown += 1; skip(&row, &format!("conid {conid}"), &["position"]); continue };
            match row.number("position") { Ok(Some(n)) => { found.insert(asset, n); } Ok(None) => return Ok(Err("an IBKR position without a quantity".into())), Err(why) => return Ok(Err(why)) }
        }
    }
    if unknown > 0 { crate::engine::log(&format!("[IBKR] {unknown} position(s) skipped: their conids name no asset of the catalogue")); }
    Ok(Ok(asset_ids.iter().filter_map(|id| found.remove(id).map(|free| (*id, free, BigDec::zero()))).collect()))
}

thread_local! { static SKIPPED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) }; }
/// A balance row the read drops although it holds something, any of `quantities` (every one the venue's parser reads)
/// non-zero, a short or a debt included (#710): no asset of the catalogue it names, here `code`.
/// Collected per thread while a venue's answer is read (`sync_venue`), and recorded with the read
/// (`rust_sync.skipped:<key>`): a read that dropped a holding is no complete account for the identity checks.
fn skip(row: &Raw, code: &str, quantities: &[&str]) {
    if quantities.iter().any(|q| row.number(q).ok().flatten().is_some_and(|n| !n.is_zero())) {
        // Bounded: a read outside `sync_venue` (an MCP read of the same answer) leaves its codes to the next take.
        SKIPPED.with(|s| { let mut s = s.borrow_mut(); if s.len() < 100 { s.push(code.to_string()); } });
    }
}
/// Whether a mapped row is held (free + locked above zero); one below zero (a short, a debt) is no complete read and is
/// recorded as skipped (`asset <id>`).
fn holding(row: &Held) -> bool {
    let total = &row.1 + &row.2;
    if total < BigDec::zero() { SKIPPED.with(|s| { let mut s = s.borrow_mut(); if s.len() < 100 { s.push(format!("asset {}", row.0)); } }); }
    total.is_positive()
}
/// The one check every mapper makes of an answer's codes: one listed twice leaves the later row standing (trading reads
/// it as on main) and the read no complete account for the identity checks, recorded as skipped.
/// Listed twice is one asset twice (7a): the code's resolved asset when it names one (`btc` and `BTC` on Bitrue are one),
/// else its spelling.
fn twice(seen: &mut HashSet<String>, resolved: Option<i64>, code: &str) {
    if !seen.insert(resolved.map_or_else(|| code.to_string(), |id| format!("#{id}"))) { SKIPPED.with(|s| { let mut s = s.borrow_mut(); if s.len() < 100 { s.push(code.to_string()); } }); }
}
fn take_skipped() -> Vec<String> { SKIPPED.with(|s| std::mem::take(&mut *s.borrow_mut())) }

#[cfg(test)]
mod skipped_tests {
    use super::*;
    /// R9 #6: a balance row the read drops while it holds something (no asset it names) is recorded as skipped; one that
    /// holds nothing is not. Alpaca's unsupported classes too.
    #[test]
    fn dropped_holdings_are_recorded() {
        let names: HashMap<String, i64> = [("BTC".to_string(), 1)].into();
        let _ = take_skipped();
        bitvavo_held(r#"[{"symbol":"BTC","available":"1","inOrder":"0"},{"symbol":"ZZZ","available":"2","inOrder":"0"},{"symbol":"NIL","available":"0","inOrder":"0"}]"#, &names, &[1]).unwrap().unwrap();
        assert_eq!(take_skipped(), ["ZZZ"]);
        account_held(r#"{"balances":[{"asset":"QQQ","free":"0","locked":"3"}]}"#, &names, &[1], str::to_string).unwrap().unwrap();
        assert_eq!(take_skipped(), ["QQQ"]);
        let read = balance_positions(r#"[{"symbol":"AAPL250117C00150000","asset_class":"us_option","qty":"1","qty_available":"1"}]"#).unwrap().unwrap();
        let catalog = Catalog::new(vec![1], &[], vec![]);
        let (rows, skipped) = complete_balances_skipping(&catalog, BigDec::zero(), read).unwrap();
        assert!(rows.is_empty());
        assert_eq!(skipped, ["AAPL250117C00150000"]);
    }
    /// R10 #5, #6: a KuCoin UTA currency with a liability is skipped (listed or not); a classic row's `locked` counts as
    /// the parser reads it; an IBKR short position counts.
    #[test]
    fn debts_locked_holdings_and_shorts_are_recorded() {
        let names: HashMap<String, i64> = [("BTC".to_string(), 1)].into();
        let _ = take_skipped();
        let uta = r#"{"code":"200000","data":{"accountType":"UNIFIED","accounts":[{"currencies":[{"currency":"BTC","balance":"1","hold":"0","liability":"0.5"},{"currency":"ZZZ","balance":"0","hold":"0","liability":"5"}]}]}}"#;
        kucoin_held(uta, &names, &[1]).unwrap().unwrap();
        assert_eq!(take_skipped(), ["BTC", "ZZZ"]);
        kucoin_held(r#"{"code":"200000","data":[{"currency":"Q","available":"0","locked":"2"}]}"#, &names, &[1]).unwrap().unwrap();
        assert_eq!(take_skipped(), ["Q"]);
        ibkr_balances(r#"{"positions":[{"conid":99,"position":-3}]}"#, &names, &[1]).unwrap().unwrap();
        assert_eq!(take_skipped(), ["conid 99"]);
    }
    /// R11 #2: a mapped holding that is negative (a short, a debt) or clamped (Bybit's borrow) is recorded as skipped.
    #[test]
    fn negative_and_clamped_holdings_are_recorded() {
        let names: HashMap<String, i64> = [("BTC".to_string(), 1)].into();
        let _ = take_skipped();
        account_held(r#"{"balances":[{"asset":"BTC","free":"-1","locked":"0"}]}"#, &names, &[1], str::to_string).unwrap().unwrap();
        assert_eq!(take_skipped(), ["asset 1"]);
        bybit_held(r#"{"retCode":0,"result":{"list":[{"coin":[{"coin":"BTC","walletBalance":"1","locked":"0","spotBorrow":"3"}]}]}}"#, &names, &[1]).unwrap().unwrap();
        assert_eq!(take_skipped(), ["BTC"]);
        ibkr_held(r#"{"positions":[{"conid":5,"position":-2}]}"#, &HashMap::from([("conid:5".to_string(), 1)]), &[1]).unwrap().unwrap();
        assert_eq!(take_skipped(), ["asset 1"]);
    }
    /// R12 #3: a mapped Bitget row whose merchant `locked` the holding does not count is recorded as skipped.
    #[test]
    fn a_bitget_merchant_lock_is_recorded() {
        let names: HashMap<String, i64> = [("BTC".to_string(), 1)].into();
        let _ = take_skipped();
        bitget_held(r#"{"code":"00000","data":[{"coin":"BTC","available":"0","frozen":"0","locked":"100"}]}"#, &names, &[1]).unwrap().unwrap();
        assert_eq!(take_skipped(), ["BTC"]);
    }
    /// R17 #2: a Coinbase portfolio holding derivatives (futures or perpetual positions) is recorded as skipped.
    #[test]
    fn coinbase_derivatives_are_recorded() {
        let names: HashMap<String, i64> = [("ETH".to_string(), 1)].into();
        let _ = take_skipped();
        coinbase_held(r#"{"breakdown":{"spot_positions":[],"futures_positions":[{"product_id":"BIT-28NOV26"}],"perp_positions":[]}}"#, &names, &[1]).unwrap().unwrap();
        assert_eq!(take_skipped(), ["futures_positions"]);
    }
    /// R18 #4: two rows of one coin in one Bybit answer are no complete read (identity only).
    #[test]
    fn a_bybit_coin_listed_twice_is_recorded() {
        let names: HashMap<String, i64> = [("BTC".to_string(), 1)].into();
        let _ = take_skipped();
        bybit_held(r#"{"retCode":0,"result":{"list":[{"coin":[{"coin":"BTC","walletBalance":"1","locked":"0","spotBorrow":"0"},{"coin":"BTC","walletBalance":"2","locked":"0","spotBorrow":"0"}]}]}}"#, &names, &[1]).unwrap().unwrap();
        assert_eq!(take_skipped(), ["BTC"]);
    }
    /// R19 #2: a code an answer lists twice is recorded as skipped by the one helper every mapper uses (the later row
    /// stands for trading, as on main).
    #[test]
    fn a_code_listed_twice_is_recorded_by_every_mapper() {
        let names: HashMap<String, i64> = [("BTC".to_string(), 1)].into();
        let _ = take_skipped();
        account_held(r#"{"balances":[{"asset":"BTC","free":"5","locked":"0"},{"asset":"BTC","free":"1","locked":"0"}]}"#, &names, &[1], str::to_string).unwrap().unwrap();
        assert_eq!(take_skipped(), ["BTC"], "account_held");
        bitvavo_held(r#"[{"symbol":"BTC","available":"5","inOrder":"0"},{"symbol":"BTC","available":"1","inOrder":"0"}]"#, &names, &[1]).unwrap().unwrap();
        assert_eq!(take_skipped(), ["BTC"], "bitvavo");
        kucoin_held(r#"{"code":"200000","data":[{"currency":"BTC","available":"5","holds":"0"},{"currency":"BTC","available":"1","holds":"0"}]}"#, &names, &[1]).unwrap().unwrap();
        assert_eq!(take_skipped(), ["BTC"], "kucoin");
        gemini_held(r#"[{"currency":"BTC","available":"5","amount":"5"},{"currency":"BTC","available":"1","amount":"1"}]"#, &names, &[1]).unwrap().unwrap();
        assert_eq!(take_skipped(), ["BTC"], "gemini");
        bitget_held(r#"{"code":"00000","data":[{"coin":"BTC","available":"5","frozen":"0"},{"coin":"BTC","available":"1","frozen":"0"}]}"#, &names, &[1]).unwrap().unwrap();
        assert_eq!(take_skipped(), ["BTC"], "bitget");
        hyperliquid_held(r#"{"balances":[{"coin":"BTC","total":"5","hold":"0"},{"coin":"BTC","total":"1","hold":"0"}]}"#, &names, &[1]).unwrap().unwrap();
        assert_eq!(take_skipped(), ["BTC"], "hyperliquid");
        coinbase_held(r#"{"breakdown":{"spot_positions":[{"asset":"BTC","available_to_trade_crypto":"5","total_balance_crypto":"5"},{"asset":"BTC","available_to_trade_crypto":"1","total_balance_crypto":"1"}]}}"#, &names, &[1]).unwrap().unwrap();
        assert_eq!(take_skipped(), ["BTC"], "coinbase");
        let read = balance_positions(r#"[{"symbol":"AAPL","asset_class":"us_equity","qty":"2","qty_available":"2"},{"symbol":"AAPL","asset_class":"us_equity","qty":"1","qty_available":"1"}]"#).unwrap().unwrap();
        let catalog = Catalog::new(vec![7], &[("AAPL".to_string(), Some("Stock".to_string()), 7)], vec![]);
        let (_, skipped) = complete_balances_skipping(&catalog, BigDec::zero(), read).unwrap();
        assert_eq!(skipped, ["AAPL"], "alpaca");
    }
    /// 7a §0.3: listed twice means one RESOLVED asset twice, not one spelling twice: Bitrue's `btc` beside `BTC`, and
    /// Alpaca's `BTC/USD` beside `BTCUSD`.
    #[test]
    fn a_resolved_asset_listed_twice_under_two_spellings_is_recorded() {
        let names: HashMap<String, i64> = [("BTC".to_string(), 1)].into();
        let _ = take_skipped();
        account_held(r#"{"balances":[{"asset":"btc","free":"5","locked":"0"},{"asset":"BTC","free":"1","locked":"0"}]}"#, &names, &[1], str::to_uppercase).unwrap().unwrap();
        assert_eq!(take_skipped(), ["BTC"], "bitrue");
        let read = balance_positions(r#"[{"symbol":"BTC/USD","asset_class":"crypto","qty":"2","qty_available":"2"},{"symbol":"BTCUSD","asset_class":"crypto","qty":"1","qty_available":"1"}]"#).unwrap().unwrap();
        let catalog = Catalog::new(vec![7], &[("BTC/USD".to_string(), Some("Cryptocurrency".to_string()), 7)], vec![]);
        let (_, skipped) = complete_balances_skipping(&catalog, BigDec::zero(), read).unwrap();
        assert_eq!(skipped, ["BTCUSD"], "alpaca");
    }
    /// R10 #7: the trading readers' positions leave unsupported classes out; the balance read's carry them.
    #[test]
    fn unsupported_positions_are_the_balance_reads_only() {
        let text = r#"[{"symbol":"AAPL","asset_class":"us_equity","qty":"2","qty_available":"2"},{"symbol":"OPT","asset_class":"us_option","qty":"-1","qty_available":"-1"}]"#;
        assert_eq!(positions(text).unwrap().unwrap().len(), 1);
        assert_eq!(balance_positions(text).unwrap().unwrap().len(), 2);
    }
}

#[cfg(test)]
mod float_round_tests {
    /// 2.x: 0.5.round(16) => 0.5, (1.0/3).round(16) => 0.3333333333333333, 0.395.round(16) => 0.395, 0.04995.round(16) => 0.04995.
    #[test]
    fn beyond_fourteen_digits_rounds_the_exact_value() {
        for (x, want) in [(0.5, 0.5), (1.0 / 3.0, 0.3333333333333333), (0.395, 0.395), (0.04995, 0.04995), (2.5, 2.5)] {
            assert_eq!(super::float_round(x, 16), want, "{x}");
        }
        assert_eq!(super::float_round(0.123_456_789_012_345_68, 15), 0.123456789012346);
    }
}
