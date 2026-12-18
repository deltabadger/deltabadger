//! Raw market responses are shared; bounded decimals are made and dropped only on the computing thread.
use super::at::At;
use super::db::Ticker;
use super::dec::Dec;
use super::market::{Failure, Fetch, MarketData, Member, Quoted, Venue};
use super::num::Num;
use crate::venue::http::{HttpRequest, Transport, TransportError};
use crate::venue::registry::Figures;
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub const PRICE_TTL: i64 = 60;
pub const MAX_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_ENTRIES: usize = 512;
/// What the cache keeps in all: entries and heads together (the bound every answer is admitted under, `Cache::admit`).
pub const CACHE_BYTES: usize = 32 * 1024 * 1024;
/// One candle series as it accumulates, page by page: past it the series is a settled failure (a venue paging without end).
pub const SERIES_BYTES: usize = MAX_BYTES;
/// Every series in flight in one fill, together.
pub const FILL_BYTES: usize = CACHE_BYTES;
/// Exchanges::Kucoin::MAX_CANDLE_PAGES: the most windows one KuCoin series reads.
pub const MAX_CANDLE_PAGES: usize = 1000;
const UNAVAILABLE: &str = "Market data unavailable";
const KUCOIN_CANDLES: &str = "/api/v1/market/candles";
/// Clients::Binance#candlestick_data, for Binance and Binance.US alike.
const BINANCE_KLINES: &str = "/api/v3/klines";
use crate::venue::kraken::{OHLC as KRAKEN_OHLC, TICKER as KRAKEN_TICKER};
use crate::venue::{bingx, bitget, bitrue, bitvavo, bybit, coinbase, gemini, hyperliquid, ibkr, mexc, okx};

/// A closed candle as the figures read it: its time (`bar_time`), the venue's own text of it (the next tail's `start`), and
/// its open exactly as the venue sent it, a number or a string, read by `Dec::to_d` as the answer itself is.
#[derive(Clone, Debug)]
struct Bar { at: i64, t: Box<str>, o: Value }
impl Bar {
    /// What it takes in memory, for the retained-bytes bound.
    fn size(&self) -> usize { std::mem::size_of::<Bar>() + self.t.len() + self.o.as_str().map_or(0, str::len) }
}
/// A kept answer: a price answer as `Reader::prices` reads it (`prices_only`), or a candle series.
#[derive(Clone)]
enum Answer { Json(Arc<Value>), Bars(Arc<[Bar]>) }
// Responses are shared, not copied: every page load clones the account's cache (`Service::begin`). A candle series is
// held once: its answer's entry and its head share it.
#[derive(Clone)]
struct Entry { until: i64, value: Fetch<Answer>, origin:Option<crate::engine::model::CredentialVersion>, size: usize }
#[derive(Clone)]
struct Head { until: i64, bars: Arc<[Bar]>, origin:Option<crate::engine::model::CredentialVersion>, size: usize }
/// What was rendered from one cache as it stands, by the caller's key: shared by every clone of it until a fill or a new
/// stamp changes it (both start an empty one).
type Rendered = Arc<Mutex<Vec<(String, Arc<Value>)>>>;
#[derive(Clone, Default)]
/// `bytes`: what the retained responses take, kept as they are inserted, replaced and removed.
pub struct Cache { entries: RefCell<BTreeMap<String, Entry>>, heads: RefCell<BTreeMap<String, Head>>,
    /// Answers the cache had no room for (`admit`), by key, until when: settled failures for every pass on this cache until
    /// the next fill asks again (`clear_refusals`). Bounded by MAX_ENTRIES.
    refused: RefCell<BTreeMap<String, i64>>, stamp: Option<At>, origin:Option<Producer>, rendered: Rendered, bytes: Cell<usize>,
    /// The install's held conversions, which kept figures are checked against as they are shown (`fx_current`).
    fx: Option<Arc<FxStore>> }

/// What an account's figures are made under (figures-specific provenance): its Alpaca key's version, or no usable Alpaca
/// key, and its IBKR key, whose login reads IBKR's market data (`ibkr`). `NoAlpaca` names the account's Alpaca key row it
/// cannot read (none: no key at all), so that adding, replacing or removing a key changes it, and checking it needs no
/// decryption (`is_current`). `ibkr` is None only for a cache filled with no account read (a harness's wire).
#[derive(Clone, Debug)]
pub struct Producer { alpaca: Alpaca, ibkr: Option<KeyRow> }
#[derive(Clone, Debug)]
enum Alpaca { Key(crate::engine::model::CredentialVersion), NoKey(KeyRow) }
/// An account's key row of one venue as the figures found it: the account, and the row's version (none: no such key).
#[derive(Clone, Debug)]
pub struct KeyRow { user: i64, key: Option<crate::engine::model::CredentialVersion> }
impl KeyRow {
    /// User `user`'s key row of version `key` (`loading::read_info` reads it).
    pub fn new(user: i64, key: Option<crate::engine::model::CredentialVersion>) -> Self { Self { user, key } }
    /// The row's cache stamp, null without one.
    pub fn stamp(&self) -> Value { self.key.as_ref().map_or(Value::Null, |k| k.cache_stamp()) }
    fn same(&self, other: &Self) -> bool { self.user == other.user && same_key(self.key.as_ref(), other.key.as_ref()) }
    fn is_current(&self, c: &rusqlite::Connection, query: &str) -> Result<bool, crate::engine::EngineError> {
        let id: Option<i64> = rusqlite::OptionalExtension::optional(c.query_row(query, [self.user], |r| r.get(0)))?;
        Ok(match (id, &self.key) { (None, None) => true, (Some(id), Some(version)) => id == version.id && crate::engine::model::credential_is_current(c, version)?, _ => false })
    }
}
/// Two key versions made the same answers: both absent, or the same version.
fn same_key(a: Option<&crate::engine::model::CredentialVersion>, b: Option<&crate::engine::model::CredentialVersion>) -> bool {
    match (a, b) { (None, None) => true, (Some(a), Some(b)) => crate::engine::model::current_for(Some(a), Some(b)).is_fresh(), _ => false }
}
impl Producer {
    /// Figures read with the usable Alpaca key `version`.
    pub fn alpaca_key(version: crate::engine::model::CredentialVersion) -> Self { Self { alpaca: Alpaca::Key(version), ibkr: None } }
    /// Figures of account `user` with no usable Alpaca key: none, or the unreadable row `key`.
    pub fn no_alpaca(user: i64, key: Option<crate::engine::model::CredentialVersion>) -> Self { Self { alpaca: Alpaca::NoKey(KeyRow { user, key }), ibkr: None } }
    /// The account's IBKR key row, as the figures found it.
    pub fn with_ibkr(mut self, ibkr: KeyRow) -> Self { self.ibkr = Some(ibkr); self }
    /// The Alpaca key market data is read with, if any.
    pub fn alpaca(&self) -> Option<&crate::engine::model::CredentialVersion> { match &self.alpaca { Alpaca::Key(v) => Some(v), Alpaca::NoKey(_) => None } }
    /// The same producer: one Alpaca key version, or the same account without a usable one in the same state, and the same
    /// IBKR key row.
    pub fn same(&self, other: &Producer) -> bool {
        let alpaca = match (&self.alpaca, &other.alpaca) {
            (Alpaca::Key(a), Alpaca::Key(b)) => same_key(Some(a), Some(b)),
            (Alpaca::NoKey(a), Alpaca::NoKey(b)) => a.same(b),
            _ => false,
        };
        alpaca && match (&self.ibkr, &other.ibkr) { (None, None) => true, (Some(a), Some(b)) => a.same(b), _ => false }
    }
    /// Whether the account is still as this producer found it, read in the caller's transaction: its Alpaca key unchanged,
    /// or still none usable (or the same unreadable one), and its IBKR key row unchanged.
    pub fn is_current(&self, c: &rusqlite::Connection) -> Result<bool, crate::engine::EngineError> {
        let alpaca = match &self.alpaca {
            Alpaca::Key(version) => crate::engine::model::credential_is_current(c, version)?,
            Alpaca::NoKey(row) => row.is_current(c, ALPACA_KEY)?,
        };
        Ok(alpaca && self.ibkr.as_ref().map_or(Ok(true), |row| row.is_current(c, &ibkr_key_sql(c)?))?)
    }
}
/// The account's Alpaca trading key, as the figures pick it (`loading::read_info`).
pub const ALPACA_KEY: &str = "SELECT k.id FROM api_keys k JOIN exchanges e ON e.id=k.exchange_id WHERE k.user_id=?1 AND k.key_type=0 AND e.type='Exchanges::Alpaca' ORDER BY k.id LIMIT 1";
/// The account's IBKR trading key, whose login reads IBKR's market data (`loading::ibkr_wire`).
/// The account's IBKR trading key, whose login reads IBKR's market data (`loading::ibkr_wire`): #710 7b (branch r1 #14) one
/// that passes the gate first (correct, bound, unfenced), then the lowest id, so a fenced account 1 never shadows a healthy
/// account 2. One query for the figures' key, its identity and its currency check.
pub fn ibkr_key_sql(c: &rusqlite::Connection) -> rusqlite::Result<String> {
    let bound = if crate::engine::rules::table_exists(c, "ibkr_bindings")? { "EXISTS (SELECT 1 FROM ibkr_bindings b WHERE b.api_key_id = k.id)" } else { "1" };
    Ok(format!("SELECT k.id FROM api_keys k JOIN exchanges e ON e.id=k.exchange_id WHERE k.user_id=?1 AND k.key_type=0 AND e.type='Exchanges::Ibkr' \
                ORDER BY (k.status = 1 AND NOT {} AND {bound}) DESC, k.id LIMIT 1", crate::identity::fenced_sql(c, "k")?))
}

