//! Clients::Binance (and ::BinanceUs) for the tracker's reads (signed GETs), and Exchanges::Binance for the
//! engine's spot buys, one leg per basket member (spec E2): prices, balance, placement, polls and the fill rebuild. 2.x is the oracle; each
//! method names the 2.x method it ports. Binance.US is this adapter configured (Exchanges::BinanceUs < Exchanges::Binance): its host
//! (`US_URL`) and its rules row (`venue_rules::BINANCE_US`, which also names it in messages); nothing else differs.
use super::http::{self, HttpRequest, Transport, TransportError};
use super::{NewOrder, OrderKind, OrderState, PriceSide};
use crate::engine::candles::{self, Candle, Timeframe};
use crate::engine::model::Ticker;
use crate::engine::venue_rules::{VenueRules, BINANCE as RULES};
use crate::v2::BigDec;
use chrono::{DateTime, Utc};

pub const URL: &str = "https://api.binance.com";
pub const US_URL: &str = "https://api.binance.us";
pub const BINANCE: &str = "Exchanges::Binance";
pub const BINANCE_US: &str = "Exchanges::BinanceUs";
/// Exchanges::Binance::READ_RECV_WINDOW: signed reads use Binance's maximum.
pub const READ_RECV_WINDOW: &str = "60000";
/// Clients::Binance#new_order's default recvWindow, which Exchanges::Binance keeps for a placement: a stale order
/// is rejected (-1021), never executed late.
pub const PLACE_RECV_WINDOW: &str = "5000";
pub const UNREADABLE: &str = "Binance: unreadable response";
/// Named on a read answered with HTTP 429/418 (spec E §2.10, a listed divergence: 2.x fails it as a generic error), so
/// VenueRules::is_throttle sees it: BINANCE's only throttle text.
/// Why a lookup by client order id never ends in "absent" (spec E §2.6): `GET /api/v3/order?origClientOrderId` answering
/// -2013 for an order that does not exist is not confirmed by a recorded live (or testnet) answer. Until it is, the intent
/// stays and the operator settles it with `deltabadger resolve-placement`.
pub const ABSENCE_UNPROVEN: &str = "Binance: no order with this client order id was found, and the lookup is not confirmed live, so absence is not proven";
pub const HTTP_THROTTLE: &str = "Binance: request rate limit exceeded";
/// Exchanges::Binance::ERRORS[:invalid_key]: the venue's words that condemn a key (Exchange#condemning_invalid_key_error?).
pub const INVALID_KEY: [&str; 3] = ["API-key format invalid.", "Invalid API-key, IP, or permissions for action.", "Invalid Api-Key ID."];

/// The host a Binance-shaped venue (its registry row syncs balances through this adapter) reads from, and ExchangeProxy's
/// name for it.
pub fn host(exchange_type: &str) -> Option<(&'static str, &'static str)> {
    super::registry::row(exchange_type).filter(|r| r.balances == Some(super::registry::BalanceSync::Binance)).map(|r| (r.base, r.name_id))
}

/// Whether `base` is a host of this API: Binance's or Binance.US's (`venue::gate` counts their weight per host).
pub fn is_host(base: &str) -> bool { super::registry::ROWS.iter().any(|r| r.balances == Some(super::registry::BalanceSync::Binance) && r.base == base) }