const ALPACA: &str = "https://data.alpaca.markets";
/// A request's cache key: its path and query, behind its host for any venue but Alpaca's market data (whose keys predate
/// other venues and stay as they were), and its body after them when it has one (Hyperliquid's reads are all POST /info).
fn key(request: &HttpRequest) -> String {
    let query = format!("{}?{}", request.path, request.query.iter().map(|(k,v)| format!("{k}={v}")).collect::<Vec<_>>().join("&"));
    let key = if request.base == ALPACA { query } else { format!("{} {query}", request.base) };
    match &request.body { Some(body) => format!("{key} {body}"), None => key }
}
fn request(path: &str, query: Vec<(&'static str, String)>) -> HttpRequest {
    HttpRequest { method: "GET", base: ALPACA.into(), path: path.into(), query, body: None, not_after: None }
}

pub const CANDLE_TTL: i64 = 30 * 86_400;
/// A series' timeframe in seconds, from Alpaca's `timeframe`, KuCoin's `type` or the other venues' `interval` (MEXC's
/// hour is `60m` and its week `1W`, Gemini's hour `1hr`, OKX's `1H`/`4H`/`1Dutc`, Coinbase's granularities named).
fn seconds(request: &HttpRequest) -> i64 {
    match request.query.iter().find(|(k,_)| *k == "timeframe" || *k == "type" || *k == "interval").map(|(_,v)| v.as_str()) {
        Some("1Min" | "1min" | "1m" | "1" | "ONE_MINUTE") => 60, Some("5Min" | "5min" | "5m" | "5" | "FIVE_MINUTE") => 300,
        Some("15Min" | "15min" | "15m" | "15" | "FIFTEEN_MINUTE") => 900, Some("30Min" | "30min" | "30m" | "30" | "THIRTY_MINUTE") => 1800,
        Some("1Hour" | "1hour" | "1h" | "1H" | "60" | "60m" | "1hr" | "ONE_HOUR") => 3600, Some("4Hour" | "4hour" | "4h" | "4H" | "240") => 14400, Some("1Week" | "1week" | "1w" | "1W") => 604800, Some("1Month") => 2592000, _ => 86400,
    }
}
/// Whether a demand is a candle series (kept as a head) rather than one answer: Alpaca's bars, or another venue's series
/// (MEXC's klines are Binance's path at its own host; Bitvavo's path names its market). A venue series is never sent as it
/// is: its key names the series (symbol, since, timeframe), and its pages are derived from it (`kucoin_pages`,
/// `binance_pages`, `kraken_page`, `mexc_pages`, `bitrue_pages`, `bingx_page`, `bitvavo_pages`, `bitget_pages`,
/// `bybit_pages`, `ibkr_page`, `gemini_page`, `hyperliquid_page`, `coinbase_pages`), so the head is found again by the next
/// fill whatever `now` is.
fn is_series(request: &HttpRequest) -> bool {
    request.path.ends_with("/bars") || is_bitvavo_series(request) || is_gemini_series(request) || is_hyperliquid_series(request) || is_coinbase_series(request)
        || [KUCOIN_CANDLES, BINANCE_KLINES, KRAKEN_OHLC, bitrue::KLINE, bingx::KLINE, bitget::CANDLES_PATH, bybit::KLINE_PATH, ibkr::HISTORY_PATH, okx::CANDLES].contains(&request.path.as_str())
}
/// Clients::Bitvavo#get_candles' path, `/v2/{market}/candles`, at Bitvavo's host.
fn is_bitvavo_series(request: &HttpRequest) -> bool { request.base == bitvavo::URL && request.path.ends_with("/candles") }
/// Clients::Gemini#get_candles' path, `/v2/candles/{symbol}/{resolution}`, at Gemini's host.
fn is_gemini_series(request: &HttpRequest) -> bool { request.base == gemini::URL && request.path.starts_with("/v2/candles/") }
/// A Hyperliquid candle series: POST /info with no body. Its pages carry the candleSnapshot body; the price read carries
/// allMids'.
fn is_hyperliquid_series(request: &HttpRequest) -> bool { request.base == hyperliquid::URL && request.path == hyperliquid::INFO && request.body.is_none() }
/// Clients::Coinbase#get_public_product_candles' path, `/api/v3/brokerage/market/products/{id}/candles`, at Coinbase's host.
fn is_coinbase_series(request: &HttpRequest) -> bool { request.base == coinbase::URL && request.path.ends_with("/candles") }
fn param<'r>(request: &'r HttpRequest, name: &str) -> &'r str { request.query.iter().find(|(k,_)| *k == name).map_or("", |(_,v)| v.as_str()) }
fn bar_time(bar: &Value) -> Option<i64> {
    bar["t"].as_str().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).map(|t| t.timestamp())
}
fn bar_price(bar: &Value) -> Fetch<Dec> {
    let price = bar.get("o").filter(|p| !p.is_null()).ok_or_else(|| Failure::Failed(UNAVAILABLE.into()))?;
    Ok(Dec::to_d(price)?)
}
/// A response's body; decoding it is CPU work (`decode`). A transport failure (not sent, or maybe sent) is raised, for a
/// retry, where 2.x raises it: Alpaca's market data (Client.network_failure) and IBKR's. Every other venue reads through
/// a 2.x client, whose `with_rescue` returns any Faraday error as a Failure: settled, as an error answer is.
async fn send(wire: &impl Transport, request: &HttpRequest) -> Fetch<String> {
    match wire.send_limited(request, MAX_BYTES).await {
        Ok(reply) if (200..300).contains(&reply.status) => Ok(reply.body),
        Ok(_) | Err(TransportError::Permanent(_)) => Err(Failure::Failed(UNAVAILABLE.into())),
        Err(_) if rescues_transport(request) => Err(Failure::Failed(UNAVAILABLE.into())),
        Err(_) => Err(Failure::Raised(UNAVAILABLE.into())),
    }
}
/// Whether a request goes to a venue the figures read through its 2.x client (any but Alpaca's and IBKR's).
fn rescues_transport(request: &HttpRequest) -> bool {
    crate::venue::registry::ROWS.iter().any(|row| row.base == request.base && row.figures.is_some_and(|f| !matches!(f, Figures::Alpaca | Figures::Ibkr)))
}
fn decode(body: &str) -> Fetch<Value> { crate::venue::http::decode_json(body).map_err(|_| Failure::Failed(UNAVAILABLE.into())) }
/// CPU work of a fill: decoding, the closed bars and their merge, and what they take. Off the runtime's thread, under the
/// figures' one permit for CPU work (`Service::compute`), which the worker holds until its closure returns: a fill that
/// stops waiting (its deadline) leaves the worker to finish, and the next CPU work waits for it.
async fn cpu<T: Send + 'static>(compute: &Arc<tokio::sync::Semaphore>, work: impl FnOnce() -> Fetch<T> + Send + 'static) -> Fetch<T> {
    let Ok(permit) = compute.clone().acquire_owned().await else { return Err(Failure::Failed(UNAVAILABLE.into())) };
    tokio::task::spawn_blocking(move || { let _permit = permit; work() }).await.unwrap_or_else(|_| Err(Failure::Failed(UNAVAILABLE.into())))
}
fn size(value: &Value) -> usize { value.to_string().len() }
/// A price answer cut to what `Reader::prices` reads of it: each symbol's price, as sent, under every symbol the answer
/// names, in its order. An answer whose symbols are not an object is kept whole, so that it fails there as it did. The
/// snapshot of an index's whole venue listing is thousands of symbols of five quotes each; a price is all a figure reads.
fn prices_only(path: &str, mut body: Value) -> Value {
    // Kraken's Ticker: every pair's `c` (last trade), the rest of each pair dropped (`kraken::ticker_prices` reads them).
    if path == KRAKEN_TICKER {
        if let Some(Value::Object(pairs)) = body.get_mut("result") {
            for data in pairs.values_mut() {
                if let Value::Object(fields) = data { fields.retain(|name, _| name == "c"); }
            }
        }
        return body;
    }
    // KuCoin's allTickers: every row's symbol and last price, the rest of each row dropped (`kucoin::all_tickers` reads them).
    if path == ALL_TICKERS {
        let Some(Value::Array(rows)) = body.get_mut("data").and_then(|data| data.get_mut("ticker")) else { return body };
        let kept: Vec<Value> = std::mem::take(rows).into_iter().map(|mut row| serde_json::json!({ "symbol": row.get_mut("symbol").map_or(Value::Null, Value::take), "last": row.get_mut("last").map_or(Value::Null, Value::take) })).collect();
        return serde_json::json!({ "data": { "ticker": kept } });
    }
    let crypto = path.ends_with("/latest/trades");
    if !crypto && !path.ends_with("/snapshots") { return body; }
    let symbols = if crypto { body.get_mut("trades") } else { Some(&mut body) };
    let Some(Value::Object(symbols)) = symbols else { return body };
    let kept: serde_json::Map<String, Value> = std::mem::take(symbols).into_iter().map(|(code, mut item)| {
        let price = if crypto { item.get_mut("p") } else { item.get_mut("latestTrade").and_then(|trade| trade.get_mut("p")) }.map_or(Value::Null, Value::take);
        (code, if crypto { serde_json::json!({ "p": price }) } else { serde_json::json!({ "latestTrade": { "p": price } }) })
    }).collect();
    if crypto { serde_json::json!({ "trades": kept }) } else { Value::Object(kept) }
}
/// One demand's answer, ready to insert: the entry's value and size, and the candle head it leaves, if any.
/// `held`: a series' bytes stay counted against the fill's bound (`SeriesBytes`) until the fill admits or drops it: the field is only ever dropped, at the end of its admission.
struct Answered<'a> { key: String, value: Fetch<Answer>, size: usize, head: Option<(Arc<[Bar]>, usize)>, _held: Option<SeriesBytes<'a>> }
async fn answer<'a>(wire: &impl Transport, request: HttpRequest, old: Option<Arc<[Bar]>>, now: i64, compute: &Arc<tokio::sync::Semaphore>, in_flight: &'a AtomicUsize) -> Answered<'a> {
    let key = key(&request);
    if is_series(&request) {
        let mut held = SeriesBytes { series: 0, in_flight };
        // The entry shares the head's series; its bytes are counted once, on the head.
        let answered = candles(wire, request, old, now, compute, &mut held).await;
        let held = Some(held);
        return match answered {
            Ok(Some((bars, size))) => Answered { key, value: Ok(Answer::Bars(bars.clone())), size: 0, head: Some((bars, size)), _held: held },
            Ok(None) => Answered { key, value: Ok(Answer::Bars(Arc::from(Vec::new()))), size: 0, head: None, _held: held },
            Err(failure) => Answered { key, value: Err(failure), size: 0, head: None, _held: held },
        };
    }
    let path = request.path.clone();
    let answered = if path == ibkr::SNAPSHOT_PATH { ibkr_snapshot(wire, &request, compute).await } else { match send(wire, &request).await {
        Ok(body) => cpu(compute, move || decode(&body).map(|value| { let value = prices_only(&path, value); (size(&value), value) })).await,
        Err(failure) => Err(failure),
    } };
    match answered {
        Ok((size, value)) => Answered { key, value: Ok(Answer::Json(Arc::new(value))), size, head: None, _held: None },
        Err(failure) => Answered { key, value: Err(failure), size: 0, head: None, _held: None },
    }
}
/// A candle series (CandleSeriesCache#refresh): the tail from the last stored bar (AT it: the overlap tells a rewritten
/// history from a continuing one), merged onto it, or the whole series again when the venue rewrote the overlapping bar.
/// With its size; `None` for a series with no closed bar, which leaves no head. A merged series past SERIES_BYTES is a
/// settled failure, and the stored head is left as it was.
async fn candles(wire: &impl Transport, request: HttpRequest, old: Option<Arc<[Bar]>>, now: i64, compute: &Arc<tokio::sync::Semaphore>, held: &mut SeriesBytes<'_>) -> Fetch<Option<(Arc<[Bar]>, usize)>> {
    let tail = pages(wire, &request, old.as_ref().and_then(|old| old.last()), now, compute, held).await?;
    // The merge copies the stored series: its bytes count too, for as long as the copy lives.
    if let Some(old) = &old { held.take(old.iter().map(Bar::size).sum())?; }
    let merging = request.clone();
    let merged = cpu(compute, move || {
        let adjusted = merging.query.iter().any(|(k,v)| *k == "adjustment" && v == "split");
        let old: &[Bar] = old.as_deref().unwrap_or_default();
        if old.last().map(|last| rewritten(last, &tail, adjusted)).transpose()?.unwrap_or(false) { return Ok(None); }
        let last = old.last().map(|bar| bar.at);
        Ok(Some(old.iter().cloned().chain(tail.into_iter().filter(|bar| last.is_none_or(|last| bar.at > last))).collect::<Vec<_>>()))
    }).await?;
    let unsorted = match merged {
        Some(bars) => bars,
        None => pages(wire, &request, None, now, compute, held).await?,
    };
    cpu(compute, move || {
        let mut bars = unsorted;
        // Stable sort preserves the first occurrence, as 2.x's uniq-before-sort does.
        bars.sort_by_key(|bar| bar.at);
        bars.dedup_by_key(|bar| bar.at);
        let size = bars.iter().map(Bar::size).sum::<usize>();
        if size > SERIES_BYTES { return Err(Failure::Failed(UNAVAILABLE.into())); }
        Ok((!bars.is_empty()).then(|| (Arc::from(bars), size)))
    }).await
}
/// The bytes one series holds from its first page until the fill admits or drops it: counted against SERIES_BYTES for the
/// series and FILL_BYTES for every series of the fill in flight, as each page is decoded and as the merge copies the stored
/// series; given back to the fill's count when the reservation is dropped (`Answered::held`).
struct SeriesBytes<'a> { series: usize, in_flight: &'a AtomicUsize }
impl SeriesBytes<'_> {
    fn take(&mut self, size: usize) -> Fetch<()> {
        self.series = self.series.saturating_add(size);
        let fill = self.in_flight.fetch_add(size, Ordering::SeqCst).saturating_add(size);
        if self.series > SERIES_BYTES || fill > FILL_BYTES { return Err(Failure::Failed(UNAVAILABLE.into())); }
        Ok(())
    }
}
impl Drop for SeriesBytes<'_> { fn drop(&mut self) { self.in_flight.fetch_sub(self.series, Ordering::SeqCst); } }
/// The closed candles of every page of a series, from its start or from `tail` (the last stored bar), under the bounds
/// (`SeriesBytes`): a series that crosses one is a settled failure, and nothing of it is kept.
async fn pages(wire: &impl Transport, request: &HttpRequest, tail: Option<&Bar>, now: i64, compute: &Arc<tokio::sync::Semaphore>, held: &mut SeriesBytes<'_>) -> Fetch<Vec<Bar>> {
    if request.path == KUCOIN_CANDLES { return kucoin_pages(wire, request, tail.map(|bar| bar.at), now, compute, held).await; }
    if request.path == mexc::KLINES && request.base == mexc::URL { return mexc_pages(wire, request, tail.map(|bar| bar.at), now, compute, held).await; }
    if request.path == bitrue::KLINE { return bitrue_pages(wire, request, tail.map(|bar| bar.at), now, compute, held).await; }
    if request.path == bingx::KLINE { return bingx_page(wire, request, tail.map(|bar| bar.at), now, compute, held).await; }
    if is_bitvavo_series(request) { return bitvavo_pages(wire, request, tail.map(|bar| bar.at), now, compute, held).await; }
    if request.path == bitget::CANDLES_PATH { return bitget_pages(wire, request, tail.map(|bar| bar.at), now, compute, held).await; }
    if request.path == okx::CANDLES { return okx_pages(wire, request, tail.map(|bar| bar.at), now, compute, held).await; }
    if request.path == bybit::KLINE_PATH { return bybit_pages(wire, request, tail.map(|bar| bar.at), now, compute, held).await; }
    if request.path == BINANCE_KLINES { return binance_pages(wire, request, tail.map(|bar| bar.at), now, compute, held).await; }
    if request.path == KRAKEN_OHLC { return kraken_page(wire, request, tail.map(|bar| bar.at), now, compute, held).await; }
    if request.path == ibkr::HISTORY_PATH { return ibkr_page(wire, request, tail.map(|bar| bar.at), now, compute, held).await; }
    if is_gemini_series(request) { return gemini_page(wire, request, tail.map(|bar| bar.at), now, compute, held).await; }
    if is_hyperliquid_series(request) { return hyperliquid_page(wire, request, tail.map(|bar| bar.at), now, compute, held).await; }
    if is_coinbase_series(request) { return coinbase_pages(wire, request, tail.map(|bar| bar.at), now, compute, held).await; }
    // Alpaca answers a long range oldest first, a page at a time, each naming the next (`next_page_token`), as
    // Clients::Alpaca reads them; the token joins the query in its sorted place. A tail starts at the last bar's own text.
    let mut request = request.clone();
    if let Some(last) = tail {
        for (name, value) in &mut request.query { if *name == "start" { *value = last.t.to_string(); } }
    }
    let mut out = vec![];
    let mut token: Option<String> = None;
    loop {
        let mut page = request.clone();
        if let Some(token) = token.take() {
            let at = page.query.iter().position(|(k,_)| *k > "page_token").unwrap_or(page.query.len());
            page.query.insert(at, ("page_token", token));
        }
        let body = send(wire, &page).await?;
        let reading = request.clone();
        let (bars, next) = cpu(compute, move || {
            let value = decode(&body)?;
            let next = value.get("next_page_token").and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_string);
            Ok((closed(value, &reading, now)?, next))
        }).await?;
        held.take(bars.iter().map(Bar::size).sum())?;
        out.extend(bars);
        match next { Some(next) => token = Some(next), None => return Ok(out) }
    }
}
/// Exchanges::Kucoin#get_candles: windows of `startAt` .. `endAt` = min(start + 1500 timeframes, now), in seconds. A page
/// with candles moves the start to its last candle + 1 s, an empty one to `endAt` + 1 s (windows before the listing are
/// skipped, not the end); the walk ends at the window that reaches now, or after MAX_CANDLE_PAGES windows, with what it
/// read. Any failed window fails the series.
// ponytail: 2.x compares `end_at >= now` with the clock's fraction; here both are whole seconds, so a window ending within
// the same second as a fractional `now` ends the walk one window early. Carry nanoseconds if a recording ever shows it.
async fn kucoin_pages(wire: &impl Transport, series: &HttpRequest, tail: Option<i64>, now: i64, compute: &Arc<tokio::sync::Semaphore>, held: &mut SeriesBytes<'_>) -> Fetch<Vec<Bar>> {
    let timeframe = seconds(series);
    let mut start: i64 = match tail { Some(at) => at, None => param(series, "since").parse().map_err(|_| Failure::Failed(UNAVAILABLE.into()))? };
    let mut out = vec![];
    for _ in 0..MAX_CANDLE_PAGES {
        let end = start.saturating_add(timeframe.saturating_mul(1500)).min(now);
        let page = HttpRequest { method: "GET", base: series.base.clone(), path: KUCOIN_CANDLES.into(), body: None, not_after: None,
            query: vec![("endAt", end.to_string()), ("startAt", start.to_string()), ("symbol", param(series, "symbol").to_string()), ("type", param(series, "type").to_string())] };
        let body = send(wire, &page).await?;
        let (bars, last) = cpu(compute, move || kucoin_rows(decode(&body)?, timeframe, now)).await?;
        held.take(bars.iter().map(Bar::size).sum())?;
        out.extend(bars);
        if end >= now { break; }
        start = match last { Some(last) => last.saturating_add(1), None => end.saturating_add(1) };
    }
    Ok(out)
}
/// One KuCoin window: `data` rows of `[time, open, close, high, low, volume]` strings, read in time order. The closed ones,
/// and the last row's time (closed or not), which is where the next window starts. No `data` is an empty window, as 2.x's
/// `data.present?` reads it.
fn kucoin_rows(mut body: Value, timeframe: i64, now: i64) -> Fetch<(Vec<Bar>, Option<i64>)> {
    let unreadable = || Failure::Failed(UNAVAILABLE.into());
    if !body.is_object() { return Err(unreadable()); }
    let rows = match body.get_mut("data").map(Value::take) {
        None | Some(Value::Null) => vec![],
        Some(Value::Array(rows)) => rows,
        Some(Value::String(text)) if text.is_empty() => vec![],
        Some(_) => return Err(unreadable()),
    };
    let mut read = vec![];
    for row in rows {
        let Value::Array(mut row) = row else { return Err(unreadable()) };
        let at = match row.first() { Some(Value::String(t)) => t.parse::<i64>().ok(), Some(Value::Number(n)) => n.as_i64(), _ => None }.ok_or_else(unreadable)?;
        read.push((at, row.get_mut(1).map_or(Value::Null, Value::take)));
    }
    read.sort_by_key(|(at, _)| *at);
    let last = read.last().map(|(at, _)| *at);
    let mut out = vec![];
    for (at, open) in read {
        if at.saturating_add(timeframe) <= now {
            Dec::to_d(&open)?;
            out.push(Bar { at, t: at.to_string().into(), o: open });
        }
    }
    Ok((out, last))
}
/// Exchanges::Binance#get_candles: pages of up to 1000 klines from `startTime`, in milliseconds. A page moves the start to
/// its last candle + 1 s; the walk ends at an empty page, or at a page whose last candle opened after now less one
/// timeframe (`timeframe.ago`). Any failed page fails the series. 2.x walks without a cap; here a walk past
/// MAX_CANDLE_PAGES pages (a million candles, far past SERIES_BYTES) is a settled failure.
async fn binance_pages(wire: &impl Transport, series: &HttpRequest, tail: Option<i64>, now: i64, compute: &Arc<tokio::sync::Semaphore>, held: &mut SeriesBytes<'_>) -> Fetch<Vec<Bar>> {
    let timeframe = seconds(series);
    let mut start: i64 = match tail { Some(at) => at, None => param(series, "since").parse().map_err(|_| Failure::Failed(UNAVAILABLE.into()))? };
    let mut out = vec![];
    for _ in 0..MAX_CANDLE_PAGES {
        let page = HttpRequest { method: "GET", base: series.base.clone(), path: BINANCE_KLINES.into(), body: None, not_after: None,
            query: vec![("interval", param(series, "interval").to_string()), ("limit", "1000".into()), ("startTime", start.saturating_mul(1000).to_string()),
                        ("symbol", param(series, "symbol").to_string()), ("timeZone", "0".into())] };
        let body = send(wire, &page).await?;
        let (bars, last) = cpu(compute, move || binance_rows(decode(&body)?, timeframe, now)).await?;
        held.take(bars.iter().map(Bar::size).sum())?;
        out.extend(bars);
        match last {
            Some(last) if last <= now.saturating_sub(timeframe).saturating_mul(1000) => start = last.div_euclid(1000).saturating_add(1),
            _ => return Ok(out),
        }
    }
    Err(Failure::Failed(UNAVAILABLE.into()))
}
/// Exchanges::Kraken#get_candles: one OHLC read from a second before the start (`since`, in seconds), which Kraken answers
/// with at most its 720 most recent candles whatever `since` says; the candles from that second on are kept. No paging.
async fn kraken_page(wire: &impl Transport, series: &HttpRequest, tail: Option<i64>, now: i64, compute: &Arc<tokio::sync::Semaphore>, held: &mut SeriesBytes<'_>) -> Fetch<Vec<Bar>> {
    let timeframe = seconds(series);
    let start: i64 = match tail { Some(at) => at, None => param(series, "since").parse().map_err(|_| Failure::Failed(UNAVAILABLE.into()))? }.saturating_sub(1);
    let page = crate::venue::kraken::ohlc_request(&series.base, param(series, "symbol"), param(series, "interval"), start);
    let body = send(wire, &page).await?;
    let bars = cpu(compute, move || kraken_rows(decode(&body)?, start, timeframe, now)).await?;
    held.take(bars.iter().map(Bar::size).sum())?;
    Ok(bars)
}
/// One OHLC answer as the engine reads it (kraken::ohlc_rows), any failure unreadable: the closed rows from `start` on,
/// each open exactly as the venue sent it.
fn kraken_rows(body: Value, start: i64, timeframe: i64, now: i64) -> Fetch<Vec<Bar>> {
    let rows = crate::venue::kraken::ohlc_rows(&body).map_err(|_| Failure::Failed(UNAVAILABLE.into()))?;
    let mut out = vec![];
    for (at, row) in rows {
        if at >= start && at.saturating_add(timeframe) <= now {
            let open = row.get(1).cloned().unwrap_or(Value::Null);
            Dec::to_d(&open)?;
            out.push(Bar { at, t: at.to_string().into(), o: open });
        }
    }
    Ok(out)
}
/// The series' start, in seconds: the last stored candle's for a tail, else the series' own (`since`).
fn series_start(series: &HttpRequest, tail: Option<i64>) -> Fetch<i64> {
    match tail { Some(at) => Ok(at), None => param(series, "since").parse().map_err(|_| Failure::Failed(UNAVAILABLE.into())) }
}
/// Exchanges::Mexc#get_candles: windows of `startTime` .. `startTime` + 500 timeframes - 1 ms, limit 500, from the start,
/// each the next span on, for as long as the window starts at or before now: every window is asked for, an empty one too
/// (MEXC answers a start alone with its newest candles, so each window has its end). Any failed window fails the series.
/// 2.x walks without a cap; past MAX_CANDLE_PAGES windows the series is a settled failure.
async fn mexc_pages(wire: &impl Transport, series: &HttpRequest, tail: Option<i64>, now: i64, compute: &Arc<tokio::sync::Semaphore>, held: &mut SeriesBytes<'_>) -> Fetch<Vec<Bar>> {
    let timeframe = seconds(series);
    let span = timeframe.saturating_mul(500 * 1000);
    let mut window = series_start(series, tail)?.saturating_mul(1000);
    let mut out = vec![];
    for _ in 0..MAX_CANDLE_PAGES {
        if window > now.saturating_mul(1000) { return Ok(out); }
        let page = HttpRequest { method: "GET", base: series.base.clone(), path: mexc::KLINES.into(), body: None, not_after: None,
            query: vec![("endTime", window.saturating_add(span).saturating_sub(1).to_string()), ("interval", param(series, "interval").to_string()),
                        ("limit", "500".into()), ("startTime", window.to_string()), ("symbol", param(series, "symbol").to_string())] };
        let body = send(wire, &page).await?;
        let (bars, _) = cpu(compute, move || binance_rows(decode(&body)?, timeframe, now)).await?;
        held.take(bars.iter().map(Bar::size).sum())?;
        out.extend(bars);
        window = window.saturating_add(span);
    }
    Err(Failure::Failed(UNAVAILABLE.into()))
}
/// Exchanges::Bitrue::KLINE_PAGE: Bitrue's most candles a page.
const BITRUE_PAGE: usize = 1440;
/// Exchanges::Bitrue#get_candles: pages of up to 1440 read back from now, the first without `fromIdx` (the newest), each
/// next with `fromIdx` = the oldest candle read - 1 ms. A page with no candles, or whose oldest is newer than `fromIdx`
/// (the venue ignored it), ends the walk and is left out; a page shorter than 1440, or one that reaches the start, ends it
/// kept. The candles from the start on, the first of each time. Any failed page fails the series. 2.x walks without a
/// cap; past MAX_CANDLE_PAGES pages the series is a settled failure.
async fn bitrue_pages(wire: &impl Transport, series: &HttpRequest, tail: Option<i64>, now: i64, compute: &Arc<tokio::sync::Semaphore>, held: &mut SeriesBytes<'_>) -> Fetch<Vec<Bar>> {
    let timeframe = seconds(series);
    let start = series_start(series, tail)?;
    let mut from_idx: Option<i64> = None;
    let mut out = vec![];
    for _ in 0..MAX_CANDLE_PAGES {
        let mut query = vec![];
        if let Some(from) = from_idx { query.push(("fromIdx", from.to_string())); }
        query.extend([("limit", BITRUE_PAGE.to_string()), ("scale", param(series, "interval").to_string()), ("symbol", param(series, "symbol").to_string())]);
        let page = HttpRequest { method: "GET", base: series.base.clone(), path: bitrue::KLINE.into(), body: None, not_after: None, query };
        let body = send(wire, &page).await?;
        let (bars, oldest, count) = cpu(compute, move || bitrue_rows(decode(&body)?, start, timeframe, now)).await?;
        let Some(oldest) = oldest else { return Ok(out) };
        if from_idx.is_some_and(|from| oldest > from) { return Ok(out); }
        held.take(bars.iter().map(Bar::size).sum())?;
        out.extend(bars);
        if count < BITRUE_PAGE || oldest <= start.saturating_mul(1000) { return Ok(out); }
        from_idx = Some(oldest.saturating_sub(1));
    }
    Err(Failure::Failed(UNAVAILABLE.into()))
}
/// A candle's time as 2.x's `to_i` reads a number or a numeric string.
fn integer(value: &Value) -> Option<i64> {
    match value { Value::Number(n) => n.as_i64(), Value::String(t) => t.parse().ok(), _ => None }
}
/// One Bitrue page: `data`'s object candles `{is, o, h, l, c, v}`, `is` in ms, the newest first. An answer that is no
/// object, or has no `data`, is an empty page (`Array(nil)`), as 2.x reads it. The closed candles from `start` on, the
/// page's oldest `is`, and its length.
fn bitrue_rows(mut body: Value, start: i64, timeframe: i64, now: i64) -> Fetch<(Vec<Bar>, Option<i64>, usize)> {
    let unreadable = || Failure::Failed(UNAVAILABLE.into());
    let rows = match body.get_mut("data").map(Value::take) {
        None | Some(Value::Null) => vec![],
        Some(Value::Array(rows)) => rows,
        Some(_) => return Err(unreadable()),
    };
    let count = rows.len();
    let mut oldest: Option<i64> = None;
    let mut out = vec![];
    for mut row in rows {
        if !row.is_object() { return Err(unreadable()); }
        let ms = integer(&row["is"]).ok_or_else(unreadable)?;
        oldest = Some(oldest.map_or(ms, |o| o.min(ms)));
        let at = ms.div_euclid(1000);
        if at >= start && at.saturating_add(timeframe) <= now {
            let open = row.get_mut("o").map_or(Value::Null, Value::take);
            Dec::to_d(&open)?;
            out.push(Bar { at, t: at.to_string().into(), o: open });
        }
    }
    Ok((out, oldest, count))
}
/// Exchanges::Bingx#get_candles: one read of BingX's most recent 1000 klines (`timeZone=0`, UTC days), whatever the start;
/// the candles from the start on are kept, in time order. No paging.
async fn bingx_page(wire: &impl Transport, series: &HttpRequest, tail: Option<i64>, now: i64, compute: &Arc<tokio::sync::Semaphore>, held: &mut SeriesBytes<'_>) -> Fetch<Vec<Bar>> {
    let timeframe = seconds(series);
    let start = series_start(series, tail)?;
    let page = HttpRequest { method: "GET", base: series.base.clone(), path: bingx::KLINE.into(), body: None, not_after: None,
        query: vec![("interval", param(series, "interval").to_string()), ("limit", "1000".into()), ("symbol", param(series, "symbol").to_string()), ("timeZone", "0".into())] };
    let body = send(wire, &page).await?;
    let bars = cpu(compute, move || bingx_rows(decode(&body)?, start, timeframe, now)).await?;
    held.take(bars.iter().map(Bar::size).sum())?;
    Ok(bars)
}
/// One BingX answer: the rows under `data` (or the answer itself when it is no object), `[open time in ms, open, high, low,
/// close, volume, ...]`; no rows is an empty series, as 2.x reads `data || []`. The closed ones from `start` on, sorted
/// (BingX can send the newest first).
fn bingx_rows(mut body: Value, start: i64, timeframe: i64, now: i64) -> Fetch<Vec<Bar>> {
    let unreadable = || Failure::Failed(UNAVAILABLE.into());
    let items = if body.is_object() { body.get_mut("data").map_or(Value::Null, Value::take) } else { body };
    let rows = match items { Value::Null => vec![], Value::Array(rows) => rows, _ => return Err(unreadable()) };
    let mut out = vec![];
    for row in rows {
        let Value::Array(mut row) = row else { return Err(unreadable()) };
        let at = row.first().and_then(integer).ok_or_else(unreadable)?.div_euclid(1000);
        if at >= start && at.saturating_add(timeframe) <= now {
            let open = row.get_mut(1).map_or(Value::Null, Value::take);
            Dec::to_d(&open)?;
            out.push(Bar { at, t: at.to_string().into(), o: open });
        }
    }
    out.sort_by_key(|bar| bar.at);
    Ok(out)
}
/// Exchanges::Bitvavo's candle page: 1440, Bitvavo's most a page.
const BITVAVO_PAGE: usize = 1440;
/// Exchanges::Bitvavo#get_candles (V4): Bitvavo answers newest first with the latest 1440 candles of a range, so the series
/// is read back from now: pages from `start` (the start, in ms), the first without `end`, each next ending (exclusive) at
/// the oldest candle read. A page shorter than 1440, or whose oldest is not older than its `end` (the venue ignored it),
/// ends the walk, kept. A later candle at a time replaces an earlier one, as 2.x's hash by time. Any failed page fails the
/// series. 2.x walks without a cap; past MAX_CANDLE_PAGES pages the series is a settled failure.
async fn bitvavo_pages(wire: &impl Transport, series: &HttpRequest, tail: Option<i64>, now: i64, compute: &Arc<tokio::sync::Semaphore>, held: &mut SeriesBytes<'_>) -> Fetch<Vec<Bar>> {
    let timeframe = seconds(series);
    let start = series_start(series, tail)?.saturating_mul(1000);
    let mut end: Option<i64> = None;
    let mut rows: BTreeMap<i64, Bar> = BTreeMap::new();
    for _ in 0..MAX_CANDLE_PAGES {
        let mut query = vec![];
        if let Some(end) = end { query.push(("end", end.to_string())); }
        query.extend([("interval", param(series, "interval").to_string()), ("limit", BITVAVO_PAGE.to_string()), ("start", start.to_string())]);
        let page = HttpRequest { method: "GET", base: series.base.clone(), path: series.path.clone(), body: None, not_after: None, query };
        let body = send(wire, &page).await?;
        let (bars, oldest, count) = cpu(compute, move || bitvavo_rows(decode(&body)?, timeframe, now)).await?;
        held.take(bars.iter().map(Bar::size).sum())?;
        rows.extend(bars.into_iter().map(|bar| (bar.at, bar)));
        match oldest {
            Some(oldest) if count >= BITVAVO_PAGE && end.is_none_or(|end| oldest < end) => end = Some(oldest),
            _ => return Ok(rows.into_values().collect()),
        }
    }
    Err(Failure::Failed(UNAVAILABLE.into()))
}
/// One Bitvavo page: rows of `[time in ms, open, high, low, close, volume]`, the newest first; no answer is an empty page
/// (`Array(nil)`). The closed ones, the page's oldest time in ms, and its length.
fn bitvavo_rows(body: Value, timeframe: i64, now: i64) -> Fetch<(Vec<Bar>, Option<i64>, usize)> {
    let unreadable = || Failure::Failed(UNAVAILABLE.into());
    let rows = match body { Value::Null => vec![], Value::Array(rows) => rows, _ => return Err(unreadable()) };
    let count = rows.len();
    let mut oldest: Option<i64> = None;
    let mut out = vec![];
    for row in rows {
        let Value::Array(mut row) = row else { return Err(unreadable()) };
        let ms = row.first().and_then(integer).ok_or_else(unreadable)?;
        oldest = Some(oldest.map_or(ms, |o| o.min(ms)));
        let at = ms.div_euclid(1000);
        if at.saturating_add(timeframe) <= now {
            let open = row.get_mut(1).map_or(Value::Null, Value::take);
            Dec::to_d(&open)?;
            out.push(Bar { at, t: at.to_string().into(), o: open });
        }
    }
    Ok((out, oldest, count))
}
/// OKX's history-candles page (PLAN-okx D8): 300, its most a page.
const OKX_PAGE: usize = 300;
/// OKX answers history-candles newest first, so the series is read back from now: pages of 300, the first without `after`,
/// each next one older than (`after`) the oldest candle read, until a page reaches `start` or comes back short (or its
/// oldest is not older than its `after`). A later candle at a time replaces an earlier one. Any failed page fails the series;
/// past MAX_CANDLE_PAGES pages it is a settled failure.
async fn okx_pages(wire: &impl Transport, series: &HttpRequest, tail: Option<i64>, now: i64, compute: &Arc<tokio::sync::Semaphore>, held: &mut SeriesBytes<'_>) -> Fetch<Vec<Bar>> {
    let timeframe = seconds(series);
    let start = series_start(series, tail)?;
    let mut after: Option<i64> = None;
    let mut rows: BTreeMap<i64, Bar> = BTreeMap::new();
    for _ in 0..MAX_CANDLE_PAGES {
        let mut query = vec![];
        if let Some(after) = after { query.push(("after", after.to_string())); }
        query.extend([("bar", param(series, "interval").to_string()), ("instId", param(series, "symbol").to_string()), ("limit", OKX_PAGE.to_string())]);
        let page = HttpRequest { method: "GET", base: series.base.clone(), path: series.path.clone(), body: None, not_after: None, query };
        let body = send(wire, &page).await?;
        let (bars, oldest, count) = cpu(compute, move || okx_rows(decode(&body)?, start, timeframe, now)).await?;
        held.take(bars.iter().map(Bar::size).sum())?;
        rows.extend(bars.into_iter().map(|bar| (bar.at, bar)));
        match oldest {
            Some(oldest) if count >= OKX_PAGE && oldest.div_euclid(1000) > start && after.is_none_or(|after| oldest < after) => after = Some(oldest),
            _ => return Ok(rows.into_values().collect()),
        }
    }
    Err(Failure::Failed(UNAVAILABLE.into()))
}
/// One OKX page: `{code: "0", data: [[ts ms, open, high, low, close, vol, …, confirm], …]}`, the newest first. The closed ones
/// from `start` on, the page's oldest time in ms, and its length. Another code is the venue's failure.
fn okx_rows(mut body: Value, start: i64, timeframe: i64, now: i64) -> Fetch<(Vec<Bar>, Option<i64>, usize)> {
    let unreadable = || Failure::Failed(UNAVAILABLE.into());
    if body.get("code").and_then(Value::as_str) != Some("0") { return Err(unreadable()); }
    let rows = match body.get_mut("data").map_or(Value::Null, Value::take) { Value::Array(rows) => rows, _ => return Err(unreadable()) };
    let count = rows.len();
    let mut oldest: Option<i64> = None;
    let mut out = vec![];
    for row in rows {
        let Value::Array(mut row) = row else { return Err(unreadable()) };
        let ms = row.first().and_then(integer).ok_or_else(unreadable)?;
        oldest = Some(oldest.map_or(ms, |o| o.min(ms)));
        let at = ms.div_euclid(1000);
        if at >= start && at.saturating_add(timeframe) <= now {
            let open = row.get_mut(1).map_or(Value::Null, Value::take);
            Dec::to_d(&open)?;
            out.push(Bar { at, t: at.to_string().into(), o: open });
        }
    }
    Ok((out, oldest, count))
}
/// OKX's bars for the timeframes the chart asks for (a day at most), UTC-opened (`okx::bar`).
fn okx_bar(timeframe: i64) -> Option<&'static str> { chart_timeframe(timeframe).map(okx::bar) }
/// Exchanges::Bitget#get_candles: pages of up to 1000 from `startTime` to `endTime` = now, in ms. A page moves the start to
/// its last candle + 1 s; the walk ends at a page with no candles (`data.blank?`) or fewer than 1000. Any failed page fails
/// the series. 2.x walks without a cap; past MAX_CANDLE_PAGES pages the series is a settled failure.
async fn bitget_pages(wire: &impl Transport, series: &HttpRequest, tail: Option<i64>, now: i64, compute: &Arc<tokio::sync::Semaphore>, held: &mut SeriesBytes<'_>) -> Fetch<Vec<Bar>> {
    let timeframe = seconds(series);
    let mut start = series_start(series, tail)?;
    let mut out = vec![];
    for _ in 0..MAX_CANDLE_PAGES {
        let page = HttpRequest { method: "GET", base: series.base.clone(), path: bitget::CANDLES_PATH.into(), body: None, not_after: None,
            query: vec![("endTime", now.saturating_mul(1000).to_string()), ("granularity", param(series, "interval").to_string()), ("limit", "1000".into()),
                        ("startTime", start.saturating_mul(1000).to_string()), ("symbol", param(series, "symbol").to_string())] };
        let body = send(wire, &page).await?;
        let (bars, last, count) = cpu(compute, move || bitget_rows(decode(&body)?, timeframe, now)).await?;
        held.take(bars.iter().map(Bar::size).sum())?;
        out.extend(bars);
        match last {
            Some(last) if count >= 1000 => start = last.div_euclid(1000).saturating_add(1),
            _ => return Ok(out),
        }
    }
    Err(Failure::Failed(UNAVAILABLE.into()))
}
/// One Bitget page: `data`'s rows of `[time in ms, open, high, low, close, ...]`, strings, oldest first. A blank `data` (none,
/// "", [] or {}) is an empty page, as 2.x's `data.blank?`. The closed ones, the last row's time in ms (closed or not),
/// which is where the next page starts, and the page's length.
fn bitget_rows(mut body: Value, timeframe: i64, now: i64) -> Fetch<(Vec<Bar>, Option<i64>, usize)> {
    let unreadable = || Failure::Failed(UNAVAILABLE.into());
    if !body.is_object() { return Err(unreadable()); }
    let rows = match body.get_mut("data").map_or(Value::Null, Value::take) {
        Value::Array(rows) => rows,
        Value::Null => vec![],
        Value::String(text) if crate::v2::blank(&text) => vec![],
        Value::Object(map) if map.is_empty() => vec![],
        _ => return Err(unreadable()),
    };
    let count = rows.len();
    let mut last = None;
    let mut out = vec![];
    for row in rows {
        let Value::Array(mut row) = row else { return Err(unreadable()) };
        let ms = row.first().and_then(integer).ok_or_else(unreadable)?;
        last = Some(ms);
        let at = ms.div_euclid(1000);
        if at.saturating_add(timeframe) <= now {
            let open = row.get_mut(1).map_or(Value::Null, Value::take);
            Dec::to_d(&open)?;
            out.push(Bar { at, t: at.to_string().into(), o: open });
        }
    }
    Ok((out, last, count))
}
/// Exchanges::Bybit#get_candles: pages of up to 1000 from `start`, in ms, which Bybit answers with the oldest candles from it
/// (start-first), newest first within the page. A page moves the start to its newest candle + 1 s; the walk ends at an
/// empty page or one of fewer than 1000. Any failed page, or one whose retCode is not 0, fails the series. 2.x walks
/// without a cap; past MAX_CANDLE_PAGES pages the series is a settled failure.
async fn bybit_pages(wire: &impl Transport, series: &HttpRequest, tail: Option<i64>, now: i64, compute: &Arc<tokio::sync::Semaphore>, held: &mut SeriesBytes<'_>) -> Fetch<Vec<Bar>> {
    let timeframe = seconds(series);
    let mut start = series_start(series, tail)?;
    let mut out = vec![];
    for _ in 0..MAX_CANDLE_PAGES {
        let page = HttpRequest { method: "GET", base: series.base.clone(), path: bybit::KLINE_PATH.into(), body: None, not_after: None,
            query: vec![("category", "spot".into()), ("interval", param(series, "interval").to_string()), ("limit", "1000".into()),
                        ("start", start.saturating_mul(1000).to_string()), ("symbol", param(series, "symbol").to_string())] };
        let body = send(wire, &page).await?;
        let (bars, newest, count) = cpu(compute, move || bybit_rows(decode(&body)?, timeframe, now)).await?;
        held.take(bars.iter().map(Bar::size).sum())?;
        out.extend(bars);
        match newest {
            Some(newest) if count >= 1000 => start = newest.div_euclid(1000).saturating_add(1),
            _ => return Ok(out),
        }
    }
    Err(Failure::Failed(UNAVAILABLE.into()))
}
/// One Bybit page: a retCode other than 0 (an Integer, as 2.x compares it) is the venue's failure; otherwise
/// `result.list`'s rows of `[time in ms, open, high, low, close, ...]`, strings, newest first, read in time order. The closed
/// ones, the page's first row's time in ms (its newest, where the next page starts), and the page's length.
fn bybit_rows(mut body: Value, timeframe: i64, now: i64) -> Fetch<(Vec<Bar>, Option<i64>, usize)> {
    let unreadable = || Failure::Failed(UNAVAILABLE.into());
    if body.get("retCode").and_then(Value::as_i64) != Some(0) { return Err(unreadable()); }
    let Some(Value::Array(rows)) = body.get_mut("result").and_then(|result| result.get_mut("list")).map(Value::take) else { return Err(unreadable()) };
    let count = rows.len();
    let mut newest = None;
    let mut out = vec![];
    for row in rows.into_iter().rev() {
        let Value::Array(mut row) = row else { return Err(unreadable()) };
        let ms = row.first().and_then(integer).ok_or_else(unreadable)?;
        newest = Some(ms);
        let at = ms.div_euclid(1000);
        if at.saturating_add(timeframe) <= now {
            let open = row.get_mut(1).map_or(Value::Null, Value::take);
            Dec::to_d(&open)?;
            out.push(Bar { at, t: at.to_string().into(), o: open });
        }
    }
    Ok((out, newest, count))
}
/// `ibkr_conid`'s lookup: the conid by its primary key, held to its venue's ticker of the same code and asset.
/// Exchanges::Gemini#get_candles: one read of the fixed recent window /v2/candles serves at the resolution, whatever the
/// start (Gemini takes none): the closed candles from the start (the series' own, or the last stored candle's) on, sorted
/// (Gemini sends the newest first). No paging.
async fn gemini_page(wire: &impl Transport, series: &HttpRequest, tail: Option<i64>, now: i64, compute: &Arc<tokio::sync::Semaphore>, held: &mut SeriesBytes<'_>) -> Fetch<Vec<Bar>> {
    let timeframe = seconds(series);
    let start = series_start(series, tail)?;
    let page = HttpRequest { method: "GET", base: series.base.clone(), path: series.path.clone(), body: None, not_after: None, query: vec![] };
    let body = send(wire, &page).await?;
    let bars = cpu(compute, move || gemini_rows(decode(&body)?, start, timeframe, now)).await?;
    held.take(bars.iter().map(Bar::size).sum())?;
    Ok(bars)
}
/// One Gemini answer: rows of `[time in ms, open, high, low, close, volume]`, numbers; an answer that is no array has none,
/// as 2.x reads it. The closed ones from `start` on, sorted.
fn gemini_rows(body: Value, start: i64, timeframe: i64, now: i64) -> Fetch<Vec<Bar>> {
    let unreadable = || Failure::Failed(UNAVAILABLE.into());
    let Value::Array(rows) = body else { return Ok(vec![]) };
    let mut out = vec![];
    for row in rows {
        let Value::Array(mut row) = row else { return Err(unreadable()) };
        let at = row.first().and_then(integer).ok_or_else(unreadable)?.div_euclid(1000);
        if at >= start && at.saturating_add(timeframe) <= now {
            let open = row.get_mut(1).map_or(Value::Null, Value::take);
            Dec::to_d(&open)?;
            out.push(Bar { at, t: at.to_string().into(), o: open });
        }
    }
    out.sort_by_key(|bar| bar.at);
    Ok(out)
}
/// Exchanges::Hyperliquid#get_candles: one candleSnapshot (POST /info) of the coin from `startTime` (the start in ms) to
/// `endTime` (now in ms), which Hyperliquid answers oldest first. The closed candles. No paging.
async fn hyperliquid_page(wire: &impl Transport, series: &HttpRequest, tail: Option<i64>, now: i64, compute: &Arc<tokio::sync::Semaphore>, held: &mut SeriesBytes<'_>) -> Fetch<Vec<Bar>> {
    let timeframe = seconds(series);
    let start = series_start(series, tail)?;
    let req = serde_json::json!({ "coin": param(series, "symbol"), "interval": param(series, "interval"), "startTime": start.saturating_mul(1000), "endTime": now.saturating_mul(1000) });
    let page = HttpRequest { method: "POST", base: series.base.clone(), path: hyperliquid::INFO.into(), query: vec![], not_after: None,
        body: Some(serde_json::json!({ "type": "candleSnapshot", "req": req })) };
    let body = send(wire, &page).await?;
    let bars = cpu(compute, move || hyperliquid_rows(decode(&body)?, timeframe, now)).await?;
    held.take(bars.iter().map(Bar::size).sum())?;
    Ok(bars)
}
/// One candleSnapshot answer: object candles `{t, o, h, l, c, v, ...}`, `t` in ms. An answer that is no array is a settled
/// failure (D-A13-SHAPE: 2.x's `map` over it raises). The closed ones.
fn hyperliquid_rows(body: Value, timeframe: i64, now: i64) -> Fetch<Vec<Bar>> {
    let unreadable = || Failure::Failed(UNAVAILABLE.into());
    let Value::Array(rows) = body else { return Err(unreadable()) };
    let mut out = vec![];
    for mut row in rows {
        if !row.is_object() { return Err(unreadable()); }
        let at = integer(&row["t"]).ok_or_else(unreadable)?.div_euclid(1000);
        if at.saturating_add(timeframe) <= now {
            let open = row.get_mut("o").map_or(Value::Null, Value::take);
            Dec::to_d(&open)?;
            out.push(Bar { at, t: at.to_string().into(), o: open });
        }
    }
    Ok(out)
}
/// Exchanges::Coinbase#get_candles: windows of `start` .. `end` = min(start + 350 periods, now), in seconds, from the start;
/// the walk ends at the window that reaches now. The next window starts a second after the page's latest candle, or at the
/// window's end when the page has none: before any candle, as 2.x; after one (D-A13-CB-EMPTY-WINDOW), where 2.x asks
/// the same window again for ever. Any failed window fails the series. 2.x walks without a cap; past MAX_CANDLE_PAGES
/// windows the series is a settled failure.
async fn coinbase_pages(wire: &impl Transport, series: &HttpRequest, tail: Option<i64>, now: i64, compute: &Arc<tokio::sync::Semaphore>, held: &mut SeriesBytes<'_>) -> Fetch<Vec<Bar>> {
    let timeframe = seconds(series);
    let mut start = series_start(series, tail)?;
    let mut out = vec![];
    for _ in 0..MAX_CANDLE_PAGES {
        let end = start.saturating_add(timeframe.saturating_mul(350)).min(now);
        let page = HttpRequest { method: "GET", base: series.base.clone(), path: series.path.clone(), body: None, not_after: None,
            query: vec![("end", end.to_string()), ("granularity", param(series, "interval").to_string()), ("start", start.to_string())] };
        let body = send(wire, &page).await?;
        let (bars, latest) = cpu(compute, move || coinbase_rows(decode(&body)?, timeframe, now)).await?;
        held.take(bars.iter().map(Bar::size).sum())?;
        out.extend(bars);
        if end == now { return Ok(out); }
        start = latest.map_or(end, |at| at.saturating_add(1));
    }
    Err(Failure::Failed(UNAVAILABLE.into()))
}
/// One Coinbase window: `candles`' objects `{start, low, high, open, close, volume}`, `start` in seconds as text; no
/// `candles` array is a settled failure (D-A13-SHAPE). The closed ones in time order, and the latest candle's time (closed
/// or not), where the next window starts.
// ponytail: sorted by time; 2.x sorts by the raw `start` text, which differs only for times of different lengths.
fn coinbase_rows(mut body: Value, timeframe: i64, now: i64) -> Fetch<(Vec<Bar>, Option<i64>)> {
    let unreadable = || Failure::Failed(UNAVAILABLE.into());
    let Some(Value::Array(rows)) = body.get_mut("candles").map(Value::take) else { return Err(unreadable()) };
    let mut latest: Option<i64> = None;
    let mut out = vec![];
    for mut row in rows {
        if !row.is_object() { return Err(unreadable()); }
        let at = integer(&row["start"]).ok_or_else(unreadable)?;
        latest = Some(latest.map_or(at, |l| l.max(at)));
        if at.saturating_add(timeframe) <= now {
            let open = row.get_mut("open").map_or(Value::Null, Value::take);
            Dec::to_d(&open)?;
            out.push(Bar { at, t: at.to_string().into(), o: open });
        }
    }
    out.sort_by_key(|bar| bar.at);
    Ok((out, latest))
}
const IBKR_CONID: &str = "SELECT k.conid FROM ibkr_conids k JOIN tickers t ON t.base_asset_id = k.asset_id WHERE k.conid = ?1 AND t.exchange_id = ?2 AND t.ticker = ?3 LIMIT 1";
/// IBKR's snapshot as IbkrVenue::conid_price reads it (`ibkr_venue::snapshot`): a pre-flight answer is asked again once. One still
/// without its price is a raised failure, never an answer kept: the next fill asks again.
async fn ibkr_snapshot(wire: &impl Transport, request: &HttpRequest, compute: &Arc<tokio::sync::Semaphore>) -> Fetch<(usize, Value)> {
    let answer = crate::venue::ibkr_venue::snapshot(ibkr::FIELD_LAST, || async move { let body = send(wire, request).await?; cpu(compute, move || decode(&body)).await }).await?;
    if crate::venue::ibkr_venue::is_preflight(&answer, ibkr::FIELD_LAST) { return Err(Failure::Raised(UNAVAILABLE.into())); }
    Ok((size(&answer), answer))
}
/// IBKR's most bars one history read answers.
const IBKR_MAX_BARS: i64 = 1000;
/// IBKR's daily history (Ibkr plan F1, D-IBKR-FIGURES: 2.x's get_candles answers `[]`): one read of `period` days back
/// from now, the start's own day included, at most IBKR_MAX_BARS; the closed bars from the start on. No paging.
async fn ibkr_page(wire: &impl Transport, series: &HttpRequest, tail: Option<i64>, now: i64, compute: &Arc<tokio::sync::Semaphore>, held: &mut SeriesBytes<'_>) -> Fetch<Vec<Bar>> {
    let timeframe = seconds(series);
    let start = series_start(series, tail)?;
    let days = (now.saturating_sub(start).div_euclid(86_400).saturating_add(1)).clamp(1, IBKR_MAX_BARS);
    let page = HttpRequest { method: "GET", base: series.base.clone(), path: ibkr::HISTORY_PATH.into(), body: None, not_after: None,
        query: vec![("bar", param(series, "bar").to_string()), ("conid", param(series, "symbol").to_string()), ("period", format!("{days}d"))] };
    let body = send(wire, &page).await?;
    let bars = cpu(compute, move || ibkr_rows(decode(&body)?, start, timeframe, now)).await?;
    held.take(bars.iter().map(Bar::size).sum())?;
    Ok(bars)
}
/// One IBKR history answer (provisional shape): `data`'s bars `{t (ms), o, h, l, c, v}`. No `data` is an empty series; an
/// answer that is no object, or a bar that is none, is unreadable. The closed ones from `start` on, in time order.
fn ibkr_rows(mut body: Value, start: i64, timeframe: i64, now: i64) -> Fetch<Vec<Bar>> {
    let unreadable = || Failure::Failed(UNAVAILABLE.into());
    if !body.is_object() { return Err(unreadable()); }
    let rows = match body.get_mut("data").map_or(Value::Null, Value::take) { Value::Array(rows) => rows, Value::Null => vec![], _ => return Err(unreadable()) };
    let mut out = vec![];
    for mut row in rows {
        if !row.is_object() { return Err(unreadable()); }
        let at = integer(&row["t"]).ok_or_else(unreadable)?.div_euclid(1000);
        if at >= start && at.saturating_add(timeframe) <= now {
            let open = row.get_mut("o").map_or(Value::Null, Value::take);
            Dec::to_d(&open)?;
            out.push(Bar { at, t: at.to_string().into(), o: open });
        }
    }
    out.sort_by_key(|bar| bar.at);
    Ok(out)
}
/// One Binance page: rows of `[open time in ms, open, high, low, close, volume, ...]`, the open a string. The closed ones,
/// at `Time.at(ms / 1000)`, and the last row's open time in ms as sent (closed or not), which decides where the walk goes.
fn binance_rows(body: Value, timeframe: i64, now: i64) -> Fetch<(Vec<Bar>, Option<i64>)> {
    let unreadable = || Failure::Failed(UNAVAILABLE.into());
    let Value::Array(rows) = body else { return Err(unreadable()) };
    let mut out = vec![];
    let mut last = None;
    for row in rows {
        let Value::Array(mut row) = row else { return Err(unreadable()) };
        let ms = row.first().and_then(Value::as_i64).ok_or_else(unreadable)?;
        let at = ms.div_euclid(1000);
        last = Some(ms);
        if at.saturating_add(timeframe) <= now {
            let open = row.get_mut(1).map_or(Value::Null, Value::take);
            Dec::to_d(&open)?;
            out.push(Bar { at, t: at.to_string().into(), o: open });
        }
    }
    Ok((out, last))
}
/// The answer's closed candles, each checked as a price, taken out of the answer: nothing of it is kept but these.
fn closed(mut body: Value, request: &HttpRequest, now: i64) -> Fetch<Vec<Bar>> {
    let bars = if request.path.starts_with("/v1beta3/") {
        let symbol = request.query.iter().find(|(k,_)| *k == "symbols").map_or("", |(_,v)| v);
        body.get_mut("bars").and_then(|bars| bars.get_mut(symbol))
    } else { body.get_mut("bars") };
    let Some(Value::Array(bars)) = bars.map(Value::take) else { return Err(Failure::Failed(UNAVAILABLE.into())); };
    let mut out = vec![];
    for mut bar in bars {
        let time = bar_time(&bar).ok_or_else(|| Failure::Failed(UNAVAILABLE.into()))?;
        if time.saturating_add(seconds(request)) <= now {
            // Validate even overlapping bars before a merge can discard them.
            bar_price(&bar)?;
            let t = bar["t"].as_str().unwrap_or_default().into(); // allow-swallow: bar_time read it as text above
            out.push(Bar { at: time, t, o: bar["o"].take() });
        }
    }
    Ok(out)
}
fn rewritten(old: &Bar, tail: &[Bar], adjusted: bool) -> Fetch<bool> {
    let Some(overlap) = tail.iter().find(|bar| bar.at == old.at) else { return Ok(adjusted) };
    // Decimals are local to this call and never survive an await or move to another thread.
    let before = Dec::to_d(&old.o)?;
    let after = Dec::to_d(&overlap.o)?;
    if before.is_zero() || after.is_zero() { return Ok(false); }
    let ratio = (&after - &before)?.div(&before)?;
    Ok(ratio > Dec::to_d(&serde_json::json!("0.001"))? || ratio < Dec::to_d(&serde_json::json!("-0.001"))?)
}
impl Cache {
    /// Bound the retained wire representation, independently of the decimal budget.
    pub fn bytes(&self) -> usize { self.bytes.get() }
    fn add(&self, size: usize) { self.bytes.set(self.bytes.get().saturating_add(size)); }
    fn sub(&self, size: usize) { self.bytes.set(self.bytes.get().saturating_sub(size)); }
    fn remove_entry(&self, key: &str) { if let Some(entry) = self.entries.borrow_mut().remove(key) { self.sub(entry.size); } }
    fn remove_head(&self, key: &str) { if let Some(head) = self.heads.borrow_mut().remove(key) { self.sub(head.size); } }
    pub fn producer(&self)->&Option<Producer> { &self.origin }
    /// What the cache's figures are made under: recorded by every fill, one that made no request too.
    pub fn produced_by(&mut self, producer: Producer) { self.origin = Some(producer); }
    pub fn stamp(&self) -> Option<At> { self.stamp }
    pub fn with_fx(mut self, fx: Arc<FxStore>) -> Self { self.fx = Some(fx); self }
    /// The install's held conversions this cache reads, when it was given them.
    pub fn fx_store(&self) -> Option<&Arc<FxStore>> { self.fx.as_ref() }
    /// Whether the conversions kept figures read (`deps`) still hold at `now` for the provider configured now. Figures that
    /// read none hold without a store.
    pub fn fx_current(&self, deps: &FxDeps, identity: &str, now: i64) -> bool {
        deps.pairs.is_empty() || self.fx.as_ref().is_some_and(|fx| fx.current(deps, identity, now))
    }
    pub fn set_stamp(&mut self, at: At) { self.stamp = Some(at); self.rendered = Rendered::default(); }
    /// What `keep` kept under `key` for this cache.
    pub fn kept(&self, key: &str) -> Option<Arc<Value>> {
        self.rendered.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }
    /// Keeps what was rendered from this cache under `key`, for every clone of it. A handful of keys (a locale and a
    /// path prefix each, with or without a form token) per cache; past that the oldest goes.
    pub fn keep(&self, key: String, value: Arc<Value>) {
        let mut rendered = self.rendered.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        rendered.retain(|(k, _)| *k != key);
        if rendered.len() >= 8 { rendered.remove(0); }
        rendered.push((key, value));
    }
    /// Expired entries and heads go first, oldest first: what `admit` makes room with before it refuses anything.
    fn evict_expired(&self, now: i64) {
        let mut entries: Vec<(i64, String)> = self.entries.borrow().iter().filter(|(_, e)| e.until <= now).map(|(k, e)| (e.until, k.clone())).collect();
        entries.sort();
        for (_, key) in entries { self.remove_entry(&key); }
        let mut heads: Vec<(i64, String)> = self.heads.borrow().iter().filter(|(_, h)| h.until <= now).map(|(k, h)| (h.until, k.clone())).collect();
        heads.sort();
        for (_, key) in heads { self.remove_head(&key); }
    }
    /// The one admission rule for every answer the cache keeps (an entry, and a series' head with it): a replacement reuses
    /// its key's slot and counts only its size difference; a new key needs a free slot (MAX_ENTRIES, entries and heads
    /// apart); and the cache after it stays within CACHE_BYTES. Nothing kept is removed to make room but what has expired.
    fn admit(&self, key: &str, entry: usize, head: Option<usize>, now: i64) -> bool {
        self.evict_expired(now);
        let (entries, heads) = (self.entries.borrow(), self.heads.borrow());
        let old_entry = entries.get(key).map(|e| e.size);
        let old_head = heads.get(key).map(|h| h.size);
        if old_entry.is_none() && entries.len() >= MAX_ENTRIES { return false; }
        if head.is_some() && old_head.is_none() && heads.len() >= MAX_ENTRIES { return false; }
        // A head is replaced only by a head: an answer with none leaves the stored series as it is.
        let replaced = old_entry.unwrap_or(0) + head.map_or(0, |_| old_head.unwrap_or(0));
        self.bytes().saturating_sub(replaced).saturating_add(entry).saturating_add(head.unwrap_or(0)) <= CACHE_BYTES
    }
    /// An answer refused for room: a settled failure for every pass on this cache (`Reader::get`) until the next fill.
    fn refuse(&self, key: String, now: i64) {
        let mut refused = self.refused.borrow_mut();
        refused.retain(|_, until| *until > now);
        // ponytail: past MAX_ENTRIES refusals one goes unrecorded and is asked for again by the next pass of this fill.
        if refused.len() < MAX_ENTRIES || refused.contains_key(&key) { refused.insert(key, now.saturating_add(PRICE_TTL)); }
    }
    /// A new fill asks again for what an earlier one had no room for.
    pub fn clear_refusals(&self) { self.refused.borrow_mut().clear(); }
    /// Every demand answered, eight requests at a time, with no CPU work on the runtime's thread (`cpu`). Demands past
    /// MAX_ENTRIES are refused (`refuse`) for this fill, so the holdings that were admitted keep their figures.
    pub async fn fill_bounded(&mut self, wire: &impl Transport, mut demands: Vec<HttpRequest>, now: i64, compute: &Arc<tokio::sync::Semaphore>) {
        use futures_util::stream::{self, StreamExt};
        self.rendered = Rendered::default();
        // A wire with an Alpaca key makes its answers under it. One without makes them for an account with no usable key
        // (what the fill recorded, `produced_by`), never under a key it does not carry.
        self.origin = match wire.producer() {
            Some(version) => Some(self.origin.take().filter(|p| same_key(p.alpaca(), Some(&version))).unwrap_or_else(|| Producer::alpaca_key(version))),
            None => self.origin.take().filter(|p| p.alpaca().is_none()),
        };
        let producer = wire.producer();
        if demands.len() > MAX_ENTRIES { for request in demands.split_off(MAX_ENTRIES) { self.refuse(key(&request), now); } }
        // What each candle demand starts from: its stored head, unless another key's head or an expired one.
        let jobs: Vec<(HttpRequest, Option<Arc<[Bar]>>)> = demands.into_iter().map(|request| {
            let cache_key = key(&request);
            // A head made with no key is current for a fill with no key (the same account's: `Service` keys caches by identity).
            if self.heads.borrow().get(&cache_key).is_some_and(|h|(h.origin.is_some()||wire.producer().is_some())&&!crate::engine::model::current_for(h.origin.as_ref(),wire.producer().as_ref()).is_fresh()) { self.remove_head(&cache_key); }
            let old = is_series(&request).then(|| self.heads.borrow().get(&cache_key).filter(|h| h.until > now).map(|h| h.bars.clone())).flatten();
            (request, old)
        }).collect();
        let in_flight = AtomicUsize::new(0);
        let mut answers = stream::iter(jobs).map(|(request, old)| answer(wire, request, old, now, compute, &in_flight)).buffer_unordered(8);
        while let Some(answer) = answers.next().await {
            if !self.admit(&answer.key, answer.size, answer.head.as_ref().map(|(_, size)| *size), now) { self.refuse(answer.key, now); continue; }
            self.refused.borrow_mut().remove(&answer.key);
            if let Some((bars, size)) = answer.head {
                self.remove_head(&answer.key);
                self.heads.borrow_mut().insert(answer.key.clone(), Head { until: now.saturating_add(CANDLE_TTL), bars, origin: producer.clone(), size });
                self.add(size);
            }
            self.remove_entry(&answer.key);
            self.entries.borrow_mut().insert(answer.key, Entry { until: now.saturating_add(PRICE_TTL), value: answer.value, origin: producer.clone(), size: answer.size });
            self.add(answer.size);
        }
    }
    /// `fill_bounded` under a permit of its own: for a caller with no figures service (a test, a harness).
    pub async fn fill(&mut self, wire: &impl Transport, demands: Vec<HttpRequest>, now: i64) {
        self.fill_bounded(wire, demands, now, &Arc::new(tokio::sync::Semaphore::new(1))).await
    }
}

pub struct Reader<'a> { cache: &'a Cache, now: i64, demands: RefCell<BTreeMap<String, HttpRequest>>, symbols: Option<Vec<String>>, current:Option<&'a rusqlite::Connection>,
    fx: Option<FxSnapshot>, fx_demands: RefCell<std::collections::BTreeSet<(String, String)>>, fx_used: RefCell<BTreeMap<String, u64>> }
impl<'a> Reader<'a> {
    pub fn new(cache: &'a Cache, now: i64) -> Self { Self { cache, now, demands: RefCell::default(), symbols: None, current:None, fx: None, fx_demands: RefCell::default(), fx_used: RefCell::default() } }
    /// Conversions answered from the held ones (`MarketData::held_rate`); one not held is a demand (`fx_demands`).
    pub fn with_fx(mut self, fx: FxSnapshot) -> Self { self.fx = Some(fx); self }
    /// The conversions this reader was asked for and does not hold: (from, to).
    pub fn fx_demands(&self) -> Vec<(String, String)> { self.fx_demands.borrow().iter().cloned().collect() }
    /// The held conversions it answered with.
    pub fn fx_deps(&self) -> FxDeps { FxDeps { identity: self.fx.as_ref().map(|fx| fx.identity.clone()).unwrap_or_default(), pairs: self.fx_used.borrow().clone(), shown: None } }
    pub fn with_current(mut self,c:&'a rusqlite::Connection)->Self { self.current=Some(c);self }
    /// Whether this pass still waits on reads: market data or a conversion it asked for and does not hold. A settled failure
    /// (an error answer, a venue this reader cannot read) is not pending: it stays with its holding or bot, as 2.x rescues
    /// it there, and never fails the rest of the account's figures.
    pub fn pending(&self) -> bool { !self.demands.borrow().is_empty() || !self.fx_demands.borrow().is_empty() }
    pub fn with_symbols(mut self, symbols: Vec<String>) -> Self { self.symbols = Some(symbols); self }
    pub fn demands(&self) -> Vec<HttpRequest> { self.demands.borrow().values().cloned().collect() }
    /// An IBKR ticker's conid: its code (`tickers.ticker`, the catalogue's conid, in its canonical digits) where `ibkr_conids`
    /// maps that conid to the ticker's base asset, found by its primary key. None for any other code, or with no connection
    /// (the unbound harness).
    fn ibkr_conid(&self, venue: &Venue, code: &str) -> Fetch<Option<i64>> {
        let Some(c) = self.current else { return Ok(None) };
        let Some(conid) = code.parse::<i64>().ok().filter(|conid| conid.to_string() == code) else { return Ok(None) };
        rusqlite::OptionalExtension::optional(c.query_row(IBKR_CONID, rusqlite::params![conid, venue.exchange_id, code], |r| r.get(0)))
            .map_err(|_| Failure::Failed(UNAVAILABLE.into()))
    }
    /// The venue's listings that are available (`tickers.available`), as Exchanges::Hyperliquid#get_tickers_prices keeps its
    /// mids to them; None with no connection (the unbound harness), which keeps every mid.
    fn available_tickers(&self, venue: &Venue) -> Fetch<Option<std::collections::BTreeSet<String>>> {
        let Some(c) = self.current else { return Ok(None) };
        let read = || -> rusqlite::Result<std::collections::BTreeSet<String>> {
            let mut statement = c.prepare_cached("SELECT ticker FROM tickers WHERE exchange_id = ?1 AND available = 1")?;
            let rows = statement.query_map([venue.exchange_id], |r| r.get::<_, String>(0))?;
            rows.collect()
        };
        read().map(Some).map_err(|_| Failure::Failed(UNAVAILABLE.into()))
    }
    fn get(&self, request: HttpRequest) -> Fetch<Answer> {
        let fresh=|origin:&Option<crate::engine::model::CredentialVersion>|->Result<bool,Failure> {
            let Some(c)=self.current else { return Ok(true) }; // The unbound numerical harness reads no stored credentials.
            // An answer is the cache's producer's (its key, or no key), and that producer is still the account's.
            let Some(producer)=self.cache.origin.as_ref() else { return Ok(false) };
            if !same_key(origin.as_ref(),producer.alpaca()){return Ok(false)}
            producer.is_current(c).map_err(|_|Failure::Failed(UNAVAILABLE.into()))
        };
        let key = key(&request);
        // An answer the cache had no room for is settled for this cache: asked again only by the next fill.
        if self.cache.refused.borrow().get(&key).is_some_and(|until| *until > self.now) { return Err(Failure::Failed(UNAVAILABLE.into())); }
        if let Some(entry)=self.cache.entries.borrow().get(&key){fresh(&entry.origin)?;}
        if let Some(head)=self.cache.heads.borrow().get(&key){fresh(&head.origin)?;}
        if self.cache.entries.borrow().get(&key).is_some_and(|e|!fresh(&e.origin).unwrap_or(false)){let gone=self.cache.entries.borrow_mut().remove(&key);if let Some(e)=gone{self.cache.sub(e.size);}}
        if self.cache.heads.borrow().get(&key).is_some_and(|h|!fresh(&h.origin).unwrap_or(false)){let gone=self.cache.heads.borrow_mut().remove(&key);if let Some(h)=gone{self.cache.sub(h.size);}}
        if is_series(&request) {
            if let Some(entry) = self.cache.entries.borrow().get(&key).filter(|entry| fresh(&entry.origin).unwrap_or(false) && entry.until > self.now) {
                return entry.value.clone();
            }
            if let Some(head) = self.cache.heads.borrow().get(&key).filter(|head| fresh(&head.origin).unwrap_or(false) && head.until > self.now && head.bars.last().is_some_and(|bar| self.now < bar.at.saturating_add(2 * seconds(&request)))) {
                return Ok(Answer::Bars(head.bars.clone()));
            }
        } else if let Some(entry) = self.cache.entries.borrow().get(&key).filter(|entry| fresh(&entry.origin).unwrap_or(false) && entry.until > self.now) { return entry.value.clone(); }
        self.demands.borrow_mut().insert(key, request);
        Err(Failure::Failed(UNAVAILABLE.into()))
    }
}

/// Whether the figures read this venue's market data at all. A venue they do not read yet has no prices or candles here,
/// which is no failure of the venue's: its bots show what is known without a price, and no note that it did not answer.
pub fn reads(venue: &Venue) -> bool { crate::venue::registry::row(&venue.exchange_type).is_some_and(|r| r.figures.is_some()) }
/// The (user, conid) pairs whose latest IBKR snapshot said the login has no market-data subscription for them (field 6509
/// `N…`), as the answers arrive (`note_ibkr_answer`). Their bots take the path of a venue the figures do not read: what is
/// known without a price, and no note that the venue did not answer (`notes`).
// ponytail: in-process, lost on a restart until the next fill's answers note it again; G1 settles subscriptions.
static IBKR_UNSUBSCRIBED: Mutex<std::collections::BTreeSet<(i64, String)>> = Mutex::new(std::collections::BTreeSet::new());
fn unsubscribed() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<(i64, String)>> { IBKR_UNSUBSCRIBED.lock().unwrap_or_else(std::sync::PoisonError::into_inner) }
/// An IBKR answer user `user`'s login gave to `request`: a snapshot notes whether its conid is subscribed.
pub fn note_ibkr_answer(user: i64, request: &HttpRequest, body: &str) {
    if request.path != ibkr::SNAPSHOT_PATH { return; }
    let conid = param(request, "conids").to_string();
    let Ok(answer) = crate::venue::http::decode_json(body) else { return };
    if ibkr::snapshot_last(&answer, &conid) == ibkr::Last::Unsubscribed { unsubscribed().insert((user, conid)); } else { unsubscribed().remove(&(user, conid)); }
}
/// Whether a bot's stale figures carry the note that its venue did not answer: the figures read the venue, and none of the
/// bot's IBKR conids is one its owner's login has no subscription for.
pub fn notes(venue: &Venue, user: i64, tickers: &[Ticker]) -> bool {
    reads(venue) && (venue.exchange_type != ibkr::IBKR || { let held = unsubscribed(); !tickers.iter().any(|t| held.contains(&(user, t.ticker.clone()))) })
}
/// IBKR's bar for the timeframes the chart asks for: daily only (F1).
fn ibkr_bar(timeframe: i64) -> Option<&'static str> { (timeframe == 86_400).then_some("1d") }
/// Whether the figures read this venue's candles.
fn reads_candles(venue: &Venue) -> bool { crate::venue::registry::row(&venue.exchange_type).and_then(|r| r.figures).is_some_and(|f| f.candles()) }
/// Exchanges::Kucoin#get_candles' interval names, for the timeframes the chart asks for (`chart::timeframe`). 2.x's 3 days
/// and 1 month are rebuilt from 1day/1week candles; the chart never asks for them, so they have no series here.
fn kucoin_type(timeframe: i64) -> Option<&'static str> {
    Some(match timeframe { 60 => "1min", 300 => "5min", 900 => "15min", 1800 => "30min", 3600 => "1hour", 14400 => "4hour", 86_400 => "1day", 604_800 => "1week", _ => return None })
}
/// Exchanges::Binance#get_candles' interval names, for the same timeframes (3 days and 1 month are never asked for).
fn binance_interval(timeframe: i64) -> Option<&'static str> {
    Some(match timeframe { 60 => "1m", 300 => "5m", 900 => "15m", 1800 => "30m", 3600 => "1h", 14400 => "4h", 86_400 => "1d", 604_800 => "1w", _ => return None })
}
/// Exchanges::Mexc#get_candles' interval names: Binance's, but the hour is `60m` and the week `1W`.
fn mexc_interval(timeframe: i64) -> Option<&'static str> {
    Some(match timeframe { 3600 => "60m", 604_800 => "1W", _ => return binance_interval(timeframe) })
}
/// Exchanges::Bingx#get_tickers_prices over the whole answer: a `code` other than 0 (none reads as 0, as `nil.to_i`) is
/// the venue's failure; otherwise the rows of `data` (`bingx::ticker_prices`).
fn bingx_prices(body: &Value) -> Result<Vec<(String, crate::v2::BigDec)>, crate::venue::VenueError> {
    if bingx::code(body).unwrap_or(0) != 0 { return Err(crate::venue::VenueError::Rejected(vec![])); }
    bingx::ticker_prices(crate::venue::dig_or_raise(body, "data")?)
}
/// Exchanges::Bitvavo#get_candles' intervals: Binance's names; 2.x reads the week as daily candles rebuilt (the chart asks
/// for a day at most).
fn bitvavo_interval(timeframe: i64) -> Option<&'static str> { if timeframe == 604_800 { None } else { binance_interval(timeframe) } }
/// Exchanges::Bitget#get_candles' granularities, for the timeframes the chart asks for (a day at most).
fn bitget_granularity(timeframe: i64) -> Option<&'static str> {
    Some(match timeframe { 60 => "1min", 300 => "5min", 900 => "15min", 1800 => "30min", 3600 => "1h", 14400 => "4h", 86_400 => "1day", _ => return None })
}
/// Exchanges::Bybit#get_candles' intervals, for the timeframes the chart asks for (a day at most).
fn bybit_interval(timeframe: i64) -> Option<&'static str> {
    Some(match timeframe { 60 => "1", 300 => "5", 900 => "15", 1800 => "30", 3600 => "60", 14400 => "240", 86_400 => "D", _ => return None })
}
/// Exchanges::Bybit#get_tickers_prices over the whole answer: a retCode other than the Integer 0 is the venue's failure;
/// otherwise the rows of `result.list` (`bybit::ticker_prices`).
fn bybit_prices(body: &Value) -> Result<Vec<(String, crate::v2::BigDec)>, crate::venue::VenueError> {
    if body.get("retCode").and_then(Value::as_i64) != Some(0) { return Err(crate::venue::VenueError::Rejected(vec![])); }
    bybit::ticker_prices(body)
}
/// The engine's timeframe for the chart's (`chart::timeframe`): the natives every venue reads, a day at most.
fn chart_timeframe(seconds: i64) -> Option<crate::engine::candles::Timeframe> {
    use crate::engine::candles::Timeframe::*;
    [Minute, FiveMinutes, FifteenMinutes, ThirtyMinutes, Hour, FourHours, Day].into_iter().find(|t| t.seconds() == seconds)
}
/// Exchanges::Gemini#get_candles' native resolution (`gemini::candle_resolution`); a timeframe 2.x builds (4 hours) has no
/// series here, as the chart never asks for one.
fn gemini_resolution(timeframe: i64) -> Option<&'static str> {
    let (resolution, built) = gemini::candle_resolution(chart_timeframe(timeframe)?);
    built.is_none().then_some(resolution)
}
/// Exchanges::Hyperliquid#get_candles' interval (`hyperliquid::candle_interval`), all native up to a day.
fn hyperliquid_interval(timeframe: i64) -> Option<&'static str> { chart_timeframe(timeframe).map(hyperliquid::candle_interval) }
/// Exchanges::Coinbase#get_candles' granularity (`coinbase::candle_granularity`); 4 hours, which 2.x builds from two-hourly,
/// has no series here.
fn coinbase_granularity(timeframe: i64) -> Option<&'static str> {
    let (granularity, length) = coinbase::candle_granularity(chart_timeframe(timeframe)?);
    (length == timeframe).then_some(granularity)
}
/// Exchanges::Kraken#get_candles' OHLC intervals in minutes, for the same timeframes (2.x reads 3 days, 1 week and 1
/// month as daily candles rebuilt; the chart never asks for them).
fn kraken_interval(timeframe: i64) -> Option<&'static str> {
    use crate::venue::kraken::{builds, OHLC_INTERVALS};
    OHLC_INTERVALS.iter().find(|(t, _)| t.seconds() == timeframe && !builds(*t)).map(|(_, i)| *i)
}
const ALL_TICKERS: &str = "/api/v1/market/allTickers";