/// Faraday::Utils.escape: everything but `[a-zA-Z0-9 .~_-]` percent-encoded (upper-case hex), then a space as "+".
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'~' | b'_' | b'-' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Faraday::Utils.build_query (FlatParamsEncoder): the pairs sorted by key, each escaped.
pub fn build_query(params: &[(&'static str, String)]) -> String {
    let mut sorted: Vec<&(&str, String)> = params.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    sorted.iter().map(|(k, v)| format!("{}={}", escape(k), escape(v))).collect::<Vec<_>>().join("&")
}

/// Client#hmac_sha256: lower-case hex.
pub fn sign(secret: &str, query: &str) -> String { super::sign::hmac(secret, query, super::sign::Encode::Hex) }

/// Client#timestamp_ms: `(Time.now.utc.to_f * 1_000).to_i`, in 2.x's Float arithmetic.
pub fn timestamp_ms(now: DateTime<Utc>) -> i64 {
    let seconds = now.timestamp() as f64 + f64::from(now.timestamp_subsec_nanos()) / 1e9;
    (seconds * 1000.0) as i64
}

/// What Exchanges::Binance reads from the exchange's tickers table while it trades: per venue symbol, its base and quote codes
/// and price decimals (#parse_order_data / #parse_trade_data `tickers.find_by(ticker:)`), and each venue code's asset symbol
/// (#asset_from_symbol: available tickers only, the first ticker naming a code wins).
#[derive(Clone, Debug, Default)]
pub struct Pairs { pub by_symbol: std::collections::HashMap<String, Pair>, pub assets: std::collections::HashMap<String, String> }

#[derive(Clone, Debug, PartialEq)]
pub struct Pair { pub base: String, pub quote: String, pub price_decimals: u8 }

impl Pairs {
    /// The exchange's tickers in id order, as the factory loads them for each venue it builds.
    pub fn load(c: &rusqlite::Connection, exchange_id: i64) -> Result<Self, String> {
        let mut s = c.prepare("SELECT t.ticker, t.base, t.quote, t.price_decimals, t.available, ba.symbol, qa.symbol FROM tickers t \
                               LEFT JOIN assets ba ON ba.id = t.base_asset_id LEFT JOIN assets qa ON qa.id = t.quote_asset_id \
                               WHERE t.exchange_id = ?1 ORDER BY t.id").map_err(|e| e.to_string())?;
        let rows = s.query_map([exchange_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?,
                                                      r.get::<_, Option<bool>>(4)?, r.get::<_, Option<String>>(5)?, r.get::<_, Option<String>>(6)?)))
            .and_then(|rows| rows.collect::<Result<Vec<_>, _>>()).map_err(|e| e.to_string())?;
        let mut pairs = Self::default();
        for (symbol, base, quote, decimals, available, base_asset, quote_asset) in rows {
            let price_decimals = u8::try_from(decimals).map_err(|_| format!("ticker {symbol}: price_decimals {decimals}"))?;
            if available == Some(true) {
                if let Some(a) = base_asset { pairs.assets.entry(base.clone()).or_insert(a); }
                if let Some(a) = quote_asset { pairs.assets.entry(quote.clone()).or_insert(a); }
            }
            pairs.by_symbol.entry(symbol).or_insert(Pair { base, quote, price_decimals });
        }
        Ok(pairs)
    }
}

#[derive(Clone)]
pub struct BinanceVenue<T: Transport> { transport: T, base: String, secret: String, pairs: Pairs, identity: Option<serde_json::Value>, rules: &'static VenueRules, background: bool,
                                         /// Whether a read of this venue met Binance's rate limit (`rate_limited`).
                                         limited: std::sync::Arc<std::sync::atomic::AtomicBool> }

impl<T: Transport> BinanceVenue<T> {
    /// GET /api/v3/account's free balance of the rows `pick` names by code; the last such row wins, absent is 0.
    async fn account_free(&self, pick: impl Fn(&str) -> bool) -> Result<BigDec, super::VenueError> {
        let r = self.signed_now("GET", "/api/v3/account", vec![("omitZeroBalances", "true".into()), ("recvWindow", READ_RECV_WINDOW.into())]);
        let body = self.call(&r, false).await?;
        let rows = body["balances"].as_array().ok_or_else(unreadable)?;
        let mut free = BigDec::zero();
        for row in rows {
            let Some(code) = row["asset"].as_str() else { continue };
            if !pick(code) { continue; }
            required(&row["locked"])?;
            free = required(&row["free"])?;
        }
        Ok(free)
    }

    pub fn new(transport: T, base: &str, secret: &str) -> Self { Self { transport, base: base.into(), secret: secret.into(), pairs: Pairs::default(), identity: None, rules: &RULES, background: false, limited: Default::default() } }
    /// Whether a read (`signed_get`, `public_get`) of this venue failed for Binance's rate limit and nothing else: its 429
    /// or 418, or a request held back for one (`venue::gate`). It says nothing about the key or the data: the read can be
    /// asked again. Told apart from the failure's text, which stays what 2.x records. Only through a transport that
    /// keeps a gate: elsewhere a 429 is the failure it always was.
    pub fn rate_limited(&self) -> bool { self.limited.load(std::sync::atomic::Ordering::Relaxed) }
    /// An import, a repair or a balance read: its requests yield the IP's request weight to the engine's first (`venue::gate`).
    pub fn background(mut self) -> Self { self.background = true; self }
    /// Another venue of this API (Binance.US: `venue_rules::BINANCE_US`); Binance's own by default.
    pub fn with_rules(mut self, rules: &'static VenueRules) -> Self { self.rules = rules; self }
    /// The key this venue sends with (`venue::key_identity`), recorded in each intent and compared before a recovery asks.
    pub fn with_identity(mut self, credentials: &crate::crypto::Credentials) -> Self { self.identity = Some(super::key_identity(&self.base, credentials)); self }
    /// Another host: local test servers and the ignored testnet recorder only.
    #[doc(hidden)]
    pub fn with_base(mut self, base: &str) -> Self { self.base = base.into(); self }
    /// The exchange's tickers (`Pairs::load`), which the trading methods read.
    pub fn with_pairs(mut self, pairs: Pairs) -> Self { self.pairs = pairs; self }

    /// One signed request as 2.x builds it, on GET, POST and DELETE alike: the call's params (nils compacted) and
    /// `timestamp`, signed over `build_query` of exactly those, and the signature added; Faraday then sends every pair in the
    /// query, sorted by key (a POST has no body).
    pub fn signed(&self, method: &'static str, path: &str, params: Vec<(&'static str, String)>, now: DateTime<Utc>) -> HttpRequest {
        self.request(method, path, super::sign::BINANCE_QUERY.sign(&self.secret, params, now))
    }

    fn request(&self, method: &'static str, path: &str, mut params: Vec<(&'static str, String)>) -> HttpRequest {
        params.sort_by(|a, b| a.0.cmp(b.0));
        HttpRequest { method, base: self.base.clone(), path: path.into(), query: params, body: None, not_after: None }
    }

    /// One signed GET (`signed`). `Ok`: the body of a 2xx answer of at most `limit` bytes, unparsed. `Err`: #with_rescue's
    /// text for the failure: the answer's body when it has one, else Faraday's own message (a transport failure included:
    /// 2.x returns it, it never raises).
    pub async fn signed_get(&self, path: &str, params: Vec<(&'static str, String)>, now: DateTime<Utc>, limit: usize) -> Result<String, String> {
        self.get(self.signed("GET", path, params, now), limit).await
    }

    /// History repair needs the status to distinguish retryable reads from unavailable historical
    /// windows. No response diagnostic escapes this boundary; normal sync keeps its 2.x contract.
    pub(crate) async fn history_get(&self, path: &str, params: Vec<(&'static str, String)>, now: DateTime<Utc>, limit: usize) -> Result<String, Option<u16>> {
        let request = self.signed("GET", path, params, now);
        let Ok(request) = self.admitted(&request).await else { return Err(None) };
        match self.transport.send_limited(&request, limit).await {
            Ok(response) if (200..300).contains(&response.status) => Ok(response.body),
            Ok(response) => Err(Some(response.status)),
            Err(_) => Err(None),
        }
    }

    /// An unsigned GET (2.x's #exchange_information): the params sorted, no key, no signature.
    pub async fn public_get(&self, path: &str, params: Vec<(&'static str, String)>, limit: usize) -> Result<String, String> { self.get(self.request("GET", path, params), limit).await }

    async fn get(&self, request: HttpRequest, limit: usize) -> Result<String, String> {
        let limited = || if self.transport.gate(&request.base).is_some() { self.limited.store(true, std::sync::atomic::Ordering::Relaxed) };
        let refused = |e: &TransportError| matches!(e, TransportError::NotSent(m) if m.starts_with(super::gate::REFUSED));
        let request = match self.admitted(&request).await {
            Ok(r) => r.into_owned(),
            Err(e) => { if refused(&e) { limited(); } let (TransportError::Permanent(m) | TransportError::NotSent(m) | TransportError::MaybeSent(m)) = e; return Err(self.transport.redact_diagnostic(&m)) }
        };
        let answer = self.transport.send_limited(&request, limit).await;
        if matches!(&answer, Ok(resp) if matches!(resp.status, 429 | 418)) || matches!(&answer, Err(e) if refused(e)) { limited(); }
        match answer {
            Err(TransportError::Permanent(m) | TransportError::NotSent(m) | TransportError::MaybeSent(m)) => Err(self.transport.redact_diagnostic(&m)),
            Ok(resp) if (200..300).contains(&resp.status) => Ok(resp.body),
            Ok(resp) if !resp.body.is_empty() => Err(resp.body),
            Ok(resp) => Err(format!("the server responded with status {} for GET {}", resp.status, request.url())),
        }
    }

    fn parse_order(&self, order_id: &str, o: &serde_json::Value) -> Result<Order, super::VenueError> { parse_order(self.rules.name, order_id, o, &self.pairs) }

    /// #get_order / #get_orders after parsing: an order that executed nothing keeps the order's own figures; one that did is
    /// rebuilt from all its trades (#get_aggregated_trades_for_orders): price and net amounts.
    async fn settle(&self, order: Order, order_id: &str) -> Result<OrderState, super::VenueError> {
        let Order { mut state, executed } = order;
        if executed.is_zero() { return Ok(state); }
        let fill = self.fill(order_id, &executed).await?;
        state.price = Some(fill.price);
        state.amount_exec = fill.amount_exec;
        state.quote_amount_exec = Some(fill.quote_amount_exec);
        Ok(state)
    }

    /// #get_aggregated_trades_for_orders for one order: myTrades by symbol and orderId, paged by trade id from 0 (without one
    /// Binance answers the latest trades), each trade once by its id, 100 pages at most; complete only when the gross
    /// quantities add up to executedQty, else 2.x's failure (the order stays waiting).
    async fn fill(&self, order_id: &str, executed: &BigDec) -> Result<Fill, super::VenueError> {
        let mut parts = order_id.split('-');
        let (symbol, ext) = (parts.next().unwrap_or_default(), crate::v2::to_i(parts.next().unwrap_or_default()));
        let mut trades: Vec<(i64, serde_json::Value)> = vec![];
        let mut from_id = 0i64;
        let mut exhausted = true;
        for _ in 0..PAGES {
            let r = self.signed_now("GET", "/api/v3/myTrades", vec![("symbol", symbol.to_string()), ("orderId", ext.to_string()),
                                    ("fromId", from_id.to_string()), ("limit", PAGE.to_string()), ("recvWindow", READ_RECV_WINDOW.into())]);
            let body = self.call(&r, false).await?;
            let page = body.as_array().ok_or_else(unreadable)?;
            for raw in page {
                let id = field(raw, "id")?.as_i64().ok_or_else(unreadable)?;
                match trades.iter_mut().find(|(t, _)| *t == id) { Some(slot) => slot.1 = raw.clone(), None => trades.push((id, raw.clone())) }
            }
            if page.len() < PAGE { exhausted = false; break; }
            from_id = trades.iter().map(|(id, _)| *id).max().unwrap_or_default() + 1;
        }
        if exhausted { return Err(super::VenueError::Rejected(vec![format!("Too many pages of {} {symbol} trades", self.rules.name)])); }
        let parsed = trades.iter().map(|(_, raw)| parse_trade(raw, &self.pairs)).collect::<Result<Vec<_>, _>>()?;
        if parsed.is_empty() || parsed.iter().fold(BigDec::zero(), |a, t| &a + &t.amount) != *executed {
            return Err(super::VenueError::Rejected(vec![format!("{} trades of order {order_id} do not add up to its executed quantity yet", self.rules.name)]));
        }
        aggregate(&parsed, self.pairs.by_symbol.get(symbol))
    }

    /// An import's read as it may go now (`venue::gate`): at once below the IP's mark for imports, which is every read
    /// of an install alone on its IP. Past the mark, or in a quiet period, it waits here for the next minute or the
    /// period's end, at most 5 minutes in all, and is then signed again (a signed request carries its timestamp); a
    /// longer wait is refused unsent. Only a `background` venue's GETs: an order, a cancel and the engine's own reads
    /// are never held (their callers checked the intent, the key and the clock before coming here).
    async fn admitted<'a>(&self, r: &'a HttpRequest) -> Result<std::borrow::Cow<'a, HttpRequest>, TransportError> {
        let gate = if self.background && r.method == "GET" && r.not_after.is_none() { self.transport.gate(&r.base) } else { None };
        let Some(gate) = gate else { return Ok(std::borrow::Cow::Borrowed(r)) };
        let mut now = self.transport.now();
        let Some(mut until) = gate.resume(&r.path, now) else { return Ok(std::borrow::Cow::Borrowed(r)) };
        let latest = now + chrono::Duration::seconds(300);
        // Asked again after each wait: the new minute may already be spent by the others.
        loop {
            if until > latest { return Err(TransportError::NotSent(super::gate::refused(until))); }
            crate::eline!("[Binance] an import's read of {} waits {} s for the IP's request weight", r.path, (until - now).num_seconds());
            tokio::time::sleep((until - now).to_std().unwrap_or_default()).await;
            now = self.transport.now();
            match gate.resume(&r.path, now) { Some(later) => until = later, None => break }
        }
        let mut r = r.clone();
        if r.query.iter().any(|(k, _)| *k == "signature") {
            let params = std::mem::take(&mut r.query).into_iter().filter(|(k, _)| !matches!(*k, "timestamp" | "signature")).collect();
            r.query = super::sign::BINANCE_QUERY.sign(&self.secret, params, self.transport.now());
            r.query.sort_by(|a, b| a.0.cmp(b.0));
        }
        Ok(std::borrow::Cow::Owned(r))
    }

    /// A signed trading call, stamped with the transport's clock just before it is sent (`Transport::now`).
    fn signed_now(&self, method: &'static str, path: &str, params: Vec<(&'static str, String)>) -> HttpRequest {
        self.signed(method, path, params, self.transport.now())
    }

    /// One call as 2.x's #with_rescue and Exchanges::Binance read it (Exchange#ambiguous_placement_error? for a
    /// placement). A transport failure that sent nothing is Transient; one that may have sent is Transient on a read and
    /// Ambiguous on a placement. A non-2xx answer is Faraday's raise_error, reported as #parse_error_message reads it (the
    /// body's `msg`, else the body, else Faraday's message); on a placement only a 4xx, or a -1021 rejection
    /// (Exchange::PLACEMENT_SAFE_TRANSIENT_ERRORS) whatever its status, is definitive. HTTP 429/418 on a read is a throttle
    /// (`HTTP_THROTTLE`). A 2xx that is not JSON, or holds a number out of range, is unreadable: never a parsed zero.
    pub(crate) async fn call(&self, r: &HttpRequest, placement: bool) -> Result<serde_json::Value, super::VenueError> {
        http::decode_json(&self.answer(r, placement).await?).map_err(|_| unreadable())
    }

    /// `call` for the bulk price and candle reads: a 2xx body that is not JSON is 2.x's Failure (its text), as
    /// Exchanges::Binance#get_tickers_prices and #get_candles return it, never a raise.
    async fn call_prices(&self, r: &HttpRequest) -> Result<serde_json::Value, super::VenueError> {
        let text = self.answer(r, false).await?;
        match http::decode_json(&text) {
            Err(http::DecodeError::NotJson) => Err(super::VenueError::Rejected(vec![self.transport.redact_diagnostic(&text)])),
            other => other.map_err(|_| unreadable()),
        }
    }

    /// One send: the 2xx body's text, or the failure.
    async fn answer(&self, r: &HttpRequest, placement: bool) -> Result<String, super::VenueError> {
        use super::VenueError;
        let r = &*self.admitted(r).await.map_err(|e| http::transport_failure(e, placement, |m| self.transport.redact_diagnostic(&m)))?;
        let resp = self.transport.send(r).await.map_err(|e| http::transport_failure(e, placement, |m| self.transport.redact_diagnostic(&m)))?;
        if !(200..300).contains(&resp.status) {
            if !placement && matches!(resp.status, 429 | 418) {
                return Err(VenueError::Rejected(vec![format!("the server responded with status {} ({HTTP_THROTTLE})", resp.status)]));
            }
            let message = if resp.body.is_empty() { format!("the server responded with status {} for {} {}", resp.status, r.method, r.url()) }
                          else { error_message(&resp.body) };
            if !placement && resp.status == 401 { return Err(VenueError::Unauthorized(vec![message])); }
            let definitive = (400..500).contains(&resp.status) || crate::engine::placement::safe_rejection(std::slice::from_ref(&message));
            return Err(if placement && !definitive { VenueError::Ambiguous(message) } else { refusal(placement, &resp.body, message) });
        }
        Ok(resp.body)
    }
}

/// Exchanges::Binance#get_tickers_prices' path (Clients::Binance#symbol_price_ticker, no symbol: the whole market).
pub const TICKER_PRICE: &str = "/api/v3/ticker/price";
/// The prices of a ticker/price answer, as Exchanges::Binance#get_tickers_prices reads them (`tickers_prices` says how).
/// Shared by the engine (`tickers_prices`) and the figures.
pub fn ticker_prices(body: &serde_json::Value) -> Result<Vec<(String, BigDec)>, super::VenueError> { ticker_prices_or(body, unreadable) }
/// `ticker_prices` with the venue's own unreadable answer: MEXC's ticker/price is Binance's shape (`mexc::ticker_prices`).
pub(crate) fn ticker_prices_or(body: &serde_json::Value, unreadable: fn() -> super::VenueError) -> Result<Vec<(String, BigDec)>, super::VenueError> {
    let mut out: Vec<(String, BigDec)> = vec![];
    for row in body.as_array().ok_or_else(unreadable)? {
        let symbol = super::dig_or_raise(row, "symbol")?.as_str().ok_or_else(unreadable)?.to_string();
        let price = match super::dig_or_raise(row, "price")? {
            v @ (serde_json::Value::String(_) | serde_json::Value::Number(_)) => crate::v2::json_to_d(v).ok().flatten(),
            _ => return Err(unreadable()),
        };
        // `prices_hash[ticker] = price`: a symbol listed twice keeps its last price.
        out.retain(|(s, _)| *s != symbol);
        if let Some(p) = price { out.push((symbol, p)); }
    }
    Ok(out)
}
pub(crate) fn unreadable() -> super::VenueError { super::VenueError::Ambiguous(UNREADABLE.into()) }

/// Exchanges::Binance#parse_error_message, as #get_balances applies it to a failure: the JSON body's `msg` when present,
/// else the failure's own text.
pub fn error_message(text: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(text).ok().as_ref().and_then(|v| v.as_object()).and_then(|o| o.get("msg")) {
        Some(serde_json::Value::String(s)) if !crate::v2::blank(s) => s.clone(),
        Some(v) if !v.is_null() && !v.is_string() && v != &serde_json::Value::Bool(false) => v.to_string(),
        _ => text.to_string(),
    }
}

/// The JSON body's `code`, which `error_message` drops whenever `msg` is present (Binance and MEXC send both).
pub fn error_code(text: &str) -> Option<String> { body_code(text, "code") }

/// A28-3d-2: the JSON body's `key` as text: an integer's digits or a non-blank string (Bitvavo's `errorCode`, Gemini's
/// `reason`, Bitget's string `code`).
pub fn body_code(text: &str, key: &str) -> Option<String> {
    match serde_json::from_str::<serde_json::Value>(text).ok()?.get(key)? {
        serde_json::Value::Number(n) if n.is_i64() || n.is_u64() => Some(n.to_string()),
        serde_json::Value::String(s) if !crate::v2::blank(s) => Some(s.clone()),
        _ => None,
    }
}

/// A definitive refusal: a placement's carries the body's `code` beside the text (`VenueError::Coded`), a read's is the
/// text alone, as before.
pub(crate) fn refusal(placement: bool, body: &str, message: String) -> super::VenueError {
    match error_code(body).filter(|_| placement) {
        Some(code) => super::VenueError::Coded { code, errors: vec![message] },
        None => super::VenueError::Rejected(vec![message]),
    }
}

/// Exchange#condemning_invalid_key_error? for Binance and Binance.US: the failure names one of the venue's own words.
pub fn condemns(text: &str) -> bool { INVALID_KEY.iter().any(|m| text.contains(m)) }

/// #get_orders / #get_aggregated_trades_for_orders: a page's size, and the most pages one walk reads.
const PAGE: usize = 1000;
const PAGES: usize = 100;

/// One order as #parse_order_data reads it, before its fill is settled (`BinanceVenue::settle`).
#[derive(Clone, Debug, PartialEq)]
pub struct Order { pub state: OrderState, pub executed: BigDec }

/// One trade as #parse_trade_data reads it: gross, then net of a commission in the base (buy −, sell +) or the quote
/// (buy +, sell −); a commission in a third asset (BNB) is ignored.
#[derive(Clone, Debug, PartialEq)]
pub struct Trade { pub price: BigDec, pub amount: BigDec, pub quote_amount: BigDec, pub amount_exec: BigDec, pub quote_amount_exec: BigDec }

/// What #aggregate_trades gives the order: the qty-weighted price (rounded half up to the pair's price decimals when the
/// pair is known) and the summed net amounts.
#[derive(Clone, Debug, PartialEq)]
pub struct Fill { pub price: BigDec, pub amount_exec: BigDec, pub quote_amount_exec: BigDec }

fn field<'a>(v: &'a serde_json::Value, key: &str) -> Result<&'a serde_json::Value, super::VenueError> { super::json::field(v, key, unreadable) }