impl MarketData for Reader<'_> {
    fn prices(&self, venue: &Venue, symbols: &[String]) -> Fetch<Vec<(String, Member<Dec>)>> {
        if !reads(venue) { return Err(Failure::Failed(UNAVAILABLE.into())); }
        if venue.exchange_type == crate::venue::kucoin::KUCOIN {
            // Exchanges::Kucoin#get_tickers_prices: the whole market, its symbols ignored, one read for every KuCoin bot.
            let request = HttpRequest { method: "GET", base: crate::venue::kucoin::URL.into(), path: ALL_TICKERS.into(), query: vec![], body: None, not_after: None };
            return match self.get(request)? {
                Answer::Json(body) => crate::venue::kucoin::all_tickers(&body).map(|rows| rows.into_iter().map(|(symbol, price)| (symbol, Dec::venue_number(&Value::String(price.to_s_f())))).collect()).map_err(|_| Failure::Failed(UNAVAILABLE.into())),
                Answer::Bars(_) => Err(Failure::Failed(UNAVAILABLE.into())),
            };
        }
        // The venues whose get_tickers_prices reads the whole market, its symbols ignored, one read for every bot of the venue:
        // Binance's ticker/price (Binance.US's too, at its host), MEXC's (Binance's shape), Bitrue's ticker/24hr, BingX's
        // market/ticker, Bitvavo's ticker/price, Bitget's market/tickers, Bybit's spot market/tickers, Gemini's pricefeed and
        // Coinbase's market/products.
        type Parse = fn(&Value) -> Result<Vec<(String, crate::v2::BigDec)>, crate::venue::VenueError>;
        let whole_market = crate::venue::registry::row(&venue.exchange_type).and_then(|row| Some((row.base, match row.figures? {
            Figures::Binance => (crate::venue::binance::TICKER_PRICE, crate::venue::binance::ticker_prices as Parse, None),
            Figures::Mexc => (mexc::TICKER_PRICE, mexc::ticker_prices as Parse, None),
            Figures::Bitrue => (bitrue::TICKER_24HR, bitrue::ticker_prices as Parse, None),
            Figures::Bingx => (bingx::TICKER, bingx_prices as Parse, None),
            Figures::Bitvavo => (bitvavo::TICKER_PRICE, bitvavo::ticker_prices as Parse, None),
            Figures::Bitget => (bitget::TICKERS_PATH, bitget::ticker_prices as Parse, None),
            Figures::Bybit => (bybit::TICKERS_PATH, bybit_prices as Parse, Some(("category", "spot"))),
            Figures::Gemini => (gemini::PRICE_FEED, gemini::price_feed as Parse, None),
            Figures::Coinbase => (coinbase::PRODUCTS, coinbase::ticker_prices as Parse, None),
            Figures::Okx => (okx::TICKERS_PATH, okx::ticker_prices as Parse, Some(("instType", "SPOT"))),
            _ => return None,
        })));
        if let Some((base, (path, parse, query))) = whole_market {
            let query = query.into_iter().map(|(k, v)| (k, v.to_string())).collect();
            let request = HttpRequest { method: "GET", base: base.into(), path: path.into(), query, body: None, not_after: None };
            return match self.get(request)? {
                Answer::Json(body) => parse(&body).map(|rows| rows.into_iter().map(|(symbol, price)| (symbol, Dec::venue_number(&Value::String(price.to_s_f())))).collect()).map_err(|_| Failure::Failed(UNAVAILABLE.into())),
                Answer::Bars(_) => Err(Failure::Failed(UNAVAILABLE.into())),
            };
        }
        if let Some(row) = crate::venue::registry::row(&venue.exchange_type).filter(|row| row.figures == Some(Figures::Hyperliquid)) {
            // Exchanges::Hyperliquid#get_tickers_prices: allMids (POST /info), one read for every bot of the venue, kept to the
            // venue's available listings as they stand at this pass (D-A13-HL-AVAILABLE-NOW).
            let request = HttpRequest { method: "POST", base: row.base.into(), path: hyperliquid::INFO.into(), query: vec![], not_after: None,
                body: Some(serde_json::json!({ "type": "allMids" })) };
            let Answer::Json(body) = self.get(request)? else { return Err(Failure::Failed(UNAVAILABLE.into())) };
            let mids = hyperliquid::mids(&body).map_err(|_| Failure::Failed(UNAVAILABLE.into()))?;
            let available = self.available_tickers(venue)?;
            return Ok(mids.into_iter().filter(|(coin, _)| available.as_ref().is_none_or(|listed| listed.contains(coin)))
                .map(|(coin, price)| (coin, Dec::venue_number(&Value::String(price.to_s_f())))).collect());
        }
        if let Some(row) = crate::venue::registry::row(&venue.exchange_type).filter(|row| row.figures == Some(Figures::Ibkr)) {
            // IBKR (F1, D-IBKR-FIGURES: 2.x's get_tickers_prices answers `{}`): one snapshot per conid, every one asked for
            // in the same pass. A code with no conid, no last price, a zero one, or none for want of a subscription is absent;
            // a failed read fails the bot's prices.
            let mut out = vec![];
            let mut failed = None;
            let mut codes: Vec<&String> = symbols.iter().collect();
            codes.sort_unstable(); codes.dedup();
            for code in codes {
                let Some(conid) = self.ibkr_conid(venue, code)? else { continue };
                let conid = conid.to_string();
                let request = HttpRequest { method: "GET", base: row.base.into(), path: ibkr::SNAPSHOT_PATH.into(), body: None, not_after: None,
                    query: vec![("conids", conid.clone()), ("fields", format!("{},{}", ibkr::FIELD_LAST, ibkr::FIELD_AVAILABILITY))] };
                match self.get(request) {
                    Ok(Answer::Json(body)) => if let ibkr::Last::Price(text) = ibkr::snapshot_last(&body, &conid) {
                        let price = Dec::venue_number(&Value::String(text));
                        if !price.as_ref().is_ok_and(Dec::is_zero) { out.push((code.clone(), price)); }
                    },
                    Ok(Answer::Bars(_)) => { failed.get_or_insert(Failure::Failed(UNAVAILABLE.into())); }
                    Err(error) => { failed.get_or_insert(error); }
                }
            }
            return match failed { Some(error) => Err(error), None => Ok(out) };
        }
        if let Some(row) = crate::venue::registry::row(&venue.exchange_type).filter(|row| row.figures == Some(Figures::Kraken)) {
            // Exchanges::Kraken#get_tickers_prices(symbols:): the bulk Ticker, kept to the bot's codes, then one Ticker per
            // code it did not return. Each read is held for every bot of the fill; a failed one fails this bot's prices.
            let ticker = |query: Vec<(&'static str, String)>| HttpRequest { method: "GET", base: row.base.into(), path: KRAKEN_TICKER.into(), query, body: None, not_after: None };
            let price = |p: crate::v2::BigDec| Dec::venue_number(&Value::String(p.to_s_f()));
            let Answer::Json(body) = self.get(ticker(vec![]))? else { return Err(Failure::Failed(UNAVAILABLE.into())) };
            let (prices, missing) = crate::venue::kraken::ticker_prices(&body, symbols).map_err(|_| Failure::Failed(UNAVAILABLE.into()))?;
            let mut out: Vec<(String, Member<Dec>)> = prices.into_iter().map(|(code, p)| (code, price(p))).collect();
            // Every missing code is asked for in the same pass, so a bot's fallbacks take one round of the fill, not one each.
            // 2.x asks them one by one and stops at the first failure; the first failure in its order is the one returned.
            let mut failed = None;
            for code in missing {
                // An xStock is asked for with its class (D-KRAKEN-TOKENIZED): the bulk read is the currency class only.
                match self.get(ticker(crate::venue::kraken::ticker_query(&code))) {
                    Ok(Answer::Json(body)) => match crate::venue::kraken::pair_price(&body, &code) {
                        Ok(Some(p)) => out.push((code, price(p))),
                        Ok(None) => {}
                        Err(_) => { failed.get_or_insert(Failure::Failed(UNAVAILABLE.into())); }
                    },
                    Ok(Answer::Bars(_)) => { failed.get_or_insert(Failure::Failed(UNAVAILABLE.into())); }
                    Err(error) => { failed.get_or_insert(error); }
                }
            }
            return match failed { Some(error) => Err(error), None => Ok(out) };
        }
        // The account's names make one shared request per kind (`with_symbols`). A failed one fails only a caller that
        // asks for a symbol of its kind, as 2.x asks per bot (Exchanges::Alpaca#get_tickers_prices with the bot's own
        // symbols): a stock basket never sees the crypto quote fail.
        let asks = |crypto: bool| symbols.iter().any(|s| s.contains('/') == crypto);
        let symbols = self.symbols.as_deref().unwrap_or(symbols);
        let mut prices = vec![];
        let mut failed = None;
        for crypto in [false, true] {
            let mut names: Vec<&str> = symbols.iter().filter(|s| s.contains('/') == crypto).map(String::as_str).collect();
            names.sort_unstable(); names.dedup();
            if names.is_empty() { continue; }
            let path = if crypto { "/v1beta3/crypto/us/latest/trades" } else { "/v2/stocks/snapshots" };
            match self.get(request(path, vec![("symbols", names.join(","))])) {
                Err(_) | Ok(Answer::Bars(_)) if !asks(crypto) => {}
                Err(error) => failed = Some(error),
                Ok(Answer::Bars(_)) => failed = Some(Failure::Failed(UNAVAILABLE.into())),
                Ok(Answer::Json(body)) => {
                    let entries = if crypto { &body["trades"] } else { &*body };
                    let Some(entries) = entries.as_object() else { if asks(crypto) { failed = Some(Failure::Failed(UNAVAILABLE.into())); } continue; };
                    for (code, item) in entries {
                        let price = if crypto { &item["p"] } else { &item["latestTrade"]["p"] };
                        // Owner ruling: absent trades carry no price. A reported numeric zero remains a price.
                        if !price.is_null() { prices.push((code.clone(), Dec::venue_number(price))); }
                    }
                }
            }
        }
        match failed { Some(error) => Err(error), None => Ok(prices) }
    }
    fn candles(&self, venue: &Venue, ticker: &Ticker, since: At, timeframe: i64, restated: bool) -> Fetch<Vec<(At, Dec)>> {
        // A venue this reader cannot read has no candles, as it has no prices (`prices`): that holding goes without a
        // grid, and the pass is not marked failed, which would fail every bot's figures.
        if !reads_candles(venue) { return Err(Failure::Failed(UNAVAILABLE.into())); }
        // CandleSeriesCache's series for (ticker, since, timeframe): every venue but Alpaca has one history, so `restated` names
        // the same series. The key is the series, not a page: its pages move with now (`pages`), the
        // key does not.
        // `since` in whole seconds, as a venue's start parameter reads it (`to_i`); `up`: the first whole second at or after
        // it, for a venue whose series is only filtered by it (Gemini's `c[0] >= start_at`: a candle a fraction before the
        // start is left out).
        let venue_series_at = |base: &str, path: &str, name: Option<(&'static str, &'static str)>, up: bool| -> Fetch<HttpRequest> {
            let Some((param, name)) = name else { return Err(Failure::Failed(UNAVAILABLE.into())) };
            let since = since.0.div_euclid(1_000_000_000) + i64::from(up && since.0.rem_euclid(1_000_000_000) != 0);
            let mut query = vec![(param, name.to_string()), ("since", since.to_string()), ("symbol", ticker.ticker.clone())];
            query.sort();
            Ok(HttpRequest { method: "GET", base: base.into(), path: path.into(), body: None, not_after: None, query })
        };
        let venue_series = |base: &str, path: &str, name: Option<(&'static str, &'static str)>| venue_series_at(base, path, name, false);
        let series = match crate::venue::registry::row(&venue.exchange_type).and_then(|row| Some((row, row.figures?))) {
            Some((row, Figures::Kucoin)) => Some(venue_series(row.base, KUCOIN_CANDLES, kucoin_type(timeframe).map(|name| ("type", name)))?),
            Some((row, Figures::Binance)) => Some(venue_series(row.base, BINANCE_KLINES, binance_interval(timeframe).map(|name| ("interval", name)))?),
            Some((row, Figures::Kraken)) => Some(venue_series(row.base, KRAKEN_OHLC, kraken_interval(timeframe).map(|name| ("interval", name)))?),
            Some((row, Figures::Mexc)) => Some(venue_series(row.base, mexc::KLINES, mexc_interval(timeframe).map(|name| ("interval", name)))?),
            // Bitrue's scales and BingX's intervals are Binance's names (Bitrue's `scale` is named in its pages).
            Some((row, Figures::Bitrue)) => Some(venue_series(row.base, bitrue::KLINE, binance_interval(timeframe).map(|name| ("interval", name)))?),
            Some((row, Figures::Bingx)) => Some(venue_series(row.base, bingx::KLINE, binance_interval(timeframe).map(|name| ("interval", name)))?),
            // Bitvavo's path names the market; Bitget's `granularity` is named in its pages.
            Some((row, Figures::Bitvavo)) => Some(venue_series(row.base, &format!("/v2/{}/candles", ticker.ticker), bitvavo_interval(timeframe).map(|name| ("interval", name)))?),
            Some((row, Figures::Bitget)) => Some(venue_series(row.base, bitget::CANDLES_PATH, bitget_granularity(timeframe).map(|name| ("interval", name)))?),
            Some((row, Figures::Okx)) => Some(venue_series(row.base, okx::CANDLES, okx_bar(timeframe).map(|name| ("interval", name)))?),
            Some((row, Figures::Bybit)) => Some(venue_series(row.base, bybit::KLINE_PATH, bybit_interval(timeframe).map(|name| ("interval", name)))?),
            // Gemini's path names the pair and the resolution; Hyperliquid's series is POST /info (`is_hyperliquid_series`);
            // Coinbase's path names the product.
            Some((row, Figures::Gemini)) => { let resolution = gemini_resolution(timeframe);
                Some(venue_series_at(row.base, &format!("/v2/candles/{}/{}", ticker.ticker, resolution.unwrap_or_default()), resolution.map(|name| ("interval", name)), true)?) }
            Some((row, Figures::Hyperliquid)) => Some(HttpRequest { method: "POST",
                ..venue_series(row.base, hyperliquid::INFO, hyperliquid_interval(timeframe).map(|name| ("interval", name)))? }),
            Some((row, Figures::Coinbase)) => Some(venue_series(row.base, &format!("/api/v3/brokerage/market/products/{}/candles", ticker.ticker), coinbase_granularity(timeframe).map(|name| ("interval", name)))?),
            // IBKR's code is its conid (`tickers.ticker`), read only where `ibkr_conids` maps it to the ticker's asset.
            Some((row, Figures::Ibkr)) => match self.ibkr_conid(venue, &ticker.ticker)? {
                Some(_) => Some(venue_series(row.base, ibkr::HISTORY_PATH, ibkr_bar(timeframe).map(|name| ("bar", name)))?),
                None => return Err(Failure::Failed(UNAVAILABLE.into())),
            },
            _ => None,
        };
        if let Some(series) = series {
            let Answer::Bars(bars) = self.get(series)? else { return Err(Failure::Failed(UNAVAILABLE.into())) };
            return bars.iter().map(|bar| {
                let at = chrono::DateTime::from_timestamp(bar.at, 0).and_then(At::from_utc).ok_or_else(|| Failure::Failed(UNAVAILABLE.into()))?;
                Ok((at, Dec::to_d(&bar.o)?))
            }).collect();
        }
        let result = (|| {
            let start = since.utc().format("%Y-%m-%dT%H:%M:%SZ").to_string();
            let name = match timeframe { 60 => "1Min", 300 => "5Min", 900 => "15Min", 1800 => "30Min", 3600 => "1Hour", 14400 => "4Hour", 604800 => "1Week", 2592000 => "1Month", _ => "1Day" };
            let crypto = ticker.base_category.as_deref() == Some("Cryptocurrency");
            let (path, query) = if crypto {
                ("/v1beta3/crypto/us/bars".to_string(), vec![("limit", "10000".into()), ("start", start), ("symbols", ticker.ticker.clone()), ("timeframe", name.into())])
            } else {
                let code: String = form_urlencoded::byte_serialize(ticker.base.as_bytes()).collect();
                let mut query = vec![];
                if restated { query.push(("adjustment", "split".into())); }
                query.extend([("limit", "10000".into()), ("start", start), ("timeframe", name.into())]);
                (format!("/v2/stocks/{code}/bars"), query)
            };
            let Answer::Bars(bars) = self.get(request(&path, query))? else { return Err(Failure::Failed(UNAVAILABLE.into())) };
            bars.iter().map(|bar| {
                let at = chrono::DateTime::parse_from_rfc3339(&bar.t).ok().and_then(|t| At::from_utc(t.to_utc()))
                    .ok_or_else(|| Failure::Failed(UNAVAILABLE.into()))?;
                Ok((at, Dec::to_d(&bar.o)?))
            }).collect()
        })();
        result
    }
    // Raw provider answers never reach a page pass: every conversion is a held one (`held_rate`), fetched by the fill.
    fn exchange_rates(&self) -> Fetch<Vec<(String, Member<Num>)>> { Err(Failure::Failed("Currency conversion unavailable".into())) }
    fn coin_price(&self, _: &str, _: &str) -> Fetch<Quoted> { Err(Failure::Failed("Currency conversion unavailable".into())) }
    fn held_rate(&self, from: &str, to: &str) -> Option<Fetch<Quoted>> {
        let fx = self.fx.as_ref()?;
        let key = (from.to_string(), to.to_string());
        match fx.held.get(&key) {
            Some(held) => {
                self.fx_used.borrow_mut().insert(pair_name(from, to), held.generation);
                Some(held.value.clone().and_then(|rate| rate.quoted()))
            }
            None => {
                // Not held, or no longer: the fill asks the provider, and this pass is not kept.
                self.fx_demands.borrow_mut().insert(key);
                Some(Err(Failure::Failed(UNAVAILABLE.into())))
            }
        }
    }
}