/// How a Binance-shaped venue's #parse_order_data differs (plan VB §1.5, `parse_binance_shaped`): its ORDER_STATUS_MAP and
/// what an unlisted status is (Binance: Unknown, the poll decides; None: refused, as 2.x raises "Unknown <venue> order
/// status"), whether the fills' average replaces the price whenever something filled (MEXC X2) or only a zero price
/// (Binance), and whether origQuoteOrderQty may be absent (MEXC's `&.to_d`).
pub struct Shape { pub statuses: &'static [(&'static str, super::OrderStatus)], pub unlisted: Option<super::OrderStatus>, pub average_whenever_filled: bool,
                   pub quote_optional: bool }

/// Exchanges::Binance::ORDER_STATUS_MAP; PENDING_CANCEL, and anything else, is Unknown (2.x raises; spec E §2.4).
pub const BINANCE_SHAPE: Shape = Shape {
    statuses: &[("NEW", super::OrderStatus::Open), ("PENDING_NEW", super::OrderStatus::Open), ("PARTIALLY_FILLED", super::OrderStatus::Open),
                ("FILLED", super::OrderStatus::Closed), ("CANCELED", super::OrderStatus::Cancelled), ("EXPIRED", super::OrderStatus::Cancelled),
                ("EXPIRED_IN_MATCH", super::OrderStatus::Cancelled), ("REJECTED", super::OrderStatus::Failed)],
    unlisted: Some(super::OrderStatus::Unknown), average_whenever_filled: false, quote_optional: false,
};

/// Exchanges::Binance#parse_order_data (`parse_binance_shaped` with Binance's shape).
pub fn parse_order(name: &str, order_id: &str, o: &serde_json::Value, pairs: &Pairs) -> Result<Order, super::VenueError> {
    parse_binance_shaped(name, order_id, o, pairs, &BINANCE_SHAPE)
}

/// A Binance-shaped #parse_order_data (Binance, MEXC). The status by `shape`. An order type other than MARKET or LIMIT is
/// refused, as 2.x raises. The fills' average (cummulativeQuoteQty / executedQty, rounded half up to the listed pair's
/// price decimals) replaces the price when something filled: always (MEXC) or only when the price is zero (Binance).
pub fn parse_binance_shaped(name: &str, order_id: &str, o: &serde_json::Value, pairs: &Pairs, shape: &Shape) -> Result<Order, super::VenueError> {
    let symbol = field(o, "symbol")?.as_str().ok_or_else(unreadable)?;
    let limit = match field(o, "type")?.as_str() {
        Some("MARKET") => false, Some("LIMIT") => true,
        other => return Err(super::VenueError::Rejected(vec![format!("Unknown {name} order type: {}", other.unwrap_or_default())])),
    };
    let nonzero = |d: BigDec| (!d.is_zero()).then_some(d);
    let amount = nonzero(required(field(o, "origQty")?)?);
    let quote_amount = match &o["origQuoteOrderQty"] {
        serde_json::Value::Null if shape.quote_optional => None,
        _ => nonzero(required(field(o, "origQuoteOrderQty")?)?),
    };
    let sell = field(o, "side")?.as_str().ok_or_else(unreadable)?.eq_ignore_ascii_case("sell");
    let executed = required(field(o, "executedQty")?)?;
    // "for some historical orders" the cumulative quote is negative: nil, never written.
    let quote_executed = Some(required(field(o, "cummulativeQuoteQty")?)?).filter(|q| *q >= BigDec::zero());
    let status = field(o, "status")?.as_str();
    let status = match (shape.statuses.iter().find(|(s, _)| Some(*s) == status), shape.unlisted) {
        (Some((_, listed)), _) => *listed,
        (None, Some(unlisted)) => unlisted,
        (None, None) => return Err(super::VenueError::Rejected(vec![format!("Unknown {name} order status: {}", status.unwrap_or_default())])),
    };
    let mut price = required(field(o, "price")?)?;
    if (shape.average_whenever_filled || price.is_zero()) && executed.is_positive() {
        if let Some(q) = quote_executed.as_ref().filter(|q| q.is_positive()) {
            price = q.div(&executed).expect("executed is positive");
            if let Some(pair) = pairs.by_symbol.get(symbol) { price = price.round(pair.price_decimals); }
        }
    }
    let state = OrderState { own_id: super::own_id(&o["orderId"]), client_id: super::reference(&o["clientOrderId"]).or_else(|| super::reference(&o["clientOrderID"])), zero_fill_at: None, txid: order_id.into(), status, price: nonzero(price), amount, quote_amount, amount_exec: executed.clone(),
                             quote_amount_exec: quote_executed, limit, sell, pair: Some(symbol.into()), asset_class: None };
    Ok(Order { state, executed })
}