/// A conversion's answer as held: no decimal crosses a thread (`service`), so a rate is kept as the value it was made from.
#[derive(Clone, Debug, PartialEq)]
pub enum HeldRate { Float(f64), Decimal(String) }
impl HeldRate {
    pub fn of(quoted: &Quoted) -> Fetch<HeldRate> {
        match quoted {
            Quoted::Num(Num::Float(f)) => Ok(HeldRate::Float(*f)),
            Quoted::Num(n) => Ok(HeldRate::Decimal(n.to_d()?.to_s_f())),
            Quoted::Text(text) => Ok(HeldRate::Decimal(Dec::strict(text)?.to_s_f())),
        }
    }
    fn quoted(&self) -> Fetch<Quoted> {
        Ok(match self { HeldRate::Float(f) => Quoted::Num(Num::Float(*f)), HeldRate::Decimal(text) => Quoted::Num(Num::Dec(Dec::strict(text)?)) })
    }
}
/// One held conversion: its answer, until when (Unix seconds), and which answer it is (`generation`, never reused).
#[derive(Clone, Debug)]
pub struct Held { pub value: Fetch<HeldRate>, pub until: i64, pub generation: u64 }
fn pair_name(from: &str, to: &str) -> String { format!("{from}->{to}") }
/// Utilities::Currency's cache entries (`exchange_rate_FROM_to_TO`), per market-data provider (`identity`: its
/// fingerprint, or "none"): every conversion the pages and the tracker made, success or failure, until it expires.
/// In-process: it starts empty when the server starts.
#[derive(Default)]
pub struct FxStore { held: Mutex<BTreeMap<(String, String, String), Held>>, generation: std::sync::atomic::AtomicU64 }
/// What one pass may read of the store: the unexpired conversions of one provider, as they stood when it began.
#[derive(Clone, Default)]
pub struct FxSnapshot { identity: String, held: BTreeMap<(String, String), Held> }
/// The conversions a rendering read: the provider, and each pair's generation. It holds while each is still the one held
/// and unexpired, for the provider now configured.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FxDeps { pub identity: String, pub pairs: BTreeMap<String, u64>,
    /// The display currency a publication's HTML is drawn in, checked again before it is replayed. Never stored.
    pub shown: Option<String> }
impl FxDeps {
    pub fn to_json(&self) -> Value { serde_json::json!({"identity": self.identity, "pairs": self.pairs}) }
    /// None: not a record this build wrote, which holds nothing.
    pub fn from_json(v: &Value) -> Option<FxDeps> {
        let pairs = v["pairs"].as_object()?.iter().map(|(k, g)| g.as_u64().map(|g| (k.clone(), g))).collect::<Option<_>>()?;
        Some(FxDeps { identity: v["identity"].as_str()?.to_string(), pairs, shown: None })
    }
}
impl FxStore {
    const CAPACITY: usize = 256;
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<(String, String, String), Held>> { self.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner) }
    pub fn get(&self, identity: &str, from: &str, to: &str, now: i64) -> Option<Held> {
        self.lock().get(&(identity.to_string(), from.to_string(), to.to_string())).filter(|held| held.until > now).cloned()
    }
    pub fn put(&self, identity: &str, from: &str, to: &str, value: Fetch<HeldRate>, until: i64, now: i64) {
        let generation = self.generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst).wrapping_add(1);
        let mut held = self.lock();
        if held.len() >= Self::CAPACITY { held.retain(|_, h| h.until > now); }
        if held.len() >= Self::CAPACITY { held.clear(); }
        held.insert((identity.to_string(), from.to_string(), to.to_string()), Held { value, until, generation });
    }
    pub fn snapshot(&self, identity: &str, now: i64) -> FxSnapshot {
        let held = self.lock().iter().filter(|((id, _, _), h)| id == identity && h.until > now).map(|((_, from, to), h)| ((from.clone(), to.clone()), h.clone())).collect();
        FxSnapshot { identity: identity.to_string(), held }
    }
    /// Whether what a rendering read still holds at `now` for the provider configured now (`identity`).
    pub fn current(&self, deps: &FxDeps, identity: &str, now: i64) -> bool {
        if deps.pairs.is_empty() { return true; }
        if deps.identity != identity { return false; }
        let held = self.lock();
        deps.pairs.iter().all(|(name, generation)| {
            let Some((from, to)) = name.split_once("->") else { return false };
            held.get(&(identity.to_string(), from.to_string(), to.to_string())).is_some_and(|h| h.generation == *generation && h.until > now)
        })
    }
}