/// Exchanges::Binance#parse_trade_data. The commission's asset is matched against the pair's base and quote, or, for a symbol
/// the exchange no longer lists (a renamed pair), against the symbol's start and end.
pub fn parse_trade(t: &serde_json::Value, pairs: &Pairs) -> Result<Trade, super::VenueError> {
    let symbol = field(t, "symbol")?.as_str().ok_or_else(unreadable)?;
    field(t, "orderId")?;
    let (price, amount, quote_amount, commission) =
        (required(field(t, "price")?)?, required(field(t, "qty")?)?, required(field(t, "quoteQty")?)?, required(field(t, "commission")?)?);
    let asset = field(t, "commissionAsset")?.as_str().ok_or_else(unreadable)?;
    let buy = *field(t, "isBuyer")? == serde_json::Value::Bool(true);
    field(t, "isMaker")?;
    let (in_base, in_quote) = match pairs.by_symbol.get(symbol) {
        Some(p) => (asset == p.base, asset == p.quote),
        None => (symbol.starts_with(asset), symbol.ends_with(asset)),
    };
    let amount_exec = if in_base { if buy { &amount - &commission } else { &amount + &commission } } else { amount.clone() };
    let quote_amount_exec = if in_quote { if buy { &quote_amount + &commission } else { &quote_amount - &commission } } else { quote_amount.clone() };
    Ok(Trade { price, amount, quote_amount, amount_exec, quote_amount_exec })
}

/// Exchanges::Binance#aggregate_trades over one order's trades (never empty: the caller refuses that first).
/// Utilities::Math.weighted_average divides the BigDecimal Σ price×qty by Σ qty `.to_f`: a Float divisor, as 2.x converts it
/// (`BigDec::from_f64`, Float#to_d).
pub fn aggregate(trades: &[Trade], pair: Option<&Pair>) -> Result<Fill, super::VenueError> {
    let total = |f: fn(&Trade) -> &BigDec| trades.iter().fold(BigDec::zero(), |a, t| &a + f(t));
    let weighted = trades.iter().fold(BigDec::zero(), |a, t| &a + &(&t.price * &t.amount));
    let divisor = BigDec::from_f64(total(|t| &t.amount).to_f()).map_err(|_| unreadable())?;
    let mut price = weighted.div(&divisor).ok_or_else(unreadable)?;
    if let Some(p) = pair { price = price.round(p.price_decimals); }
    Ok(Fill { price, amount_exec: total(|t| &t.amount_exec), quote_amount_exec: total(|t| &t.quote_amount_exec) })
}

fn required(v: &serde_json::Value) -> Result<BigDec, super::VenueError> { super::json::required(v, unreadable) }

impl<T: Transport> BinanceVenue<T> {
    /// #get_balances' `free` for one Binance asset code (never free + locked). Absent is 0; unreadable is an error.
    async fn free_of(&self, code: &str) -> Result<BigDec, super::VenueError> {
        let r = self.signed_now("GET", "/api/v3/account", vec![("omitZeroBalances", "true".into()), ("recvWindow", READ_RECV_WINDOW.into())]);
        let body = self.call(&r, false).await?;
        let mut free = BigDec::zero();
        for row in body["balances"].as_array().ok_or_else(unreadable)? {
            if row["asset"].as_str() != Some(code) { continue; }
            required(&row["locked"])?;
            free = required(&row["free"])?;
        }
        Ok(free)
    }
}

impl<T: Transport> super::Venue for BinanceVenue<T> {
    fn rules(&self) -> &'static VenueRules { self.rules }

    async fn withdraw(&self, request: &crate::engine::withdrawal::Request) -> crate::engine::withdrawal::SendResult {
        self.send_withdrawal(request).await
    }
    async fn withdrawal_lookup(&self, request: &crate::engine::withdrawal::Request) -> crate::engine::withdrawal::LookupResult {
        self.lookup_withdrawal(request).await
    }

    /// Exchanges::Binance#list_withdrawal_addresses' read: GET capital/withdraw/address/list (the gem's recvWindow), the
    /// rows for `coin` with their network and addressTag (`withdrawal::binance_entries`). Binance.US lists none
    /// (D-RULE-BINANCE-US-UNSUPPORTED).
    async fn withdrawal_addresses(&self, coin: &str) -> Result<Vec<super::withdrawal::Entry>, super::VenueError> {
        if self.rules.exchange_type != BINANCE { return Err(super::withdrawal::not_connected()); }
        let r = self.signed_now("GET", super::withdrawal::BINANCE_ADDRESSES, vec![("recvWindow", super::withdrawal::RECV_WINDOW.into())]);
        super::withdrawal::binance_entries(&self.call(&r, false).await.map_err(super::withdrawal::scrub)?, coin)
    }

    /// Exchanges::Binance#fetch_withdrawal_fees!' read: GET capital/config/getall, `coin`'s networks.
    async fn withdrawal_networks(&self, coin: &str) -> Result<Option<super::withdrawal::Coin>, super::VenueError> {
        if self.rules.exchange_type != BINANCE { return Err(super::withdrawal::not_connected()); }
        let r = self.signed_now("GET", super::withdrawal::BINANCE_COINS, vec![("recvWindow", super::withdrawal::RECV_WINDOW.into())]);
        super::withdrawal::coin_networks(&self.call(&r, false).await.map_err(super::withdrawal::scrub)?, coin, "Binance")
    }

    /// The selected network's flat withdrawFee (D-RULE-CHAIN-FEE), whatever the amount.
    async fn withdrawal_fee(&self, destination: &super::withdrawal::Destination, _amount: &BigDec) -> Result<Option<BigDec>, super::VenueError> {
        let super::withdrawal::Destination::Binance { coin, network, .. } = destination else { return Err(super::withdrawal::not_connected()) };
        Ok(self.withdrawal_networks(coin).await?.and_then(|c| super::withdrawal::network_fee(&c, network)))
    }
    fn placement_identity(&self) -> Option<serde_json::Value> { self.identity.clone() }

    /// Exchanges::Binance#get_ask_price / #get_bid_price through #get_bid_ask_price (bookTicker: all four of bidPrice, bidQty, askPrice and
    /// askQty are dug for), and #get_last_price (ticker/price). A failure is #parse_error_message's text; a zero price raises
    /// "Wrong … price", naming the pair.
    async fn price(&self, ticker: &Ticker, side: PriceSide) -> Result<BigDec, super::VenueError> {
        let symbol = vec![("symbol", ticker.ticker.clone())];
        let (price, label) = match side {
            PriceSide::Ask | PriceSide::Bid => {
                let body = self.call(&self.request("GET", "/api/v3/ticker/bookTicker", symbol), false).await?;
                for field in ["bidPrice", "bidQty", "askPrice", "askQty"] { required(&body[field])?; }
                if side == PriceSide::Bid { (required(&body["bidPrice"])?, "bid") } else { (required(&body["askPrice"])?, "ask") }
            }
            PriceSide::Last => (required(&self.call(&self.request("GET", "/api/v3/ticker/price", symbol), false).await?["price"])?, "last"),
        };
        if price.is_zero() { return Err(super::VenueError::Rejected(vec![format!("Wrong {label} price for {}: {}", ticker.ticker, price.to_s_f())])); }
        Ok(price)
    }

    /// #set_market_order / #set_limit_order through Clients::Binance#new_order: POST /api/v3/order, every field in the query.
    /// A market buy is `quoteOrderQty` or `quantity` with selfTradePreventionMode EXPIRE_MAKER; a limit buy GTC `price` and
    /// `quantity` (2.x sends no STP there). Plus Rust's `newClientOrderId` (the intent id; 2.x sends none) and the gem's
    /// default recvWindow. Sent at most once. The stored id is "SYMBOL-<orderId>" (ids repeat across symbols); an answer
    /// without an orderId (2.x would store "SYMBOL-") may have placed the order: Ambiguous.
    async fn add_order(&self, o: &NewOrder) -> Result<String, super::VenueError> {
        let mut params = vec![("symbol", o.pair.clone()), ("side", o.side.as_str().to_ascii_uppercase())];
        let kind = match &o.kind {
            OrderKind::Market => {
                params.extend([("type", "MARKET".into()), (if o.quote_volume { "quoteOrderQty" } else { "quantity" }, o.volume.clone()),
                               ("selfTradePreventionMode", "EXPIRE_MAKER".into())]);
                "market"
            }
            OrderKind::Limit { price } => {
                params.extend([("type", "LIMIT".into()), ("timeInForce", "GTC".into()), ("price", price.clone()), ("quantity", o.volume.clone())]);
                "limit"
            }
            OrderKind::Crossed { .. } => return Err(super::not_crossing("Binance")),
        };
        params.extend([("newClientOrderId", o.cl_ord_id.clone()), ("recvWindow", PLACE_RECV_WINDOW.into())]);
        // The absolute bound on the send, as for every venue: the intent's send window, plus the request budget.
        let r = HttpRequest { not_after: Some(o.deadline + chrono::Duration::from_std(http::TOTAL_TIMEOUT).expect("45 s")),
                              ..self.signed_now("POST", "/api/v3/order", params) };
        let body = self.call(&r, true).await?;
        let id = match &body["orderId"] {
            serde_json::Value::Number(n) if n.is_u64() || n.is_i64() => n.to_string(),
            serde_json::Value::String(s) if !s.is_empty() => s.clone(),
            _ => return Err(super::VenueError::Ambiguous(format!("Failed to set {} {kind} order (order_id is {}-)", self.rules.name, o.pair))),
        };
        Ok(format!("{}-{id}", o.pair))
    }
    /// #get_orders: per symbol (the stored "SYMBOL-<orderId>"), allOrders from the smallest id up, 1000 a page, a full page
    /// moving past its last id, a short one ending the walk (100 pages at most); each order with an execution is rebuilt from
    /// its trades. An id the venue did not return is simply absent (#get_orders answers `missing: []`).
    async fn orders(&self, txids: &[String]) -> Result<Vec<OrderState>, super::VenueError> {
        let mut by_symbol: Vec<(&str, Vec<i64>)> = vec![];
        for id in txids {
            let symbol = id.split('-').next().unwrap_or_default();
            let ext = crate::v2::to_i(id.rsplit('-').next().unwrap_or_default());
            match by_symbol.iter_mut().find(|(s, _)| *s == symbol) { Some((_, v)) => v.push(ext), None => by_symbol.push((symbol, vec![ext])) }
        }
        let mut found: Vec<(Order, String)> = vec![];
        for (symbol, mut wanted) in by_symbol {
            let mut from_id = wanted.iter().copied().min().unwrap_or_default();
            let mut exhausted = true;
            for _ in 0..PAGES {
                let r = self.signed_now("GET", "/api/v3/allOrders", vec![("symbol", symbol.to_string()), ("orderId", from_id.to_string()),
                                        ("limit", PAGE.to_string()), ("recvWindow", READ_RECV_WINDOW.into())]);
                let body = self.call(&r, false).await?;
                let page = body.as_array().ok_or_else(unreadable)?;
                let mut last = None;
                for raw in page {
                    let ext = raw["orderId"].as_i64().ok_or_else(unreadable)?;
                    last = last.max(Some(ext));
                    if !wanted.contains(&ext) { continue; }
                    let id = format!("{symbol}-{ext}");
                    found.push((self.parse_order(&id, raw)?, id));
                    wanted.retain(|w| *w != ext);
                }
                if wanted.is_empty() || page.len() < PAGE { exhausted = false; break; }
                from_id = wanted.iter().copied().min().unwrap_or_default().max(last.unwrap_or_default() + 1);
            }
            if exhausted { return Err(super::VenueError::Rejected(vec![format!("Too many pages of {} {symbol} orders", self.rules.name)])); }
        }
        // 2.x rebuilds after every symbol's walk, in the order the orders were found.
        let mut out = vec![];
        for (order, id) in found { out.push(self.settle(order, &id).await?); }
        Ok(out)
    }

    /// A28-3 (PLAN-A28-3 §1, §5, r1.3, r2.2): allOrders per symbol, created from `from` to `to` (startTime/endTime in ms, as
    /// 2.x's own allOrders reads send them), 1000 a page; every state, open orders included. A full page is a cap
    /// (incomplete); rows outside the window are dropped. Each row read strictly (`created_order`), never by the booking parse.
    async fn orders_created(&self, symbols: &[String], from: DateTime<Utc>, to: DateTime<Utc>, deadline: tokio::time::Instant) -> Result<super::Created, super::HistoryError> {
        use super::HistoryError::{Refused, Retry};
        // allOrders answers at most 24 hours between startTime and endTime.
        if to < from || to - from > chrono::Duration::hours(24) { return Err(Refused(format!("{}: an order-history window over a day", self.rules.name))); }
        let mut out = super::Created { orders: vec![], complete: true };
        for symbol in symbols {
            let r = self.signed_now("GET", "/api/v3/allOrders", vec![("symbol", symbol.clone()), ("startTime", from.timestamp_millis().to_string()),
                                    ("endTime", to.timestamp_millis().to_string()), ("limit", PAGE.to_string()), ("recvWindow", READ_RECV_WINDOW.into())]);
            let page = match super::by_deadline(deadline, self.history_page(&r)).await.and_then(|b| match b { serde_json::Value::Array(rows) => Ok(rows), _ => Err(Retry(UNREADABLE.into())) }) {
                Ok(rows) => rows,
                Err(e) if out.orders.is_empty() => return Err(e),
                Err(_) => { out.complete = false; continue; }
            };
            if page.len() >= PAGE { out.complete = false; }
            for raw in &page {
                match created_order(symbol, raw) {
                    Some(o) if o.created_at >= from && o.created_at <= to => out.orders.push(o),
                    Some(_) => {}
                    None => out.complete = false,
                }
            }
        }
        Ok(out)
    }

    /// #get_order (Bot::FetchAndUpdateOrderJob): GET /api/v3/order by symbol and orderId, rebuilt from its trades when it
    /// executed. Binance states no identity to check: the callback is Alpaca's.
    async fn order_identified<F>(&self, txid: &str, _identify: F) -> Result<(Vec<OrderState>, Vec<String>), super::VenueError>
    where F: FnMut(&str, Option<&str>, Option<&str>) -> Result<bool, super::VenueError> {
        let mut parts = txid.split('-');
        let (symbol, ext) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
        let r = self.signed_now("GET", "/api/v3/order", vec![("symbol", symbol.to_string()), ("orderId", ext.to_string()), ("recvWindow", READ_RECV_WINDOW.into())]);
        let body = self.call(&r, false).await?;
        let order = self.parse_order(txid, &body)?;
        Ok((vec![self.settle(order, txid).await?], vec![]))
    }
    /// GET /api/v3/order by the intent's symbol and origClientOrderId (spec E §2.6), read with the read recvWindow. A found
    /// order is the intent's only when the answer names that symbol and that client order id; it is then read as #get_order
    /// reads one (its fill rebuilt from its trades). Any other answer, -2013 "Order does not exist." included, is incomplete:
    /// that answer for an absent order is not yet confirmed by a recorded live answer (ABSENCE_UNPROVEN).
    async fn order_by_client_id(&self, cl_ord_id: &str, symbol: &str, _since: DateTime<Utc>) -> Result<Option<OrderState>, super::VenueError> {
        let r = self.signed_now("GET", "/api/v3/order", vec![("symbol", symbol.to_string()), ("origClientOrderId", cl_ord_id.to_string()),
                                                          ("recvWindow", READ_RECV_WINDOW.into())]);
        let body = match self.call(&r, false).await {
            Ok(body) => body,
            Err(super::VenueError::Rejected(e) | super::VenueError::Unauthorized(e)) if e.iter().any(|m| m == "Order does not exist.") => return Err(super::VenueError::Ambiguous(ABSENCE_UNPROVEN.into())),
            Err(e) => return Err(e),
        };
        let ext = match &body["orderId"] { serde_json::Value::Number(n) if n.is_i64() || n.is_u64() => n.to_string(), _ => return Err(unreadable()) };
        if body["symbol"].as_str() != Some(symbol) || body["clientOrderId"].as_str() != Some(cl_ord_id) {
            return Err(super::VenueError::Rejected(vec![format!("{} answered for client order id {cl_ord_id} on {symbol} with another order", self.rules.name)]));
        }
        let id = format!("{symbol}-{ext}");
        let order = self.parse_order(&id, &body)?;
        self.settle(order, &id).await.map(Some)
    }
    /// 2.x's trade fallback is inside #get_orders (the fill rebuild); a missing order is never looked up in trades.
    async fn fills_from_trades(&self, _txids: &[String], _since: DateTime<Utc>) -> Result<Vec<OrderState>, super::VenueError> { Ok(vec![]) }

    /// Exchanges::Binance#get_balances for the quote asset: GET /api/v3/account (omitZeroBalances, the read recvWindow), each
    /// row's venue code mapped to its asset (#asset_from_symbol), `free`; the last row naming the asset wins, absent is 0.
    async fn balance(&self, asset_symbol: &str, _all_crypto: bool) -> Result<BigDec, super::VenueError> {
        self.account_free(|code| self.pairs.assets.get(code).map(String::as_str) == Some(asset_symbol)).await
    }

    /// The withdrawal's free balance: the same account read, the row under the coin's own code.
    async fn withdrawal_balance(&self, coin: &str) -> Result<BigDec, super::VenueError> {
        self.account_free(|code| code == coin).await
    }

    /// The base's free balance for a seller: the same account read, the row whose venue code is the ticker's base code (the
    /// code #asset_from_symbol resolves to the ticker's base asset). The last such row wins, absent is 0.
    async fn free_base_balance(&self, ticker: &Ticker) -> Result<BigDec, super::VenueError> { self.free_of(&ticker.base_code).await }

    async fn settled_quote_balance<F>(&self, ticker: &Ticker, _catalog: F) -> Result<BigDec, super::VenueError>
    where F: FnOnce() -> Result<crate::sync::balances::Catalog, super::VenueError> { self.free_of(&ticker.quote_code).await }