#[cfg(test)]
mod r4_cache_tests {
    use super::*;
    use crate::engine::model::{self,CredentialVersion};
    use crate::venue::http::HttpResponse;
    struct BoundWire { producer:CredentialVersion,requests:RefCell<Vec<HttpRequest>> }
    impl Transport for BoundWire {
        fn producer(&self)->Option<CredentialVersion>{Some(self.producer.clone())}
        async fn send(&self,r:&HttpRequest)->Result<HttpResponse,TransportError>{
            self.requests.borrow_mut().push(r.clone());
            Ok(HttpResponse{status:200,body:serde_json::json!({"bars":[{"t":"2026-01-01T00:00:00Z","o":100}]}).to_string()})
        }
    }
    fn db()->rusqlite::Connection {
        let c=rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE api_keys(id INTEGER PRIMARY KEY,key TEXT,secret TEXT,passphrase TEXT,access_token TEXT,rsa_signature_key TEXT,rsa_encryption_key TEXT,dh_param TEXT,ibkr_realm TEXT,exchange_id INTEGER); CREATE TABLE exchanges(id INTEGER PRIMARY KEY,type TEXT); INSERT INTO api_keys(id,key,secret)VALUES(1,'ciphertext-A','ciphertext-secret');").unwrap();c
    }
    #[tokio::test]
    async fn r4_page_entries_and_heads_drop_after_rotation_on_every_read(){
        let c=db();let producer=model::credential_version_by_id(&c,1).unwrap().unwrap();
        let wire=BoundWire{producer,requests:RefCell::default()};
        let req=request("/v2/stocks/AAPL/bars",vec![("start","2025-01-01T00:00:00Z".into()),("timeframe","1Day".into())]);
        let now=chrono::DateTime::parse_from_rfc3339("2026-01-02T12:00:00Z").unwrap().timestamp();
        let mut cache=Cache::default();cache.fill(&wire,vec![req.clone()],now).await;
        assert!(Reader::new(&cache,now).with_current(&c).get(req.clone()).is_ok(),"R4 unchanged cache reads normally");
        c.execute("UPDATE api_keys SET key='ciphertext-B' WHERE id=1",[]).unwrap();
        assert!(Reader::new(&cache,now).with_current(&c).get(req.clone()).is_err(),"R4 A page value cannot be shown for B");
        assert!(cache.entries.borrow().is_empty()&&cache.heads.borrow().is_empty(),"R4 stale entries and candle heads must be physically dropped");
        // Returning to A cannot resurrect a dropped value.
        c.execute("UPDATE api_keys SET key='ciphertext-A' WHERE id=1",[]).unwrap();
        assert!(Reader::new(&cache,now).with_current(&c).get(req).is_err(),"R4 stale cache cannot resurrect");
    }
    /// What the retained responses take, recounted from them, as `bytes` was once computed on every call.
    fn recount(cache:&Cache)->usize {
        cache.entries.borrow().values().map(|e| match &e.value { Ok(Answer::Json(v))=>v.to_string().len(), _=>0 }).sum::<usize>()
            + cache.heads.borrow().values().map(|h|h.bars.iter().map(Bar::size).sum::<usize>()).sum::<usize>()
    }
    #[tokio::test]
    async fn bytes_total_matches_a_full_recount(){
        let c=db();let producer=model::credential_version_by_id(&c,1).unwrap().unwrap();
        let wire=BoundWire{producer,requests:RefCell::default()};
        let now=chrono::DateTime::parse_from_rfc3339("2026-01-02T12:00:00Z").unwrap().timestamp();
        let bars=|symbol:&str|request(&format!("/v2/stocks/{symbol}/bars"),vec![("start","2025-01-01T00:00:00Z".into()),("timeframe","1Day".into())]);
        let mut cache=Cache::default();
        // New entries and heads, then the same ones replaced, then a price that fails.
        cache.fill(&wire,vec![bars("AAA"),bars("BBB")],now).await;
        assert_eq!(cache.bytes(),recount(&cache));
        assert!(cache.bytes()>0);
        cache.fill(&wire,vec![bars("AAA"),request("/v2/stocks/snapshots",vec![("symbols","AAA".into())])],now+61).await;
        assert_eq!(cache.bytes(),recount(&cache));
        // Entries dropped by a credential rotation.
        c.execute("UPDATE api_keys SET key='ciphertext-B' WHERE id=1",[]).unwrap();
        assert!(Reader::new(&cache,now+61).with_current(&c).get(bars("AAA")).is_err());
        assert_eq!(cache.bytes(),recount(&cache));
        // Expired entries swept, past the entry bound.
        c.execute("UPDATE api_keys SET key='ciphertext-A' WHERE id=1",[]).unwrap();
        let many:Vec<HttpRequest>=(0..MAX_ENTRIES+3).map(|i|bars(&format!("S{i}"))).collect();
        cache.fill(&wire,many,now+200).await;
        assert_eq!(cache.bytes(),recount(&cache));
    }
    /// A series is held once: its answer's entry and the head the next tail starts from are one allocation, and a merged
    /// tail keeps each bar's open as the venue sent it.
    #[tokio::test]
    async fn a_series_is_held_once_and_keeps_its_opens(){
        struct Tail(RefCell<u8>,CredentialVersion);
        impl Transport for Tail {
            fn producer(&self)->Option<CredentialVersion>{Some(self.1.clone())}
            async fn send(&self,_:&HttpRequest)->Result<HttpResponse,TransportError>{
                *self.0.borrow_mut()+=1;
                let bars=if *self.0.borrow()==1 { serde_json::json!([{"t":"2026-01-01T00:00:00Z","o":"10.50"},{"t":"2026-01-02T00:00:00Z","o":11}]) }
                    else { serde_json::json!([{"t":"2026-01-02T00:00:00Z","o":11},{"t":"2026-01-03T00:00:00Z","o":"12.000"}]) };
                Ok(HttpResponse{status:200,body:serde_json::json!({"bars":bars}).to_string()})
            }
        }
        let req=request("/v2/stocks/AAPL/bars",vec![("start","2025-01-01T00:00:00Z".into()),("timeframe","1Day".into())]);
        let key=key(&req);let day=86_400;let start=chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap().timestamp();
        let wire=Tail(RefCell::new(0),model::credential_version_by_id(&db(),1).unwrap().unwrap());let mut cache=Cache::default();
        let shared=|cache:&Cache|match &cache.entries.borrow()[&key].value { Ok(Answer::Bars(bars))=>Arc::ptr_eq(bars,&cache.heads.borrow()[&key].bars), _=>false };
        cache.fill(&wire,vec![req.clone()],start+3*day).await;
        assert!(shared(&cache),"the entry and the head hold one series");
        cache.fill(&wire,vec![req.clone()],start+4*day).await;
        assert!(shared(&cache));
        let opens:Vec<Value>=cache.heads.borrow()[&key].bars.iter().map(|bar|bar.o.clone()).collect();
        assert_eq!(opens,vec![serde_json::json!("10.50"),serde_json::json!(11),serde_json::json!("12.000")]);
        assert_eq!(cache.bytes(),recount(&cache));
    }
    /// Alpaca answers a long range a page at a time, oldest first; every page is read, as Clients::Alpaca reads them.
    #[tokio::test]
    async fn every_page_of_a_series_is_read(){
        struct Paged(RefCell<Vec<HttpRequest>>,CredentialVersion);
        impl Transport for Paged {
            fn producer(&self)->Option<CredentialVersion>{Some(self.1.clone())}
            async fn send(&self,r:&HttpRequest)->Result<HttpResponse,TransportError>{
                self.0.borrow_mut().push(r.clone());
                let body=if r.query.iter().any(|(k,_)|*k=="page_token") { serde_json::json!({"bars":{"BTC/USD":[{"t":"2026-01-03T00:00:00Z","o":3}]},"next_page_token":null}) }
                    else { serde_json::json!({"bars":{"BTC/USD":[{"t":"2026-01-01T00:00:00Z","o":1},{"t":"2026-01-02T00:00:00Z","o":2}]},"next_page_token":"p2"}) };
                Ok(HttpResponse{status:200,body:body.to_string()})
            }
        }
        let req=request("/v1beta3/crypto/us/bars",vec![("limit","10000".into()),("start","2025-01-01T00:00:00Z".into()),("symbols","BTC/USD".into()),("timeframe","1Day".into())]);
        let now=chrono::DateTime::parse_from_rfc3339("2026-01-05T00:00:00Z").unwrap().timestamp();
        let wire=Paged(RefCell::default(),model::credential_version_by_id(&db(),1).unwrap().unwrap());
        let mut cache=Cache::default();cache.fill(&wire,vec![req.clone()],now).await;
        let opens:Vec<Value>=cache.heads.borrow()[&key(&req)].bars.iter().map(|bar|bar.o.clone()).collect();
        assert_eq!(opens,vec![serde_json::json!(1),serde_json::json!(2),serde_json::json!(3)]);
        let second:Vec<&str>=wire.0.borrow()[1].query.iter().map(|(k,_)|*k).collect();
        assert_eq!(second,vec!["limit","page_token","start","symbols","timeframe"],"the token joins the query in its sorted place");
    }
    #[tokio::test]
    async fn r4_candle_head_rotation_starts_full_b_series(){
        let c=db();let a=BoundWire{producer:model::credential_version_by_id(&c,1).unwrap().unwrap(),requests:RefCell::default()};
        let req=request("/v2/stocks/AAPL/bars",vec![("start","2025-01-01T00:00:00Z".into()),("timeframe","1Day".into())]);
        let now=chrono::DateTime::parse_from_rfc3339("2026-01-02T12:00:00Z").unwrap().timestamp();
        let mut cache=Cache::default();cache.fill(&a,vec![req.clone()],now).await;
        c.execute("UPDATE api_keys SET key='ciphertext-B' WHERE id=1",[]).unwrap();
        let b=BoundWire{producer:model::credential_version_by_id(&c,1).unwrap().unwrap(),requests:RefCell::default()};
        cache.fill(&b,vec![req.clone()],now+61).await;
        assert_eq!(b.requests.borrow()[0].query,req.query,"R4 B must fetch a full series rather than A's cached tail");
        assert!(Reader::new(&cache,now+61).with_current(&c).get(req).is_ok());
    }

    // ---- KuCoin series (Exchanges::Kucoin#get_candles, CandleSeriesCache) and the cache's bounds

    /// Answers KuCoin windows from a function of (startAt, endAt), and logs every one asked for.
    struct Kucoin<F: Fn(i64, i64) -> HttpResponse> { answer: F, asked: RefCell<Vec<(i64, i64)>>, producer: CredentialVersion }
    impl<F: Fn(i64, i64) -> HttpResponse> Transport for Kucoin<F> {
        fn producer(&self)->Option<CredentialVersion>{Some(self.producer.clone())}
        async fn send(&self,r:&HttpRequest)->Result<HttpResponse,TransportError>{
            assert_eq!((r.base.as_str(), r.path.as_str()), (crate::venue::kucoin::URL, KUCOIN_CANDLES));
            let names: Vec<&str> = r.query.iter().map(|(k,_)|*k).collect();
            assert_eq!(names, ["endAt","startAt","symbol","type"], "Faraday's sorted parameters");
            let (start, end) = (param(r,"startAt").parse().unwrap(), param(r,"endAt").parse().unwrap());
            self.asked.borrow_mut().push((start, end));
            Ok((self.answer)(start, end))
        }
    }
    fn rows(times: impl IntoIterator<Item = i64>, open: impl Fn(i64) -> String) -> HttpResponse {
        let data: Vec<Value> = times.into_iter().map(|t| serde_json::json!([t.to_string(), open(t), "1", "1", "1", "1"])).collect();
        HttpResponse { status: 200, body: serde_json::json!({"code":"200000","data":data}).to_string() }
    }
    fn kucoin<F: Fn(i64, i64) -> HttpResponse>(answer: F) -> Kucoin<F> {
        Kucoin { answer, asked: RefCell::default(), producer: model::credential_version_by_id(&db(),1).unwrap().unwrap() }
    }
    const H: i64 = 3600;
    const SINCE: i64 = 1_767_225_600; // 2026-01-01T00:00:00Z
    fn series(since: i64, kind: &str) -> HttpRequest {
        HttpRequest { method: "GET", base: crate::venue::kucoin::URL.into(), path: KUCOIN_CANDLES.into(), body: None, not_after: None,
                      query: vec![("since", since.to_string()), ("symbol", "BTC-USDT".into()), ("type", kind.into())] }
    }
    fn opens(cache: &Cache, key: &str) -> Vec<(i64, String)> {
        cache.heads.borrow()[key].bars.iter().map(|bar| (bar.at, bar.o.as_str().unwrap().to_string())).collect()
    }
    fn hourly(start: i64, end: i64) -> impl Iterator<Item = i64> { (0..).map(move |i| start - start.rem_euclid(H) + i * H).skip_while(move |t| *t < start).take_while(move |t| *t <= end) }

    #[tokio::test]
    async fn a_kucoin_series_walks_its_windows_as_v2_does(){
        // Windows of 1500 hours: candles, an empty one (a gap in the listing), candles, then the window that reaches now.
        let now = SINCE + 3500 * H + 1800;
        let listed = SINCE + 1700 * H;
        let wire = kucoin(|start, end| rows(hourly(start, end).filter(|t| *t < SINCE + 100 * H || *t >= listed), |t| format!("{}.5", (t - SINCE) / H)));
        let mut cache = Cache::default();
        let req = series(SINCE, "1hour");
        cache.fill(&wire, vec![req.clone()], now).await;
        let last_of_first = SINCE + 99 * H;
        assert_eq!(*wire.asked.borrow(), vec![
            (SINCE, SINCE + 1500 * H),                          // candles: the next window starts past the last one
            (last_of_first + 1, last_of_first + 1 + 1500 * H),  // empty: the next starts past its end
            (last_of_first + 2 + 1500 * H, last_of_first + 2 + 3000 * H),
            (SINCE + 3099 * H + 1, now),                        // reaches now: the walk ends
        ]);
        let bars = opens(&cache, &key(&req));
        assert_eq!(bars.first().unwrap(), &(SINCE, "0.5".to_string()));
        // The last candle opened at now - 30 min is not closed, and is left out; the one before it is the last.
        assert_eq!(bars.last().unwrap().0, SINCE + 3499 * H);
        assert_eq!(bars.len(), 100 + 1800, "the first 100 hours, then from the listing to the last closed candle");
    }

    #[tokio::test]
    async fn a_kept_kucoin_series_is_reused_then_extended_from_its_last_candle(){
        let now = SINCE + 10 * H;
        let wire = kucoin(|start, end| rows(hourly(start, end), |t| format!("{}", 100 + (t - SINCE) / H)));
        let mut cache = Cache::default();
        let req = series(SINCE, "1hour");
        cache.fill(&wire, vec![req.clone()], now).await;
        assert_eq!(*wire.asked.borrow(), vec![(SINCE, now)]);
        let key = key(&req);
        assert_eq!(opens(&cache, &key).last().unwrap().0, SINCE + 9 * H);
        // Before the next candle is due the head is the answer, with nothing asked.
        let reader = Reader::new(&cache, now + 61);
        assert!(reader.get(req.clone()).is_ok() && reader.demands().is_empty());
        // Past it: a tail from the last stored candle (AT it), merged on.
        let later = SINCE + 13 * H + 5;
        let reader = Reader::new(&cache, later);
        assert!(reader.get(req.clone()).is_err() && reader.demands().len() == 1, "the series is asked for again");
        cache.fill(&wire, reader.demands(), later).await;
        assert_eq!(wire.asked.borrow()[1], (SINCE + 9 * H, later));
        let bars = opens(&cache, &key);
        assert_eq!(bars.iter().map(|b| b.0).collect::<Vec<_>>(), (0..13).map(|i| SINCE + i * H).collect::<Vec<_>>());
        assert_eq!(cache.bytes(), recount(&cache));
    }

    #[tokio::test]
    async fn a_moved_overlap_rebuilds_the_kucoin_series_from_its_start(){
        let now = SINCE + 10 * H;
        let moved = std::cell::Cell::new(false);
        let wire = kucoin(|start, end| rows(hourly(start, end), |t| if moved.get() { format!("{}", 2 * (100 + (t - SINCE) / H)) } else { format!("{}", 100 + (t - SINCE) / H) }));
        let mut cache = Cache::default();
        let req = series(SINCE, "1hour");
        cache.fill(&wire, vec![req.clone()], now).await;
        moved.set(true);
        let later = SINCE + 13 * H;
        cache.fill(&wire, vec![req.clone()], later).await;
        assert_eq!(wire.asked.borrow()[1..], [(SINCE + 9 * H, later), (SINCE, later)], "the tail, then the whole series again");
        assert_eq!(opens(&cache, &key(&req))[0], (SINCE, "200".to_string()));
        // A bar that moved by 0.1% or less is rounding: the tail is merged.
        let mut cache = Cache::default();
        let small = kucoin(|start, end| rows(hourly(start, end), |t| if start > SINCE && t == SINCE + 9 * H { "109.1".into() } else { format!("{}", 100 + (t - SINCE) / H) }));
        cache.fill(&small, vec![req.clone()], now).await;
        cache.fill(&small, vec![req.clone()], later).await;
        assert_eq!(small.asked.borrow().len(), 2);
        assert_eq!(opens(&cache, &key(&req))[9], (SINCE + 9 * H, "109".to_string()), "the stored bar stands");
    }

    #[tokio::test]
    async fn a_failed_later_window_fails_the_series_and_keeps_the_stored_one(){
        let now = SINCE + 2000 * H;
        let failing = std::cell::Cell::new(false);
        let wire = kucoin(|start, end| if failing.get() && start > SINCE { HttpResponse { status: 500, body: "{}".into() } } else { rows(hourly(start, end), |_| "1".into()) });
        let mut cache = Cache::default();
        let req = series(SINCE, "1hour");
        let key = key(&req);
        cache.fill(&wire, vec![req.clone()], now).await;
        let kept = opens(&cache, &key);
        failing.set(true);
        // A cold walk whose second window fails leaves no series.
        let mut cold = Cache::default();
        cold.fill(&wire, vec![req.clone()], now).await;
        assert!(matches!(cold.entries.borrow()[&key].value, Err(Failure::Failed(_))) && cold.heads.borrow().is_empty());
        // A tail that fails keeps the stored series.
        let later = now + 3 * H;
        cache.fill(&wire, vec![req.clone()], later).await;
        assert!(matches!(cache.entries.borrow()[&key].value, Err(Failure::Failed(_))), "a settled failure: the holding has no grid");
        assert_eq!(opens(&cache, &key), kept, "the stored series is left as it was");
    }