    /// Exchanges::Binance#get_tickers_prices: /api/v3/ticker/price for every symbol (`symbols:` is ignored, as in 2.x),
    /// each `dig_or_raise`d `symbol` and `price`, the price as `price.to_d` reads it (an Integer exactly, a Float by
    /// Float#to_d, a string as a decimal; a zero is kept). DIVERGES on purpose (v2::json_to_d, Q6): a string that is no
    /// decimal ("abc", "12x") is left out, so the member reads unpriced, where String#to_d makes it 0 or 12. 2.x caches
    /// the answer for a minute; this reads fresh. Each price is its decimal's `to_s('F')`.
    async fn tickers_prices(&self, _symbols: &[String]) -> Result<Vec<(String, serde_json::Value)>, super::VenueError> {
        let body = self.call_prices(&self.request("GET", TICKER_PRICE, vec![])).await?;
        Ok(ticker_prices(&body)?.into_iter().map(|(symbol, price)| (symbol, serde_json::Value::String(price.to_s_f()))).collect())
    }

    /// #cancel_order through Clients::Binance#cancel_order: DELETE /api/v3/order by the stored "SYMBOL-<orderId>", with the
    /// gem's default recvWindow; a failure is #parse_error_message's text.
    async fn cancel(&self, txid: &str) -> Result<(), super::VenueError> {
        let mut parts = txid.split('-');
        let (symbol, ext) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
        let r = self.signed_now("DELETE", "/api/v3/order", vec![("symbol", symbol.to_string()), ("orderId", ext.to_string()), ("recvWindow", PLACE_RECV_WINDOW.into())]);
        self.call(&r, false).await.map(|_| ())
    }

    /// Exchanges::Binance#get_candles (Binance.US runs the same): pages of up to 1000 klines from `startTime`, the start's
    /// whole seconds in milliseconds. Each row's time is read in whole seconds (`Time.at(ms / 1000)`); every row is kept,
    /// the forming one too, nothing built. A page whose last row opened at or before `timeframe.ago` (in whole seconds,
    /// times 1000, at that page) asks again from a second after that row; an empty page, or a later last row, ends the
    /// walk. Any failed page fails the read (#parse_error_message's `msg`, else 2.x's text; a 2xx that is not JSON
    /// is that text too). D-COND-CANDLE-CAP: past MAX_CANDLE_PAGES pages it is a settled failure.
    async fn candles(&self, ticker: &Ticker, start_at: DateTime<Utc>, timeframe: Timeframe) -> Result<Vec<Candle>, super::VenueError> {
        let mut start = start_at.timestamp();
        let mut out = vec![];
        for _ in 0..candles::MAX_CANDLE_PAGES {
            let r = self.request("GET", KLINES, vec![("symbol", ticker.ticker.clone()), ("startTime", start.saturating_mul(1000).to_string()),
                                                     ("interval", kline_interval(timeframe).into()), ("limit", "1000".into()), ("timeZone", "0".into())]);
            let body = self.call_prices(&r).await?;
            let mut last = None;
            for row in body.as_array().ok_or_else(unreadable)? {
                let row = row.as_array().ok_or_else(unreadable)?;
                // A float time (2.x's `Time.at` takes it) is unreadable: Binance sends integers (D-COND-CANDLE-UNREADABLE).
                let ms = row.first().and_then(serde_json::Value::as_i64).ok_or_else(unreadable)?;
                let at = DateTime::from_timestamp(ms.div_euclid(1000), 0).ok_or_else(unreadable)?;
                let field = |i: usize| row.get(i).unwrap_or(&serde_json::Value::Null);
                out.push(candles::read(at, [field(1), field(2), field(3), field(4)], field(5)).ok_or_else(unreadable)?);
                last = Some(ms);
            }
            match last {
                Some(ms) if ms <= timeframe.ago(self.transport.now()).timestamp().saturating_mul(1000) => start = ms.div_euclid(1000).saturating_add(1),
                _ => return Ok(out),
            }
        }
        Err(super::VenueError::Rejected(vec![format!("{}: more than {} pages of candles", self.rules.name, candles::MAX_CANDLE_PAGES)]))
    }
}

impl<T: Transport> BinanceVenue<T> {
    /// A28-3: one order-history request, its failure classed by the HTTP status and Binance's code (r1.3): 401/403, -2014
    /// or -2015 is the key's refusal; a throttle, a server error, a transport failure or anything else may pass later.
    async fn history_page(&self, r: &HttpRequest) -> Result<serde_json::Value, super::HistoryError> {
        use super::HistoryError::{Refused, Retry};
        let resp = self.transport.send_limited(r, http::MAX_BODY).await.map_err(|e| match e {
            TransportError::Permanent(m) | TransportError::NotSent(m) | TransportError::MaybeSent(m) => Retry(self.transport.redact_diagnostic(&m)),
        })?;
        if !(200..300).contains(&resp.status) {
            let message = self.transport.redact_diagnostic(&format!("HTTP {}: {}", resp.status, error_message(&resp.body)));
            let refused = matches!(resp.status, 401 | 403) || matches!(error_code(&resp.body).as_deref(), Some("-2014" | "-2015"));
            return Err(if refused { Refused(message) } else { Retry(message) });
        }
        http::decode_json(&resp.body).map_err(|_| Retry(UNREADABLE.into()))
    }
}

/// A28-3 (r1.2): one allOrders row read strictly for the report, never by #parse_order_data (the booking parse): each field
/// present and of its documented type, the creation time `time` (ms, which no 2.x client reads) included; side BUY or
/// SELL; type MARKET or LIMIT (a positive price); a status Binance documents. None for anything else. The size is
/// `origQuoteOrderQty` for a market order placed in the quote, else `origQty`; a negative `cummulativeQuoteQty` ("for
/// some historical orders") is an unknown quote.
pub fn created_order(symbol: &str, o: &serde_json::Value) -> Option<super::CreatedOrder> {
    use super::{CreatedKind, CreatedOrder, CreatedSize, CreatedState, Side};
    let text = |k: &str| o.get(k).and_then(serde_json::Value::as_str);
    let zero = BigDec::zero();
    let dec = |k: &str| text(k).and_then(|s| BigDec::parse(s).ok());
    let amount = |k: &str| dec(k).filter(|d| *d >= zero);
    if text("symbol")? != symbol { return None; }
    let id = o.get("orderId")?.as_u64()?;
    let created_at = DateTime::from_timestamp_millis(o.get("time")?.as_i64().filter(|t| *t > 0)?)?;
    let side = match text("side")? { "BUY" => Side::Buy, "SELL" => Side::Sell, _ => return None };
    let filled_base = amount("executedQty")?;
    let filled_quote = Some(dec("cummulativeQuoteQty")?).filter(|q| *q >= zero);
    let (orig, orig_quote, price) = (amount("origQty")?, amount("origQuoteOrderQty")?, amount("price")?);
    let kind = match text("type")? { "MARKET" => CreatedKind::Market, "LIMIT" if price.is_positive() => CreatedKind::Limit { price }, _ => return None };
    let size = if kind == CreatedKind::Market && orig_quote.is_positive() { CreatedSize::Quote(orig_quote) }
               else if orig.is_positive() { CreatedSize::Base(orig) } else { return None };
    let filled = filled_base.is_positive();
    let state = match text("status")? {
        "NEW" | "PARTIALLY_FILLED" => CreatedState::of(true, filled),
        "FILLED" if filled => CreatedState::Filled,
        "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH" | "REJECTED" => CreatedState::of(false, filled),
        _ => return None,
    };
    Some(CreatedOrder { external_id: format!("{symbol}-{id}"), symbol: symbol.into(), created_at, side, kind, size, state, filled_base, filled_quote })
}

/// A28-3d-1 (D-HISTORY-DOC-BUILT, r1.1, r1.3): `created_order` for a Binance-shaped venue (MEXC, Bitrue, BingX), each
/// field as `parse_binance_shaped` reads it (a decimal string or number), its state by the venue's `shape`: Open → open,
/// Closed → filled (something executed), Cancelled / Failed → ended; Unknown or unlisted → None. The row's own `symbol` is
/// the asked one; `orderId` a JSON integer or a non-empty `[A-Za-z0-9_]` string, kept as written (the id `add_order`
/// stores); `time` ms; type MARKET or LIMIT (a positive price); `cummulativeQuoteQty` present and not negative.
pub fn created_order_shaped(symbol: &str, o: &serde_json::Value, shape: &Shape) -> Option<super::CreatedOrder> {
    use super::{CreatedKind, CreatedOrder, CreatedSize, CreatedState, OrderStatus, Side};
    use serde_json::Value;
    let zero = BigDec::zero();
    let amount = |k: &str| o.get(k).and_then(|v| crate::v2::json_to_d(v).ok().flatten()).filter(|d| *d >= zero);
    if o.get("symbol")?.as_str()? != symbol { return None; }
    let id = match o.get("orderId")? {
        Value::Number(n) if n.is_u64() || n.is_i64() => n.to_string(),
        Value::String(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') => s.clone(),
        _ => return None,
    };
    let created_at = DateTime::from_timestamp_millis(o.get("time")?.as_i64().filter(|t| *t > 0)?)?;
    let side = match o.get("side")?.as_str()? { "BUY" => Side::Buy, "SELL" => Side::Sell, _ => return None };
    let (filled_base, filled_quote, price, orig) = (amount("executedQty")?, amount("cummulativeQuoteQty")?, amount("price")?, amount("origQty")?);
    let orig_quote = match o.get("origQuoteOrderQty") { None | Some(Value::Null) if shape.quote_optional => zero.clone(), _ => amount("origQuoteOrderQty")? };
    let kind = match o.get("type")?.as_str()? { "MARKET" => CreatedKind::Market, "LIMIT" if price.is_positive() => CreatedKind::Limit { price }, _ => return None };
    let size = if kind == CreatedKind::Market && orig_quote.is_positive() { CreatedSize::Quote(orig_quote) }
               else if orig.is_positive() { CreatedSize::Base(orig) } else { return None };
    let filled = filled_base.is_positive();
    let status = o.get("status")?.as_str()?;
    let state = match shape.statuses.iter().find(|(s, _)| *s == status)?.1 {
        OrderStatus::Open => CreatedState::of(true, filled),
        OrderStatus::Closed if filled => CreatedState::Filled,
        OrderStatus::Cancelled | OrderStatus::Failed => CreatedState::of(false, filled),
        _ => return None,
    };
    Some(CreatedOrder { external_id: format!("{symbol}-{id}"), symbol: symbol.into(), created_at, side, kind, size, state, filled_base, filled_quote: Some(filled_quote) })
}

/// A28-3d-1: one doc-built history request's answer, a transport failure retryable.
pub(crate) async fn history_response<T: Transport>(transport: &T, r: &HttpRequest) -> Result<http::HttpResponse, super::HistoryError> {
    transport.send_limited(r, http::MAX_BODY).await.map_err(|e| match e {
        TransportError::Permanent(m) | TransportError::NotSent(m) | TransportError::MaybeSent(m) => super::HistoryError::Retry(transport.redact_diagnostic(&m)),
    })
}

/// A28-3d-1: a doc-built history answer's body, decoded; a failure is the key's refusal on HTTP 401/403 or a body `code` in
/// `codes` (the venue's documented key, signature and permission codes), else retryable.
pub(crate) fn history_body<T: Transport>(transport: &T, resp: http::HttpResponse, codes: &[&str], unreadable: &str) -> Result<serde_json::Value, super::HistoryError> {
    history_body_by(transport, resp, "code", codes, unreadable)
}

/// `history_body`, the refusal read from the body's `key` (A28-3d-2: Bitvavo's `errorCode`, Gemini's `reason`).
pub(crate) fn history_body_by<T: Transport>(transport: &T, resp: http::HttpResponse, key: &str, codes: &[&str], unreadable: &str) -> Result<serde_json::Value, super::HistoryError> {
    use super::HistoryError::{Refused, Retry};
    // Branch r1.1: a documented refusal code is the key's whatever the HTTP status (an error body may come with a 200).
    let coded = body_code(&resp.body, key).is_some_and(|c| codes.contains(&c.as_str()));
    if !(200..300).contains(&resp.status) || coded {
        let message = transport.redact_diagnostic(&format!("HTTP {}: {}", resp.status, error_message(&resp.body)));
        return Err(if coded || matches!(resp.status, 401 | 403) { Refused(message) } else { Retry(message) });
    }
    http::decode_json(&resp.body).map_err(|_| Retry(unreadable.into()))
}

/// A28-3d-1 G3: an order listed twice is kept once when both rows read the same, else dropped as unreadable (`twice`
/// remembers it, so a third row can't bring it back).
pub(crate) fn push_once(out: &mut super::Created, twice: &mut Vec<String>, o: super::CreatedOrder) {
    if twice.contains(&o.external_id) { return; }
    match out.orders.iter().position(|x| x.external_id == o.external_id) {
        Some(i) if out.orders[i] == o => {}
        Some(i) => { out.orders.remove(i); twice.push(o.external_id); out.complete = false; }
        None => out.orders.push(o),
    }
}

/// A28-3d-1 G2/G3: a doc-built list's rows, each read strictly by the venue's reader (`created_order_shaped` on a
/// Binance-shaped venue); an unreadable row leaves the read incomplete. Every readable row is kept here, in the window or
/// not, so one id listed twice is compared whole (branch r1.2); `in_window` drops the rest once every answer is read.
pub(crate) fn read_rows(out: &mut super::Created, twice: &mut Vec<String>, rows: &[serde_json::Value], read: impl Fn(&serde_json::Value) -> Option<super::CreatedOrder>) {
    for raw in rows {
        match read(raw) {
            Some(o) => push_once(out, twice, o),
            None => out.complete = false,
        }
    }
}

/// A28-3d-1 (branch r2.1): whether an order created from `from` to `to` is read yet; a failure before one is the read's.
pub(crate) fn any_in(out: &super::Created, from: DateTime<Utc>, to: DateTime<Utc>) -> bool {
    out.orders.iter().any(|o| o.created_at >= from && o.created_at <= to)
}

/// A28-3d-1 G3: the read's orders created from `from` to `to`.
pub(crate) fn in_window(mut out: super::Created, from: DateTime<Utc>, to: DateTime<Utc>) -> super::Created {
    out.orders.retain(|o| o.created_at >= from && o.created_at <= to);
    out
}

/// A28-3d-1: an allOrders read per symbol (MEXC, Bitrue: one bare array of every state, `request` builds the signed GET),
/// as `BinanceVenue::orders_created` reads Binance's: a full page is a cap; a failure before any order was read is the
/// read's, a later one leaves it incomplete.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn all_orders_created<T: Transport>(transport: &T, symbols: &[String], from: DateTime<Utc>, to: DateTime<Utc>, deadline: tokio::time::Instant,
                                                    shape: &Shape, codes: &[&str], unreadable: &str, request: impl Fn(&str) -> HttpRequest)
                                                    -> Result<super::Created, super::HistoryError> {
    let mut out = super::Created { orders: vec![], complete: true };
    let mut twice = vec![];
    for symbol in symbols {
        let read = async { history_body(transport, history_response(transport, &request(symbol)).await?, codes, unreadable) };
        let page = match super::by_deadline(deadline, read).await.and_then(|b| match b { serde_json::Value::Array(rows) => Ok(rows), _ => Err(super::HistoryError::Retry(unreadable.into())) }) {
            Ok(rows) => rows,
            Err(e) if !any_in(&out, from, to) => return Err(e),
            Err(_) => { out.complete = false; continue; }
        };
        if page.len() >= PAGE { out.complete = false; }
        read_rows(&mut out, &mut twice, &page, |r| created_order_shaped(symbol, r, shape));
    }
    Ok(in_window(out, from, to))
}

/// Clients::Binance#candlestick_data's path.
pub const KLINES: &str = "/api/v3/klines";
/// Exchanges::Binance#get_candles' interval for each timeframe: Binance has one for every one.
pub fn kline_interval(timeframe: Timeframe) -> &'static str {
    match timeframe {
        Timeframe::Minute => "1m", Timeframe::FiveMinutes => "5m", Timeframe::FifteenMinutes => "15m", Timeframe::ThirtyMinutes => "30m",
        Timeframe::Hour => "1h", Timeframe::FourHours => "4h", Timeframe::Day => "1d", Timeframe::ThreeDays => "3d", Timeframe::Week => "1w",
        Timeframe::Month => "1M",
    }
}

// E1: D-RULE-CLIENT-ID and D-RULE-WALLET-SPOT. 2.x sends no client id or walletType.
impl<T: Transport> BinanceVenue<T> {
    async fn send_withdrawal(
        &self,
        r: &crate::engine::withdrawal::Request,
    ) -> crate::engine::withdrawal::SendResult {
        use super::withdrawal as w;
        let w::Destination::Binance {
            coin,
            address,
            network,
            tag,
        } = &r.destination
        else {
            return w::capital_not_sent();
        };
        let Some(not_after) = w::capital_deadline(r) else {
            return w::capital_not_sent();
        };
        if self.rules.exchange_type != BINANCE
            || r.wallet_type != Some(0)
            || coin != &r.coin
            || [coin, address, network, &r.client_id]
                .iter()
                .any(|s| crate::v2::blank(s))
            || !BigDec::parse(&r.amount).is_ok_and(|a| a.is_positive())
        {
            return w::capital_not_sent();
        }
        let mut fields = vec![
            ("coin", coin.clone()),
            ("address", address.clone()),
            ("network", network.clone()),
            ("amount", r.amount.clone()),
            ("withdrawOrderId", r.client_id.clone()),
            ("walletType", "0".into()),
            ("recvWindow", w::RECV_WINDOW.into()),
        ];
        fields.extend(tag.clone().map(|tag| ("addressTag", tag)));
        let request = HttpRequest {
            not_after: Some(not_after),
            ..self.signed_now("POST", "/sapi/v1/capital/withdraw/apply", fields)
        };
        w::capital_send(&self.transport, &request, "Binance").await
    }