    #[tokio::test]
    async fn a_kucoin_answer_without_candles_is_an_empty_window_and_an_unreadable_one_fails(){
        let now = SINCE + 10 * H;
        for (body, ok) in [(r#"{"code":"400100","msg":"bad"}"#, true), (r#"{"code":"200000","data":[]}"#, true), (r#"{"data":"x"}"#, false), ("[]", false), (r#"{"data":[["abc","1"]]}"#, false)] {
            let wire = kucoin(|_, _| HttpResponse { status: 200, body: body.into() });
            let mut cache = Cache::default();
            cache.fill(&wire, vec![series(SINCE, "1hour")], now).await;
            let value = &cache.entries.borrow()[&key(&series(SINCE, "1hour"))].value;
            assert_eq!(value.is_ok(), ok, "{body}");
            assert!(cache.heads.borrow().is_empty());
        }
    }

    // ---- Binance series (Exchanges::Binance#get_candles)

    /// Answers Binance pages from a function of startTime (ms), and logs every startTime asked for.
    struct Binance<F: Fn(i64) -> HttpResponse> { answer: F, asked: RefCell<Vec<i64>>, producer: CredentialVersion }
    impl<F: Fn(i64) -> HttpResponse> Transport for Binance<F> {
        fn producer(&self)->Option<CredentialVersion>{Some(self.producer.clone())}
        async fn send(&self,r:&HttpRequest)->Result<HttpResponse,TransportError>{
            assert_eq!((r.base.as_str(), r.path.as_str()), (crate::venue::binance::US_URL, BINANCE_KLINES));
            assert_eq!(r.query.iter().map(|(k,v)| format!("{k}={v}")).filter(|q| !q.starts_with("startTime")).collect::<Vec<_>>(),
                       ["interval=1h", "limit=1000", "symbol=BTCUSD", "timeZone=0"], "Clients::Binance#candlestick_data's parameters");
            let start = param(r,"startTime").parse().unwrap();
            self.asked.borrow_mut().push(start);
            Ok((self.answer)(start))
        }
    }
    /// Up to 1000 hourly klines from `start_ms` that have opened by `now`, before `until`.
    fn klines(start_ms: i64, now: i64, until: i64) -> HttpResponse {
        let first = (start_ms.div_euclid(1000) + H - 1).div_euclid(H) * H;
        let data: Vec<Value> = (0..1000).map(|i| first + i * H).take_while(|t| *t <= now && *t < until)
            .map(|t| serde_json::json!([t * 1000, format!("{}", (t - SINCE) / H), "1", "1", "1", "1", (t + H) * 1000 - 1])).collect();
        HttpResponse { status: 200, body: Value::Array(data).to_string() }
    }

    #[tokio::test]
    async fn a_binance_series_walks_its_pages_as_v2_does(){
        let producer = model::credential_version_by_id(&db(),1).unwrap().unwrap();
        let req = HttpRequest { method: "GET", base: crate::venue::binance::US_URL.into(), path: BINANCE_KLINES.into(), body: None, not_after: None,
                                query: vec![("interval", "1h".into()), ("since", SINCE.to_string()), ("symbol", "BTCUSD".into())] };
        // Two full pages, then one that holds the candle still open: past now - 1 hour, the walk ends.
        let now = SINCE + 2500 * H + 1800;
        let wire = Binance { answer: |start| klines(start, now, i64::MAX), asked: RefCell::default(), producer: producer.clone() };
        let mut cache = Cache::default();
        cache.fill(&wire, vec![req.clone()], now).await;
        assert_eq!(*wire.asked.borrow(), [SINCE * 1000, (SINCE + 999 * H + 1) * 1000, (SINCE + 1999 * H + 1) * 1000], "each page from its last candle + 1 s");
        let bars = opens(&cache, &key(&req));
        assert_eq!((bars.len(), bars.last().unwrap().0), (2500, SINCE + 2499 * H), "the open candle is left out");
        // A pair whose candles stop: the walk ends at the empty page after them.
        let wire = Binance { answer: |start| klines(start, now, SINCE + 1000 * H), asked: RefCell::default(), producer: producer.clone() };
        let mut cache = Cache::default();
        cache.fill(&wire, vec![req.clone()], now).await;
        assert_eq!(*wire.asked.borrow(), [SINCE * 1000, (SINCE + 999 * H + 1) * 1000]);
        assert_eq!(opens(&cache, &key(&req)).len(), 1000);
        // A failed later page, or one that is no list of klines, fails the series.
        for answer in [HttpResponse { status: 500, body: "{}".into() }, HttpResponse { status: 200, body: r#"{"code":-1121}"#.into() }] {
            let wire = Binance { answer: |start| if start > SINCE * 1000 { answer.clone() } else { klines(start, now, i64::MAX) }, asked: RefCell::default(), producer: producer.clone() };
            let mut cache = Cache::default();
            cache.fill(&wire, vec![req.clone()], now).await;
            assert!(matches!(cache.entries.borrow()[&key(&req)].value, Err(Failure::Failed(_))) && cache.heads.borrow().is_empty());
        }
    }

    /// Answers any page from a function of its request, and logs every query asked for.
    struct Pages<F: Fn(&HttpRequest) -> HttpResponse> { answer: F, asked: RefCell<Vec<String>>, producer: CredentialVersion }
    impl<F: Fn(&HttpRequest) -> HttpResponse> Transport for Pages<F> {
        fn producer(&self)->Option<CredentialVersion>{Some(self.producer.clone())}
        async fn send(&self,r:&HttpRequest)->Result<HttpResponse,TransportError>{
            let query = r.query.iter().map(|(k,v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");
            self.asked.borrow_mut().push(match &r.body { Some(body) => format!("{query}{body}"), None => query });
            Ok((self.answer)(r))
        }
    }
    fn venue_series(base: &str, path: &str, interval: &str) -> HttpRequest {
        HttpRequest { method: "GET", base: base.into(), path: path.into(), body: None, not_after: None,
                      query: vec![("interval", interval.into()), ("since", SINCE.to_string()), ("symbol", "BTCUSDT".into())] }
    }

    #[tokio::test]
    async fn mexc_bitrue_and_bingx_series_are_read_as_v2_reads_them(){
        let producer = model::credential_version_by_id(&db(),1).unwrap().unwrap();
        let now = SINCE + 1200 * H + 1800;
        let ok = |body: Value| HttpResponse { status: 200, body: body.to_string() };
        // MEXC: every 500-hour window from the start to now, an empty one too; `60m` is MEXC's hour.
        let req = venue_series(mexc::URL, mexc::KLINES, "60m");
        let wire = Pages { answer: |r: &HttpRequest| { let from: i64 = param(r, "startTime").parse().unwrap();
            ok(Value::Array(hourly(from / 1000, (from / 1000 + 499 * H).min(now)).filter(|t| *t < SINCE + 400 * H || *t >= SINCE + 1000 * H).map(|t| serde_json::json!([t * 1000, "1.5"])).collect())) },
            asked: RefCell::default(), producer: producer.clone() };
        let mut cache = Cache::default();
        cache.fill(&wire, vec![req.clone()], now).await;
        let window = |i: i64| format!("endTime={}&interval=60m&limit=500&startTime={}&symbol=BTCUSDT", (SINCE + (i + 1) * 500 * H) * 1000 - 1, (SINCE + i * 500 * H) * 1000);
        assert_eq!(*wire.asked.borrow(), [window(0), window(1), window(2)]);
        assert_eq!(opens(&cache, &key(&req)).len(), 400 + 200, "the open candle is left out");
        // Bitrue: back from now by fromIdx; a venue that ignores fromIdx (the same newest page again) ends the walk there.
        let req = venue_series(bitrue::URL, bitrue::KLINE, "1h");
        let page = |r: &HttpRequest| { let top = r.query.iter().find(|(k,_)| *k == "fromIdx").map_or(now, |(_,v)| v.parse::<i64>().unwrap() / 1000);
            ok(serde_json::json!({ "data": hourly(SINCE, top).collect::<Vec<_>>().into_iter().rev().take(1440).map(|t| serde_json::json!({"is": t * 1000, "o": "2"})).collect::<Vec<_>>() })) };
        let wire = Pages { answer: page, asked: RefCell::default(), producer: producer.clone() };
        let mut cache = Cache::default();
        cache.fill(&wire, vec![req.clone()], now).await;
        assert_eq!(*wire.asked.borrow(), ["limit=1440&scale=1h&symbol=BTCUSDT"], "a short page ends the walk");
        assert_eq!(opens(&cache, &key(&req)).len(), 1200);
        let now = SINCE + 3000 * H + 1800;
        let wire = Pages { answer: |_: &HttpRequest| ok(serde_json::json!({ "data": hourly(now - 1440 * H, now).collect::<Vec<_>>().into_iter().rev().map(|t| serde_json::json!({"is": t * 1000, "o": "2"})).collect::<Vec<_>>() })),
            asked: RefCell::default(), producer: producer.clone() };
        let mut cache = Cache::default();
        cache.fill(&wire, vec![req.clone()], now).await;
        assert_eq!(wire.asked.borrow().len(), 2, "the second page, whose oldest is newer than fromIdx, is left out");
        assert_eq!(opens(&cache, &key(&req)).len(), 1439);
        // BingX: one read of the newest klines, newest first, kept from the start on and sorted.
        let req = venue_series(bingx::URL, bingx::KLINE, "1h");
        let wire = Pages { answer: |_: &HttpRequest| ok(serde_json::json!({ "code": 0, "data": hourly(SINCE - 5 * H, now).collect::<Vec<_>>().into_iter().rev().map(|t| serde_json::json!([t * 1000, "3.5"])).collect::<Vec<_>>() })),
            asked: RefCell::default(), producer };
        let mut cache = Cache::default();
        cache.fill(&wire, vec![req.clone()], now).await;
        assert_eq!(*wire.asked.borrow(), ["interval=1h&limit=1000&symbol=BTCUSDT&timeZone=0"]);
        let bars = opens(&cache, &key(&req));
        assert_eq!((bars.len(), bars[0].0, bars.last().unwrap().0), (3000, SINCE, SINCE + 2999 * H));
    }

    #[tokio::test]
    async fn bitvavo_bitget_and_bybit_series_are_read_as_v2_reads_them(){
        let producer = model::credential_version_by_id(&db(),1).unwrap().unwrap();
        let now = SINCE + 2000 * H + 1800;
        let ok = |body: Value| HttpResponse { status: 200, body: body.to_string() };
        let ms = |r: &HttpRequest, name: &str| r.query.iter().find(|(k,_)| *k == name).map(|(_,v)| v.parse::<i64>().unwrap() / 1000);
        // Bitvavo: the latest 1440 of [start, end) newest first, read back from now by `end` until a page is short.
        let req = venue_series(bitvavo::URL, "/v2/BTC-EUR/candles", "1h");
        let wire = Pages { answer: |r: &HttpRequest| { let end = ms(r, "end").unwrap_or(now + 1);
            ok(Value::Array(hourly(ms(r, "start").unwrap(), now).filter(|t| *t < end).collect::<Vec<_>>().into_iter().rev().take(1440).map(|t| serde_json::json!([t * 1000, "1.5", "1", "1", "1", "1"])).collect())) },
            asked: RefCell::default(), producer: producer.clone() };
        let mut cache = Cache::default();
        cache.fill(&wire, vec![req.clone()], now).await;
        let start = SINCE * 1000;
        assert_eq!(*wire.asked.borrow(), [format!("interval=1h&limit=1440&start={start}"), format!("end={}&interval=1h&limit=1440&start={start}", (SINCE + 561 * H) * 1000)]);
        let bars = opens(&cache, &key(&req));
        assert_eq!((bars.len(), bars[0].0, bars.last().unwrap().0), (2000, SINCE, SINCE + 1999 * H), "in time order, the open candle left out");
        // Bitget and Bybit: up to 1000 from the start (Bybit's newest first), the next page from the last + 1 s, until a
        // page is short.
        for (base, path, newest_first) in [(bitget::URL, bitget::CANDLES_PATH, false), (bybit::URL, bybit::KLINE_PATH, true)] {
            let req = venue_series(base, path, if newest_first { "60" } else { "1h" });
            let wire = Pages { answer: move |r: &HttpRequest| {
                let from = ms(r, "startTime").or_else(|| ms(r, "start")).unwrap();
                let mut rows: Vec<Value> = hourly(from, now).take(1000).map(|t| serde_json::json!([(t * 1000).to_string(), "2", "1", "1", "1", "1"])).collect();
                if newest_first { rows.reverse(); return ok(serde_json::json!({ "retCode": 0, "result": { "list": rows } })); }
                ok(serde_json::json!({ "code": "00000", "data": rows })) },
                asked: RefCell::default(), producer: producer.clone() };
            let mut cache = Cache::default();
            cache.fill(&wire, vec![req.clone()], now).await;
            let starts: Vec<i64> = [SINCE, SINCE + 999 * H + 1, SINCE + 1999 * H + 1].into_iter().map(|t| t * 1000).collect();
            let expected: Vec<String> = starts.iter().map(|t| if newest_first { format!("category=spot&interval=60&limit=1000&start={t}&symbol=BTCUSDT") }
                else { format!("endTime={}&granularity=1h&limit=1000&startTime={t}&symbol=BTCUSDT", now * 1000) }).collect();
            assert_eq!(*wire.asked.borrow(), expected, "{path}");
            let bars = opens(&cache, &key(&req));
            assert_eq!((bars.len(), bars[0].0, bars.last().unwrap().0), (2000, SINCE, SINCE + 1999 * H), "{path}");
        }
        // A retCode other than the Integer 0 fails Bybit's page, as 2.x compares it.
        for body in [serde_json::json!({ "retCode": 10006, "result": { "list": [] } }), serde_json::json!({ "retCode": "0", "result": { "list": [] } })] {
            assert!(bybit_rows(body, H, now).is_err());
        }
        assert!(bybit_prices(&serde_json::json!({ "retCode": 10006, "retMsg": "Too many visits!", "result": {} })).is_err());
    }

    #[tokio::test]
    async fn a_venue_paging_without_end_crosses_the_series_bound_and_keeps_the_previous_head(){
        // Every window answers 200 one-minute candles and never reaches now.
        let now = SINCE + 60 * 1500 * 2000;
        let wire = kucoin(|start, _| rows((0..200).map(|i| start + i * 60), |_| "1.5".into()));
        let mut cache = Cache::default();
        let req = series(SINCE, "1min");
        let key = key(&req);
        let old: Arc<[Bar]> = Arc::from(vec![Bar { at: SINCE, t: SINCE.to_string().into(), o: serde_json::json!("1") }]);
        cache.heads.borrow_mut().insert(key.clone(), Head { until: now + CANDLE_TTL, bars: old.clone(), origin: Some(wire.producer.clone()), size: old[0].size() });
        cache.add(old[0].size());
        // The tail from it never ends; the series bound stops it, and nothing of it is kept.
        cache.fill(&wire, vec![req], now).await;
        assert!(wire.asked.borrow().len() < MAX_CANDLE_PAGES, "stopped by the bound, {} windows", wire.asked.borrow().len());
        assert!(matches!(cache.entries.borrow()[&key].value, Err(Failure::Failed(_))));
        assert!(Arc::ptr_eq(&cache.heads.borrow()[&key].bars, &old), "the previous head stays");
        assert_eq!(cache.bytes(), recount(&cache));
    }

    #[test]
    fn every_series_in_flight_counts_against_one_fill_bound(){
        let in_flight = AtomicUsize::new(0);
        let near = SERIES_BYTES - 1;
        let mut series: Vec<SeriesBytes> = (0..4).map(|_| SeriesBytes { series: 0, in_flight: &in_flight }).collect();
        for s in &mut series { assert!(s.take(near).is_ok(), "each series alone is within its bound"); }
        let mut fifth = SeriesBytes { series: 0, in_flight: &in_flight };
        assert!(fifth.take(near).is_err(), "the fill's bound is shared");
        drop(fifth);
        drop(series.pop());
        let mut again = SeriesBytes { series: 0, in_flight: &in_flight };
        assert!(again.take(near).is_ok(), "a finished series gives its bytes back");
        assert!(again.take(2).is_err(), "and one series past its own bound fails");
    }

    #[tokio::test]
    async fn a_tail_that_makes_the_series_too_large_is_refused_and_the_old_head_stays(){
        let now = SINCE + 10 * H;
        let wire = kucoin(|start, end| rows(hourly(start, end), |_| "1".into()));
        let mut cache = Cache::default();
        let req = series(SINCE, "1hour");
        let key = key(&req);
        // A stored series just under the bound, its last candle long ago.
        let unit = Bar { at: 0, t: "0".into(), o: serde_json::json!("1") }.size();
        let big: Vec<Bar> = (0..(SERIES_BYTES / unit) as i64).map(|i| Bar { at: SINCE - 10_000_000 + i, t: "0".into(), o: serde_json::json!("1") }).collect();
        let size: usize = big.iter().map(Bar::size).sum();
        let big: Arc<[Bar]> = Arc::from(big);
        cache.heads.borrow_mut().insert(key.clone(), Head { until: now + CANDLE_TTL, bars: big.clone(), origin: Some(wire.producer.clone()), size });
        cache.add(size);
        let other = request("/v2/stocks/snapshots", vec![("symbols","AAA".into())]);
        cache.entries.borrow_mut().insert(key_of(&other), Entry { until: now + PRICE_TTL, value: Ok(Answer::Json(Arc::new(serde_json::json!({})))), origin: None, size: 2 });
        cache.add(2);
        cache.fill(&wire, vec![req], now).await;
        assert!(matches!(cache.entries.borrow()[&key].value, Err(Failure::Failed(_))));
        assert!(Arc::ptr_eq(&cache.heads.borrow()[&key].bars, &big), "the old head stays");
        assert!(cache.entries.borrow().contains_key(&key_of(&other)), "other answers are untouched");
        assert_eq!(cache.bytes(), recount(&cache));
    }
    fn key_of(r: &HttpRequest) -> String { key(r) }

    #[tokio::test]
    async fn a_full_cache_refuses_what_has_no_room_without_clearing_anything(){
        let c=db();let producer=model::credential_version_by_id(&c,1).unwrap().unwrap();
        let wire=BoundWire{producer,requests:RefCell::default()};
        let now=chrono::DateTime::parse_from_rfc3339("2026-01-02T12:00:00Z").unwrap().timestamp();
        let bars=|symbol:&str|request(&format!("/v2/stocks/{symbol}/bars"),vec![("start","2025-01-01T00:00:00Z".into()),("timeframe","1Day".into())]);
        // A cache near its total: one kept answer takes nearly all of it.
        let mut cache=Cache::default();
        let held=request("/v2/stocks/snapshots",vec![("symbols","HELD".into())]);
        cache.entries.borrow_mut().insert(key(&held),Entry{until:now+PRICE_TTL,value:Ok(Answer::Json(Arc::new(serde_json::json!({})))),origin:None,size:CACHE_BYTES-10});
        cache.add(CACHE_BYTES-10);
        cache.fill(&wire,vec![bars("NEW")],now).await;
        assert!(cache.heads.borrow().is_empty() && cache.entries.borrow().contains_key(&key(&held)), "nothing cleared, the new series refused");
        let reader=Reader::new(&cache,now);
        assert!(reader.get(bars("NEW")).is_err() && reader.demands().is_empty(), "settled for this cache, not asked again");
        // A render-only pass on a clone (another locale) reads it as settled too.
        let copy=cache.clone();
        let reader=Reader::new(&copy,now);
        assert!(reader.get(bars("NEW")).is_err() && reader.demands().is_empty());
        // The next fill asks again.
        cache.clear_refusals();
        let reader=Reader::new(&cache,now);
        assert!(reader.get(bars("NEW")).is_err() && reader.demands().len()==1);

        // More demands than MAX_ENTRIES: the admitted ones are kept, the rest refused, nothing cleared.
        let mut cache=Cache::default();
        let many:Vec<HttpRequest>=(0..MAX_ENTRIES+2).map(|i|request("/v2/stocks/snapshots",vec![("symbols",format!("S{i}"))])).collect();
        cache.fill(&wire,many.clone(),now).await;
        assert_eq!(cache.entries.borrow().len(),MAX_ENTRIES);
        let reader=Reader::new(&cache,now);
        assert!(reader.get(many[0].clone()).is_ok());
        assert!(reader.get(many[MAX_ENTRIES+1].clone()).is_err() && reader.demands().is_empty(), "refused, not demanded again in this fill");
        // A replacement of a kept key at full count is admitted.
        cache.fill(&wire,vec![many[3].clone()],now+1).await;
        assert_eq!(cache.entries.borrow()[&key(&many[3])].until,now+1+PRICE_TTL);
        // A new key at full count is refused while every entry is current; once they expire it is admitted.
        let late=request("/v2/stocks/snapshots",vec![("symbols","LATE".into())]);
        cache.fill(&wire,vec![late.clone()],now+2).await;
        assert!(!cache.entries.borrow().contains_key(&key(&late)));
        cache.fill(&wire,vec![late.clone()],now+PRICE_TTL+5).await;
        assert!(cache.entries.borrow().contains_key(&key(&late)));
        assert_eq!(cache.bytes(),recount(&cache));
    }

    // ---- IBKR (Ibkr plan F1). D-IBKR-FIGURES: 2.x's get_tickers_prices and get_candles answer `{}` and `[]`, so every
    // expected value below is Rust-only; the answers are provisional shapes (`source: "provisional"`) until G1.

    const D: i64 = 86_400;
    fn ibkr_series(since: i64, conid: &str) -> HttpRequest {
        HttpRequest { method: "GET", base: ibkr::URL.into(), path: ibkr::HISTORY_PATH.into(), body: None, not_after: None,
                      query: vec![("bar", "1d".into()), ("since", since.to_string()), ("symbol", conid.into())] }
    }
    /// Daily bars from a day before the start to now (the open one too), as IBKR answers a period back from now.
    fn ibkr_history(now: i64) -> impl Fn(&HttpRequest) -> HttpResponse {
        move |_: &HttpRequest| {
            let bars: Vec<Value> = (-1..).map(|i| SINCE + i * D).take_while(|t| *t <= now).map(|t| serde_json::json!({ "t": t * 1000, "o": "100.5", "c": 101, "h": 102, "l": 99, "v": 10 })).collect();
            HttpResponse { status: 200, body: serde_json::json!({ "symbol": "AAPL", "barLength": 86400, "data": bars, "source": "provisional" }).to_string() }
        }
    }

    #[tokio::test]
    async fn an_ibkr_series_is_one_daily_read_back_from_now_then_a_tail(){
        let producer = model::credential_version_by_id(&db(),1).unwrap().unwrap();
        let req = ibkr_series(SINCE, "265598");
        let now = SINCE + 10 * D + H;
        let wire = Pages { answer: ibkr_history(now), asked: RefCell::default(), producer: producer.clone() };
        let mut cache = Cache::default();
        cache.fill(&wire, vec![req.clone()], now).await;
        // Rust-only (D-IBKR-FIGURES): the start's day and the ten after it, read once; the day before the start and the
        // open day left out.
        assert_eq!(*wire.asked.borrow(), ["bar=1d&conid=265598&period=11d"]);
        let bars = opens(&cache, &key(&req));
        assert_eq!((bars.len(), bars[0].0, bars.last().unwrap().0, bars[0].1.as_str()), (10, SINCE, SINCE + 9 * D, "100.5"));
        // Rust-only: the next fill reads from the last stored bar on.
        let later = now + D;
        let wire = Pages { answer: ibkr_history(later), asked: RefCell::default(), producer: producer.clone() };
        cache.fill(&wire, vec![req.clone()], later).await;
        assert_eq!(*wire.asked.borrow(), ["bar=1d&conid=265598&period=3d"]);
        assert_eq!(opens(&cache, &key(&req)).len(), 11);
        // Rust-only: a start further back than IBKR's 1000 bars asks for 1000.
        let wire = Pages { answer: ibkr_history(now), asked: RefCell::default(), producer: producer.clone() };
        let mut cache = Cache::default();
        cache.fill(&wire, vec![ibkr_series(SINCE - 5000 * D, "265598")], now).await;
        assert_eq!(*wire.asked.borrow(), ["bar=1d&conid=265598&period=1000d"]);
        // Rust-only: no `data` is an empty series (no head); an answer that is no object fails the series.
        assert!(ibkr_rows(serde_json::json!({ "source": "provisional" }), SINCE, D, now).unwrap().is_empty());
        assert!(ibkr_rows(serde_json::json!([]), SINCE, D, now).is_err());
        assert!(ibkr_rows(serde_json::json!({ "data": [1] }), SINCE, D, now).is_err());
    }

    /// An IBKR venue (exchange 7) with conids mapped by `ibkr_conids`: 265598 and 8314 and 4242 are their tickers' assets';
    /// 777 belongs to another asset; 999 has none.
    fn ibkr_db() -> rusqlite::Connection {
        let c = db();
        c.execute_batch("CREATE TABLE tickers(id INTEGER PRIMARY KEY, exchange_id INTEGER, ticker TEXT, base_asset_id INTEGER);
                         CREATE TABLE ibkr_conids(conid INTEGER PRIMARY KEY, asset_id INTEGER NOT NULL, created_at TEXT);
                         INSERT INTO tickers VALUES (1,7,'265598',50),(2,7,'8314',51),(3,7,'999',52),(4,7,'777',53),(5,7,'4242',54);
                         INSERT INTO ibkr_conids(conid, asset_id) VALUES (265598,50),(8314,51),(777,99),(4242,54);").unwrap();
        c
    }
    fn ibkr_venue() -> Venue { Venue { exchange_id: 7, exchange_type: ibkr::IBKR.into() } }

    #[tokio::test]
    async fn gemini_hyperliquid_and_coinbase_series_are_read_as_v2_reads_them(){
        let producer = model::credential_version_by_id(&db(),1).unwrap().unwrap();
        let now = SINCE + 2000 * H + 1800; // the hour from SINCE + 2000 h is open
        let ok = |body: Value| HttpResponse { status: 200, body: body.to_string() };
        // Gemini: one GET of the window (the latest 500 hours, newest first, numbers), whatever the start; the closed ones.
        let price = RefCell::new(1.5);
        let req = venue_series(gemini::URL, "/v2/candles/btcusd/1hr", "1hr");
        let wire = Pages { answer: |_: &HttpRequest| { let at = now + 3 * H;
            ok(Value::Array(hourly(at - 500 * H, at).collect::<Vec<_>>().into_iter().rev().map(|t| serde_json::json!([t * 1000, *price.borrow(), 1.0, 1.0, 1.0, 1.0])).collect())) },
            asked: RefCell::default(), producer: producer.clone() };
        let numbers = |cache: &Cache, key: &str| -> Vec<(i64, String)> { cache.heads.borrow()[key].bars.iter().map(|bar| (bar.at, bar.o.to_string())).collect() };
        let mut cache = Cache::default();
        cache.fill(&wire, vec![req.clone()], now).await;
        let bars = numbers(&cache, &key(&req));
        assert_eq!((wire.asked.borrow().clone(), bars.len(), bars[0].0, bars.last().unwrap().0), (vec![String::new()], 496, SINCE + 1504 * H, SINCE + 1999 * H), "the window from its oldest, the open hour left out");
        // The head serves while the next candle is not yet closed; then the fill asks again.
        assert!(Reader::new(&cache, now).get(req.clone()).is_ok());
        assert!(Reader::new(&cache, SINCE + 2001 * H + 1).get(req.clone()).is_err());
        // A tail whose overlap moved: the same GET again (tail), then once more for the whole series (rebuild).
        *price.borrow_mut() = 3.0;
        cache.fill(&wire, vec![req.clone()], now + 3 * H).await;
        let bars = numbers(&cache, &key(&req));
        assert_eq!((wire.asked.borrow().len(), bars.len(), bars[0].1.as_str()), (3, 499, "3.0"), "tail and rebuild, the stored candles replaced");

        // Hyperliquid: one POST candleSnapshot from the start (ms) to now (ms); the closed ones.
        let req = HttpRequest { method: "POST", ..venue_series(hyperliquid::URL, hyperliquid::INFO, "1h") };
        let wire = Pages { answer: |r: &HttpRequest| { let from = r.body.as_ref().unwrap()["req"]["startTime"].as_i64().unwrap() / 1000;
            ok(Value::Array(hourly(from, now).map(|t| serde_json::json!({ "t": t * 1000, "o": "2", "c": "2" })).collect())) },
            asked: RefCell::default(), producer: producer.clone() };
        let mut cache = Cache::default();
        cache.fill(&wire, vec![req.clone()], now).await;
        assert_eq!(*wire.asked.borrow(), [format!(r#"{{"type":"candleSnapshot","req":{{"coin":"BTCUSDT","interval":"1h","startTime":{},"endTime":{}}}}}"#, SINCE * 1000, now * 1000)]);
        let bars = opens(&cache, &key(&req));
        assert_eq!((bars.len(), bars[0].0, bars.last().unwrap().0), (2000, SINCE, SINCE + 1999 * H));
        assert!(hyperliquid_rows(serde_json::json!({ "@1": [] }), H, now).is_err(), "D-A13-SHAPE: no array is a settled failure");

        // Coinbase: windows of 350 hours from the start to now. No candles in [400 h, 800 h): the window that finds none after
        // candles moves on from its end (D-A13-CB-EMPTY-WINDOW; 2.x asks it again for ever).
        let req = venue_series(coinbase::URL, "/api/v3/brokerage/market/products/BTCUSDT/candles", "ONE_HOUR");
        let wire = Pages { answer: |r: &HttpRequest| { let (from, to): (i64, i64) = (param(r, "start").parse().unwrap(), param(r, "end").parse().unwrap());
            let rows: Vec<Value> = hourly(from, to).filter(|t| !(SINCE + 400 * H..SINCE + 800 * H).contains(t)).collect::<Vec<_>>().into_iter().rev()
                .map(|t| serde_json::json!({ "start": t.to_string(), "open": "4", "close": "4" })).collect();
            ok(serde_json::json!({ "candles": rows })) },
            asked: RefCell::default(), producer: producer.clone() };
        let mut cache = Cache::default();
        cache.fill(&wire, vec![req.clone()], now).await;
        let window = |start: i64, end: i64| format!("end={end}&granularity=ONE_HOUR&start={start}");
        let s = SINCE;
        assert_eq!(*wire.asked.borrow(), [window(s, s + 350 * H), window(s + 350 * H + 1, s + 700 * H + 1), window(s + 399 * H + 1, s + 749 * H + 1),
            window(s + 749 * H + 1, s + 1099 * H + 1), window(s + 1099 * H + 1, s + 1449 * H + 1), window(s + 1449 * H + 1, s + 1799 * H + 1), window(s + 1799 * H + 1, now)]);
        let bars = opens(&cache, &key(&req));
        assert_eq!((bars.len(), bars[0].0, bars.last().unwrap().0), (1600, SINCE, SINCE + 1999 * H));
        assert!(coinbase_rows(serde_json::json!({ "error": "x" }), H, now).is_err(), "D-A13-SHAPE");
        // An answer that never reaches now is a settled failure past MAX_CANDLE_PAGES windows.
        let wire = Pages { answer: |_: &HttpRequest| ok(serde_json::json!({ "candles": [] })), asked: RefCell::default(), producer: producer.clone() };
        let mut cache = Cache::default();
        let far = HttpRequest { query: vec![("interval", "ONE_MINUTE".into()), ("since", "0".into()), ("symbol", "BTCUSDT".into())], ..req.clone() };
        cache.fill(&wire, vec![far.clone()], now).await;
        assert_eq!(wire.asked.borrow().len(), MAX_CANDLE_PAGES);
        assert!(Reader::new(&cache, now).get(far).is_err());
    }

    /// Gemini's series is only filtered by its start (`c[0] >= start_at`), so a fractional start leaves out the candle a
    /// fraction before it; Coinbase's start is a parameter, its whole seconds (`to_i`).
    #[test]
    fn a_fractional_start_is_rounded_up_only_where_v2_filters_by_it(){
        let since = At(SINCE * 1_000_000_000 + 500_000_000);
        let asked = |exchange_type: &str| {
            let empty = Cache::default();
            let reader = Reader::new(&empty, SINCE + 10 * H);
            assert!(reader.candles(&Venue { exchange_id: 3, exchange_type: exchange_type.into() }, &ibkr_ticker("btcusd", 1), since, 60, false).is_err());
            param(&reader.demands()[0], "since").to_string()
        };
        assert_eq!(asked(gemini::GEMINI), (SINCE + 1).to_string());
        assert_eq!(asked(coinbase::COINBASE), SINCE.to_string());
        assert_eq!(asked(hyperliquid::HYPERLIQUID), SINCE.to_string());
    }

    #[test]
    fn the_three_venues_name_the_chart_timeframes_as_v2_does(){
        let chart = [60, 300, 900, 1800, 3600, 86_400];
        assert_eq!(chart.map(gemini_resolution), [Some("1m"), Some("5m"), Some("15m"), Some("30m"), Some("1hr"), Some("1day")]);
        assert_eq!(chart.map(hyperliquid_interval), [Some("1m"), Some("5m"), Some("15m"), Some("30m"), Some("1h"), Some("1d")]);
        assert_eq!(chart.map(coinbase_granularity), [Some("ONE_MINUTE"), Some("FIVE_MINUTE"), Some("FIFTEEN_MINUTE"), Some("THIRTY_MINUTE"), Some("ONE_HOUR"), Some("ONE_DAY")]);
        // What 2.x builds (4 hours on Gemini and Coinbase; a week everywhere) has no series here.
        assert_eq!((gemini_resolution(14_400), coinbase_granularity(14_400), hyperliquid_interval(604_800)), (None, None, None));
        for (base, path, name) in [(gemini::URL, "/v2/candles/btcusd/1hr", "1hr"), (coinbase::URL, "/api/v3/brokerage/market/products/BTC-USD/candles", "ONE_HOUR"), (hyperliquid::URL, hyperliquid::INFO, "1h")] {
            assert_eq!(seconds(&venue_series(base, path, name)), H, "{name}");
        }
        for (name, tf) in [("ONE_MINUTE", 60), ("FIVE_MINUTE", 300), ("FIFTEEN_MINUTE", 900), ("THIRTY_MINUTE", 1800)] { assert_eq!(seconds(&venue_series(coinbase::URL, "/x/candles", name)), tf); }
        // A body is part of the key; a request without one keys as before.
        let mids = HttpRequest { method: "POST", base: hyperliquid::URL.into(), path: hyperliquid::INFO.into(), query: vec![], body: Some(serde_json::json!({ "type": "allMids" })), not_after: None };
        assert_eq!(key(&mids), r#"https://api.hyperliquid.xyz /info? {"type":"allMids"}"#);
        assert_eq!(key(&HttpRequest { body: None, ..mids.clone() }), "https://api.hyperliquid.xyz /info?");
        assert!(is_series(&HttpRequest { body: None, ..mids.clone() }) && !is_series(&mids));
    }

    /// A transport failure is a retry (raised) only where 2.x raises it, Alpaca's market data; any other venue's is its
    /// Failure (settled).
    #[tokio::test]
    async fn any_venue_but_alpaca_s_transport_failure_is_settled(){
        struct Refused;
        impl Transport for Refused {
            async fn send(&self, _: &HttpRequest) -> Result<HttpResponse, TransportError> { Err(TransportError::NotSent("refused".into())) }
        }
        let at = |base: &str| HttpRequest { method: "GET", base: base.into(), path: "/x".into(), query: vec![], body: None, not_after: None };
        for base in [gemini::URL, hyperliquid::URL, coinbase::URL, crate::venue::kucoin::URL, bybit::URL] {
            assert!(matches!(send(&Refused, &at(base)).await, Err(Failure::Failed(_))), "{base}");
        }
        assert!(matches!(send(&Refused, &at(ALPACA)).await, Err(Failure::Raised(_))));
    }

    /// D-A13-HL-AVAILABLE-NOW: the cached allMids answer is kept to the listings available at each pass, so a listing that
    /// stops being available within the minute is unpriced at once, with no second read.
    #[tokio::test]
    async fn hyperliquid_mids_are_kept_to_the_listings_available_at_each_pass(){
        let c = db();
        c.execute_batch("CREATE TABLE tickers(ticker TEXT, exchange_id INTEGER, available INTEGER); INSERT INTO tickers VALUES('@142',3,1),('@151',3,1),('@9',4,1);").unwrap();
        let producer = model::credential_version_by_id(&c,1).unwrap().unwrap();
        let wire = Pages { answer: |_: &HttpRequest| HttpResponse { status: 200, body: serde_json::json!({ "@142": "91000.5", "@151": "2750.25", "@9": "3", "BTC": "91010" }).to_string() },
            asked: RefCell::default(), producer };
        let venue = Venue { exchange_id: 3, exchange_type: hyperliquid::HYPERLIQUID.into() };
        let codes = vec!["@142".to_string(), "@151".to_string()];
        let empty = Cache::default();
        let reader = Reader::new(&empty, SINCE).with_current(&c);
        assert!(reader.prices(&venue, &codes).is_err(), "the first pass asks");
        let mut cache = Cache::default();
        cache.fill(&wire, reader.demands(), SINCE).await;
        let priced = |c: &rusqlite::Connection| Reader::new(&cache, SINCE + 1).with_current(c).prices(&venue, &codes).unwrap().into_iter().map(|(code, _)| code).collect::<Vec<_>>();
        assert_eq!(priced(&c), ["@142", "@151"], "this venue's available listings only");
        c.execute("UPDATE tickers SET available = 0 WHERE ticker = '@151'", []).unwrap();
        assert_eq!(priced(&c), ["@142"]);
        assert_eq!(*wire.asked.borrow(), [r#"{"type":"allMids"}"#]);
    }

    #[tokio::test]
    async fn ibkr_prices_are_one_snapshot_per_mapped_conid_and_never_zero(){
        let c = ibkr_db();
        let producer = model::credential_version_by_id(&c,1).unwrap().unwrap();
        let now = SINCE;
        let codes: Vec<String> = ["265598", "8314", "999", "777", "4242", "265598"].map(String::from).to_vec();
        let snapshot = |failing: bool| move |r: &HttpRequest| {
            let conid = param(r, "conids").to_string();
            let row = match conid.as_str() {
                "265598" => serde_json::json!({ "conid": 265598, "31": "C190.50", "6509": "RpB" }),
                "8314" if failing => return HttpResponse { status: 503, body: "{}".into() },
                "8314" => serde_json::json!({ "conid": 8314, "31": "0", "6509": "RpB" }),
                _ => serde_json::json!({ "conid": conid.parse::<i64>().unwrap(), "6509": "N" }),
            };
            HttpResponse { status: 200, body: serde_json::json!([row.as_object().unwrap().clone().into_iter().chain([("source".to_string(), serde_json::json!("provisional"))]).collect::<serde_json::Map<_, _>>()]).to_string() }
        };
        for failing in [false, true] {
            let mut cache = Cache::default();
            let reader = Reader::new(&cache, now).with_current(&c);
            assert!(reader.prices(&ibkr_venue(), &codes).is_err(), "the first pass asks");
            let demands = reader.demands();
            // Rust-only (D-IBKR-FIGURES): one snapshot per conid `ibkr_conids` maps to its ticker's asset, fields 31 and 6509.
            assert_eq!(demands.iter().map(|r| (r.base.as_str(), r.path.as_str(), r.query.iter().map(|(k,v)| format!("{k}={v}")).collect::<Vec<_>>().join("&"))).collect::<Vec<_>>(),
                       [(ibkr::URL, ibkr::SNAPSHOT_PATH, "conids=265598&fields=31,6509".to_string()), (ibkr::URL, ibkr::SNAPSHOT_PATH, "conids=4242&fields=31,6509".into()),
                        (ibkr::URL, ibkr::SNAPSHOT_PATH, "conids=8314&fields=31,6509".into())]);
            let wire = Pages { answer: snapshot(failing), asked: RefCell::default(), producer: producer.clone() };
            cache.fill(&wire, demands, now).await;
            let prices = Reader::new(&cache, now).with_current(&c).prices(&ibkr_venue(), &codes);
            if failing {
                // Rust-only: a failed read fails the bot's prices.
                assert!(matches!(prices, Err(Failure::Failed(_))));
            } else {
                // Rust-only: the previous close without its prefix; the zero and the unsubscribed conid are absent, never 0.
                let prices: Vec<(String, String)> = prices.unwrap().into_iter().map(|(code, p)| (code, p.unwrap().to_s_f())).collect();
                assert_eq!(prices, [("265598".to_string(), "190.5".to_string())]);
            }
        }
        // Rust-only: with no connection (the unbound harness) no code maps, and nothing is asked.
        let cache = Cache::default();
        let reader = Reader::new(&cache, now);
        assert_eq!(reader.prices(&ibkr_venue(), &codes).unwrap().len(), 0);
        assert!(reader.demands().is_empty());
    }

    fn ibkr_ticker(code: &str, asset: i64) -> Ticker {
        Ticker { id: 1, ticker: code.into(), base: "AAPL".into(), base_asset_id: asset, quote_decimals: None, base_category: Some("Stock".into()), base_asset_exists: true }
    }

    #[test]
    fn ibkr_candles_are_asked_for_a_mapped_conid_daily_only(){
        let c = ibkr_db();
        let cache = Cache::default();
        let since = At::from_utc(chrono::DateTime::from_timestamp(SINCE, 0).unwrap()).unwrap();
        // Rust-only (D-IBKR-FIGURES): the daily series of the ticker's conid.
        let reader = Reader::new(&cache, SINCE + 5 * D).with_current(&c);
        assert!(reader.candles(&ibkr_venue(), &ibkr_ticker("265598", 50), since, D, false).is_err());
        assert_eq!(reader.demands().iter().map(key).collect::<Vec<_>>(), [key(&ibkr_series(SINCE, "265598"))]);
        // Rust-only: no grid for an unmapped code or another timeframe, and nothing asked.
        let reader = Reader::new(&cache, SINCE + 5 * D).with_current(&c);
        for (code, asset, timeframe) in [("999", 52, D), ("777", 53, D), ("265598", 50, H)] {
            assert!(reader.candles(&ibkr_venue(), &ibkr_ticker(code, asset), since, timeframe, false).is_err());
        }
        assert!(reader.demands().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_ibkr_pre_flight_answer_is_asked_again_once_and_never_kept(){
        let c = ibkr_db();
        let producer = model::credential_version_by_id(&c,1).unwrap().unwrap();
        let codes = vec!["265598".to_string()];
        let preflight = r#"[{"conid":265598,"conidEx":"265598","_updated":1,"source":"provisional"}]"#;
        let priced = r#"[{"conid":265598,"31":"190.50","6509":"RpB","source":"provisional"}]"#;
        let unsubscribed = r#"[{"conid":265598,"6509":"N","source":"provisional"}]"#;
        // (the answers in turn, the reads sent, the price)
        for (answers, reads, price) in [(vec![preflight, priced], 2, Some("190.5")), (vec![preflight, preflight], 2, None), (vec![unsubscribed], 1, None)] {
            let mut cache = Cache::default();
            let reader = Reader::new(&cache, SINCE).with_current(&c);
            assert!(reader.prices(&ibkr_venue(), &codes).is_err());
            let demands = reader.demands();
            let turn = Cell::new(0);
            let wire = Pages { answer: |_: &HttpRequest| { let i = turn.get(); turn.set(i + 1); HttpResponse { status: 200, body: answers[i].into() } }, asked: RefCell::default(), producer: producer.clone() };
            cache.fill(&wire, demands, SINCE).await;
            // Rust-only (D-IBKR-FIGURES): a pre-flight answer is asked again once, as IbkrVenue::conid_price does; an unsubscribed one
            // is not (asking again does not subscribe it).
            assert_eq!(wire.asked.borrow().len(), reads);
            let prices = Reader::new(&cache, SINCE).with_current(&c).prices(&ibkr_venue(), &codes);
            match (answers == [preflight, preflight], price) {
                // Rust-only: a second pre-flight answer is a raised failure, never kept as an answer without a price.
                (true, _) => {
                    assert!(matches!(prices, Err(Failure::Raised(_))), "{prices:?}");
                    assert!(cache.entries.borrow().values().all(|e| e.value.is_err()), "the pre-flight answer is never kept");
                }
                (false, Some(p)) => assert_eq!(prices.unwrap().into_iter().map(|(code, v)| (code, v.unwrap().to_s_f())).collect::<Vec<_>>(), [("265598".to_string(), p.to_string())]),
                (false, None) => assert!(prices.unwrap().is_empty()),
            }
        }
    }

    #[test]
    fn an_ibkr_conid_is_looked_up_by_its_primary_key(){
        let c = ibkr_db();
        c.execute_batch("CREATE UNIQUE INDEX tickers_code ON tickers(exchange_id, ticker); INSERT INTO tickers VALUES (6,7,'0265598',50);").unwrap();
        let plan: Vec<String> = c.prepare(&format!("EXPLAIN QUERY PLAN {IBKR_CONID}")).unwrap()
            .query_map(rusqlite::params![265598, 7, "265598"], |r| r.get(3)).unwrap().collect::<Result<_, _>>().unwrap();
        assert!(plan.iter().any(|step| step.contains("k USING INTEGER PRIMARY KEY")), "{plan:?}");
        assert!(!plan.iter().any(|step| step.starts_with("SCAN")), "{plan:?}");
        let cache = Cache::default();
        let reader = Reader::new(&cache, SINCE).with_current(&c);
        assert_eq!(reader.ibkr_conid(&ibkr_venue(), "265598").unwrap(), Some(265598));
        // Rust-only: a code that is not the conid's own digits is no conid, whatever it parses to.
        for code in ["0265598", "+265598", "265598 ", "AAPL"] { assert_eq!(reader.ibkr_conid(&ibkr_venue(), code).unwrap(), None, "{code}"); }
    }

    #[test]
    fn an_unsubscribed_ibkr_conid_takes_the_path_of_a_venue_the_figures_do_not_read(){
        let (user, other) = (9_042, 9_043);
        let tickers = [ibkr_ticker("265598", 50)];
        let request = |conid: &str| HttpRequest { method: "GET", base: ibkr::URL.into(), path: ibkr::SNAPSHOT_PATH.into(), body: None, not_after: None,
                                                  query: vec![("conids", conid.into()), ("fields", "31,6509".into())] };
        // Rust-only (D-IBKR-FIGURES): stale IBKR figures carry the note until the login says it has no subscription.
        assert!(notes(&ibkr_venue(), user, &tickers));
        note_ibkr_answer(user, &request("265598"), r#"[{"conid":265598,"6509":"N","source":"provisional"}]"#);
        assert!(!notes(&ibkr_venue(), user, &tickers), "no note, as for a venue the figures do not read");
        assert!(notes(&ibkr_venue(), other, &tickers), "another account's login is its own");
        assert!(notes(&ibkr_venue(), user, &[ibkr_ticker("8314", 51)]), "another contract");
        // A history answer says nothing of it; a priced snapshot ends it.
        note_ibkr_answer(user, &ibkr_series(SINCE, "265598"), "{}");
        assert!(!notes(&ibkr_venue(), user, &tickers));
        note_ibkr_answer(user, &request("265598"), r#"[{"conid":265598,"31":"190.5","6509":"RpB","source":"provisional"}]"#);
        assert!(notes(&ibkr_venue(), user, &tickers));
        // A venue the figures do not read (every registry venue is read: an exchange type none knows) has no note, whatever.
        assert!(!notes(&Venue { exchange_id: 7, exchange_type: "Exchanges::Unknown".into() }, user, &tickers));
    }
}