    /// §3 / r2-9: a filtered, complete read can find one exact id, never prove absence.
    /// Refuse at S + 7d, where S = creation - 60s; the inclusive end is at most S + 7d - 1ms.
    async fn lookup_withdrawal(
        &self,
        r: &crate::engine::withdrawal::Request,
    ) -> crate::engine::withdrawal::LookupResult {
        use super::withdrawal as w;
        use crate::engine::withdrawal::LookupResult;
        let w::Destination::Binance {
            coin,
            address,
            network,
            ..
        } = &r.destination
        else {
            return w::capital_unknown();
        };
        if self.rules.exchange_type != BINANCE
            || r.wallet_type != Some(0)
            || coin != &r.coin
            || [coin, address, network, &r.client_id]
                .iter()
                .any(|s| crate::v2::blank(s))
        {
            return w::capital_unknown();
        }
        let Ok(at) = crate::codec::parse_time(&r.created_at) else {
            return w::capital_unknown();
        };
        let start = at.timestamp_millis() - 60_000;
        let now = self.transport.now().timestamp_millis();
        let window_end = start + 7 * 86_400_000 - 1;
        if now < start || now > window_end {
            return w::capital_unknown();
        }
        let request = self.signed_now(
            "GET",
            "/sapi/v1/capital/withdraw/history",
            vec![
                ("withdrawOrderId", r.client_id.clone()),
                ("startTime", start.to_string()),
                ("endTime", now.min(window_end).to_string()),
                ("recvWindow", w::RECV_WINDOW.into()),
            ],
        );
        let Ok(response) = self.transport.send_limited(&request, 8 * 1024 * 1024).await else {
            return w::capital_unknown();
        };
        if !(200..300).contains(&response.status) {
            return w::capital_unknown();
        }
        let Ok(body) = http::decode_json(&response.body) else {
            return w::capital_unknown();
        };
        let Some(rows) = body.as_array().filter(|rows| rows.len() < 1000) else {
            return w::capital_unknown();
        };
        let mut found = None;
        for row in rows {
            match w::capital_match(row, r, w::Kind::Binance) {
                Ok(Some(matched)) if found.is_none() => found = Some(matched),
                Ok(None) => {}
                _ => return w::capital_unknown(),
            }
        }
        match found {
            Some((id, status)) => LookupResult::Found { id, status },
            None => LookupResult::NotFound,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_binance_s_documented_example() {
        // Binance's own documented example (SIGNED endpoint security, HMAC): this secret over this query.
        let secret = "NhqPtmdSJYdKjVHjA7PZj4Mge3R5YNiP1e3UZjInClVN65XAbvqqM6A7H5fATj0j";
        let query = "symbol=LTCBTC&side=BUY&type=LIMIT&timeInForce=GTC&quantity=1&price=0.1&recvWindow=5000&timestamp=1499827319559";
        assert_eq!(sign(secret, query), "c8db56825ae71d6d79447849e617115f4a920fa2acdcab2b053c4b2838bd6b71");
        assert_eq!(build_query(&[("timestamp", "1".into()), ("omitZeroBalances", "true".into()), ("recvWindow", "60000".into())]),
                   "omitZeroBalances=true&recvWindow=60000&timestamp=1");
        assert_eq!(build_query(&[("a", "B C/~é".into())]), "a=B+C%2F~%C3%A9");
    }

    #[test]
    fn the_timestamp_is_v2s_float_milliseconds() {
        let at: DateTime<Utc> = "2026-09-20T02:30:00.750000Z".parse().unwrap();
        assert_eq!(timestamp_ms(at), 1_789_871_400_750);
    }

    #[test]
    fn the_proxy_is_resolved_as_exchange_proxy_does() {
        use crate::venue::http::proxy_for;
        let env = |k: &str| (k == "PROXY_BINANCE").then(|| "http://proxy:8080".to_string());
        assert_eq!(proxy_for("binance", None, &env).as_deref(), Some("http://proxy:8080"));
        assert_eq!(proxy_for("binance", Some("http://app:1".into()), &env).as_deref(), Some("http://app:1"), "AppConfig wins");
        assert_eq!(proxy_for("binance", Some("  ".into()), &env).as_deref(), Some("http://proxy:8080"), "a blank AppConfig is none");
        assert_eq!(proxy_for("binance_us", None, &env), None);
        let us = |k: &str| (k == "PROXY_BINANCE_US").then(|| "http://us:1".to_string());
        assert_eq!(proxy_for("binance_us", None, &us).as_deref(), Some("http://us:1"));
        assert_eq!(proxy_for("binance", None, &|_| Some(String::new())), None);
    }

    #[test]
    fn a_failure_reads_the_venues_msg() {
        assert_eq!(error_message(r#"{"code":-2015,"msg":"Invalid API-key, IP, or permissions for action."}"#), "Invalid API-key, IP, or permissions for action.");
        assert_eq!(error_message("<html>bad gateway</html>"), "<html>bad gateway</html>");
        assert_eq!(error_message(r#"{"code":-1}"#), r#"{"code":-1}"#);
        assert!(condemns("Invalid API-key, IP, or permissions for action.") && !condemns("Timestamp for this request is outside of the recvWindow."));
    }
}

#[cfg(test)]
mod gate_tests {
    use super::*;
    use crate::venue::gate::Gate;
    use crate::venue::http::{HttpResponse, ScriptedTransport};
    use std::sync::Arc;

    /// A scripted wire behind a gate of its own, on a clock that moves with tokio's (paused) time.
    struct Gated { inner: ScriptedTransport, gate: Arc<Gate>, from: DateTime<Utc>, started: tokio::time::Instant }
    impl Transport for Gated {
        fn now(&self) -> DateTime<Utc> { self.from + chrono::Duration::from_std(self.started.elapsed()).unwrap() }
        fn gate(&self, _base: &str) -> Option<Arc<Gate>> { Some(self.gate.clone()) }
        async fn send(&self, r: &HttpRequest) -> Result<HttpResponse, TransportError> { self.inner.send(r).await }
    }

    /// Second 10 of a minute.
    fn t0() -> DateTime<Utc> { DateTime::from_timestamp(1_800_000_010, 0).unwrap() }
    /// A venue whose IP has used `used` of this minute's `/api` weight, and its wire.
    fn venue(used: Option<u32>) -> (BinanceVenue<Gated>, ScriptedTransport) {
        let (inner, gate) = (ScriptedTransport::default(), Arc::new(Gate::new()));
        if let Some(used) = used { gate.observe("/api/v3/ping", 200, Some(used), None, t0()); }
        for key in ["GET /api/v3/account", "POST /api/v3/order", "DELETE /api/v3/order"] { inner.reply(key, 200, serde_json::json!({ "balances": [] })); }
        (BinanceVenue::new(Gated { inner: inner.clone(), gate, from: t0(), started: tokio::time::Instant::now() }, URL, "secret"), inner)
    }
    fn params() -> Vec<(&'static str, String)> { vec![("recvWindow", READ_RECV_WINDOW.to_string()), ("omitZeroBalances", "true".to_string())] }
    fn stamp(r: &HttpRequest) -> i64 { r.query.iter().find(|(k, _)| *k == "timestamp").unwrap().1.parse().unwrap() }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn an_import_below_the_mark_goes_as_it_was_signed() {
        for used in [None, Some(3599)] {
            let (v, wire) = venue(used);
            let v = v.background();
            v.signed_get("/api/v3/account", params(), t0(), 1 << 20).await.unwrap();
            assert_eq!(wire.requests(), [v.signed("GET", "/api/v3/account", params(), t0())], "{used:?}");
        }
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn an_import_that_waited_is_signed_again_at_the_moment_it_goes() {
        let (v, wire) = venue(Some(3600));
        let v = v.background();
        v.signed_get("/api/v3/account", params(), t0(), 1 << 20).await.unwrap();
        let [sent] = &wire.requests()[..] else { panic!("one request") };
        // The next minute starts 50 s on; the read goes a second into it, within its 20 s spread.
        let waited = stamp(sent) - timestamp_ms(t0());
        assert!((51_000..=71_000).contains(&waited), "{waited}");
        let unsigned: Vec<_> = sent.query.iter().filter(|(k, _)| *k != "signature").cloned().collect();
        assert_eq!(sent.query.iter().find(|(k, _)| *k == "signature").unwrap().1, sign("secret", &build_query(&unsigned)), "the signature covers the new timestamp");
        assert_eq!(unsigned.len(), 3, "and nothing else changed: {unsigned:?}");
        // A ban is not waited out inside a run: refused unsent, and the venue says it was the rate limit.
        let (v, wire) = venue(None);
        let v = v.background();
        v.transport.gate.observe("/api/v3/myTrades", 418, None, Some(7200), t0());
        let refused = v.signed_get("/api/v3/account", params(), t0(), 1 << 20).await.unwrap_err();
        assert!(v.rate_limited() && refused.starts_with(crate::venue::gate::REFUSED) && wire.requests().is_empty(), "{refused}");
    }

    /// The minute is spent, and Binance has even answered a 429: an order, a cancel and an engine read still go to the
    /// transport at once, as they were signed. (The real transport refuses them unsent while the 429's quiet period
    /// lasts; nothing here holds them.)
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn an_order_a_cancel_and_the_engines_reads_are_never_held() {
        let (v, wire) = venue(Some(6000));
        v.transport.gate.observe("/api/v3/myTrades", 429, None, Some(30), t0());
        let order = HttpRequest { not_after: Some(t0() + chrono::Duration::seconds(50)), ..v.signed("POST", "/api/v3/order", vec![("symbol", "BTCUSDT".to_string())], t0()) };
        v.call(&order, true).await.unwrap();
        v.call(&v.signed("DELETE", "/api/v3/order", vec![("symbol", "BTCUSDT".to_string())], t0()), false).await.unwrap();
        v.signed_get("/api/v3/account", params(), t0(), 1 << 20).await.unwrap();
        // An import's venue holds only its reads.
        let b = venue(Some(6000));
        let (b, bwire) = (b.0.background(), b.1);
        b.call(&order, true).await.unwrap();
        for sent in wire.requests().iter().chain(&bwire.requests()) { assert_eq!(stamp(sent), timestamp_ms(t0()), "{} {}", sent.method, sent.path); }
        assert_eq!((wire.requests().len(), bwire.requests()), (3, vec![order]));
    }

    /// The minute an import waited for is already spent by the others when it wakes: it waits again, inside its 5 minutes.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_wait_is_asked_again_when_it_ends() {
        let (v, wire) = venue(Some(3600));
        let v = v.background();
        let gate = v.transport.gate.clone();
        let others = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(50)).await;
            gate.observe("/api/v3/ping", 200, Some(4000), None, t0() + chrono::Duration::seconds(50));
        });
        v.signed_get("/api/v3/account", params(), t0(), 1 << 20).await.unwrap();
        others.await.unwrap();
        assert!(stamp(&wire.requests()[0]) - timestamp_ms(t0()) >= 111_000, "the second minute, not the first");
    }
}
