//! Exchanges::Kraken + Clients::Kraken for buys, one leg per basket member, over a Transport (spec E1). 2.x is the oracle; each
//! method names the 2.x method it ports. The engine's FakeVenue reads the same raw bodies with the parsers below.
//!
//! Where the code lives (spec E §1, settled by E1's dependency test): a module of this crate on the shared transport. Linking
//! the 2.x client's Rust core crate turns on serde_json/arbitrary_precision crate-wide, which changes how parity JSON is held
//! (tests/sync_vectors.rs: three tests fail with it on), so its reviewed logic is ported here instead.
//!
//! Signing (`private_headers`) happens inside the transport at send time (ReqwestTransport with `Auth::Kraken`), so the nonce
//! is minted when the request leaves. The adapter builds the request without it: what ScriptedTransport records is what the recording
//! harness records (AddOrder params minus nonce).
use super::http::{self, DecodeError, HttpRequest, Transport, TransportError};
use super::{NewOrder, OrderKind, OrderState, OrderStatus, PriceSide, Venue, VenueError};
use crate::engine::candles::{self, Candle, Timeframe};
use crate::engine::model::Ticker;
use crate::engine::venue_rules::{VenueRules, KRAKEN};
use crate::v2::BigDec;
use base64::Engine;
use chrono::{DateTime, SecondsFormat, Utc};
use hmac::{Hmac, Mac};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256, Sha512};

/// Clients::Kraken::URL.
pub const URL: &str = "https://api.kraken.com";
pub const UNREADABLE: &str = "Kraken: unreadable response";
/// KRAKEN's throttle text (engine::venue_rules), named on a read answered with HTTP 429/418 so VenueRules::is_throttle sees it.
const HTTP_THROTTLE: &str = "EAPI:Rate limit exceeded";
/// Clients::Kraken#closed_orders_from_trades's `max_pages`.
const TRADES_MAX_PAGES: u32 = 20;
/// Exchanges::Kraken::TRADES_RECOVERY_REACH: max_pages × Kraken's 50-trade page.
const TRADES_RECOVERY_REACH: u64 = 20 * 50;
/// Why a lookup by client order id never ends in "absent" (spec E §2.6): Kraken's `cl_ord_id` filter, `count` and echo on
/// Open/ClosedOrders are not confirmed by a recorded live answer. Until they are, the intent stays and the operator settles it
/// with `deltabadger resolve-placement`.
pub const ABSENCE_UNPROVEN: &str = "Kraken: no order with this client order id was found, and the lookup is not confirmed live, so absence is not proven";

pub(crate) const ASSET_MAP: [(&str, &str); 10] = [("ZUSD", "USD"), ("ZEUR", "EUR"), ("ZGBP", "GBP"), ("ZJPY", "JPY"), ("ZCHF", "CHF"),
    ("ZCAD", "CAD"), ("ZAUD", "AUD"), ("XXBT", "XBT"), ("XETH", "ETH"), ("XXDG", "XDG")];

// ---- signing: Clients::Kraken#private_headers / #nonce, byte for byte (tests/fixtures/kraken_signing.json)

/// URI.encode_www_form: keep A-Z a-z 0-9 * - . _, space → +, everything else %XX (uppercase).
pub fn www_form(pairs: &[(String, String)]) -> String {
    let enc = |s: &str| s.bytes().map(|b| match b {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => (b as char).to_string(),
        b' ' => "+".into(),
        _ => format!("%{b:02X}"),
    }).collect::<String>();
    pairs.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect::<Vec<_>>().join("&")
}

/// Base64.decode64 = String#unpack1("m"): the lenient branch of 2.x's interpreter (pack.c) (bytes outside the alphabet are skipped; '=' in the
/// third or fourth slot ends the input).
fn v2_decode64(input: &[u8]) -> Vec<u8> {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let table = |c: u8| T.iter().position(|&x| x == c).map_or(-1, |p| p as i32);
    let n = input.len();
    let at = |i: usize| if i < n { input[i] } else { 0 };
    let mut out = Vec::with_capacity(n * 3 / 4 + 3);
    let (mut s, mut a, mut b, mut c) = (0usize, -1i32, -1i32, 0i32);
    // Each slot skips bytes outside the alphabet; the third and fourth also stop at '='.
    let next = |s: &mut usize, stop_at_pad: bool| -> i32 {
        loop {
            let v = table(at(*s));
            if v != -1 || *s >= n || (stop_at_pad && at(*s) == b'=') { return v; }
            *s += 1;
        }
    };
    while s < n {
        b = -1;
        c = -1;
        a = next(&mut s, false);
        if s >= n { break; }
        s += 1;
        b = next(&mut s, false);
        if s >= n { break; }
        s += 1;
        c = next(&mut s, true);
        if at(s) == b'=' || s >= n { break; }
        s += 1;
        let d = next(&mut s, true);
        if at(s) == b'=' || s >= n { break; }
        s += 1;
        out.extend_from_slice(&[((a << 2) | (b >> 4)) as u8, ((b << 4) | (c >> 2)) as u8, ((c << 6) | d) as u8]);
        a = -1;
    }
    if a != -1 && b != -1 {
        out.push(((a << 2) | (b >> 4)) as u8);
        if c != -1 { out.push(((b << 4) | (c >> 2)) as u8); }
    }
    out
}

pub fn public_headers() -> Vec<(String, String)> {
    vec![("Accept".into(), "application/json".into()), ("Content-Type".into(), "application/json".into()), ("User-Agent".into(), "Honeymaker Ruby".into())]
}

/// The headers for a private POST whose form body is `body` (nonce first): API-Sign = base64(HMAC-SHA512(decode64(secret),
/// path + SHA256(nonce + body))). With no key or no secret the gem sends its public headers (Kraken refuses the call).
pub fn private_headers(path: &str, body: &str, key: &str, secret: &str) -> Vec<(String, String)> {
    if key.is_empty() || secret.is_empty() { return public_headers(); }
    let nonce = body.split('&').find_map(|kv| kv.strip_prefix("nonce=")).unwrap_or("");
    let mut message = path.as_bytes().to_vec();
    message.extend_from_slice(&Sha256::digest(format!("{nonce}{body}").as_bytes()));
    let Ok(mut mac) = Hmac::<Sha512>::new_from_slice(&v2_decode64(secret.as_bytes())) else { return public_headers() };
    mac.update(&message);
    vec![("API-Key".into(), key.into()), ("API-Sign".into(), base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes())),
         ("Accept".into(), "application/json".into()), ("Content-Type".into(), "application/x-www-form-urlencoded".into()),
         ("User-Agent".into(), "Honeymaker Ruby".into())]
}

/// Clients::Kraken#nonce: microseconds, max(now, last + 1), per API key, process-wide. One engine process owns an
/// install (the whole-install lock) and 2.x is stopped meanwhile, so no other writer shares the key's sequence.
pub fn next_nonce(key: &str) -> u64 {
    static LAST: std::sync::Mutex<Option<std::collections::HashMap<[u8; 32], u64>>> = std::sync::Mutex::new(None);
    let id: [u8; 32] = Sha256::digest(key.as_bytes()).into();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_micros() as u64);
    let mut g = LAST.lock().unwrap_or_else(|p| p.into_inner());
    let last = g.get_or_insert_with(Default::default).entry(id).or_insert(0);
    *last = now.max(*last + 1);
    *last
}

/// The wire form of a private call: `nonce` first, then the body's fields in order (the gem's hash order).
pub(crate) fn private_form(r: &HttpRequest, key: &str) -> String {
    let mut pairs = vec![("nonce".to_string(), next_nonce(key).to_string())];
    pairs.extend(r.body.as_ref().and_then(Value::as_object).into_iter().flatten()
        .map(|(k, v)| (k.clone(), v.as_str().map_or_else(|| v.to_string(), str::to_string))));
    www_form(&pairs)
}

// ---- parsing: Exchanges::Kraken#parse_order_data and friends

/// A Kraken decimal: absent or null is None (2.x's nil). Anything present must be a finite decimal within BigDec's bounds,
/// or the whole answer is unreadable — never a zero price, fill or balance. DIVERGES from 2.x on purpose (v2::json_to_d):
/// 2.x's `.to_d` reads "garbage" as 0 and "NaN" as NaN.
fn dec(v: &Value) -> Result<Option<BigDec>, VenueError> { crate::v2::json_to_d(v).map_err(|_| unreadable()) }
pub(crate) fn unreadable() -> VenueError { VenueError::Ambiguous(UNREADABLE.into()) }
/// `#to_s` of a JSON scalar, as 2.x interpolates an `error` entry.
fn v2_to_s(v: &Value) -> String { v.as_str().map_or_else(|| v.to_string(), str::to_string) }

/// `Ok(())` for a clean body; `Rejected` for a non-empty `error`; `Ambiguous` when `error` is missing or not an array, or a
/// success body has no `result` (unreadable).
pub(crate) fn check(body: &Value) -> Result<(), VenueError> {
    let Some(e) = body["error"].as_array() else { return Err(unreadable()) };
    if !e.is_empty() { return Err(VenueError::Rejected(e.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())); }
    if body.get("result").is_none() { return Err(unreadable()); }
    Ok(())
}

/// `parse_order_data` raises on an unknown status or order type; here that is an error, never a guess.
pub fn parse_order(txid: &str, o: &Value) -> Result<OrderState, VenueError> {
    let status = match o["status"].as_str() {
        Some("open") => OrderStatus::Open, Some("closed") => OrderStatus::Closed,
        Some("canceled") | Some("expired") => OrderStatus::Cancelled, Some("pending") => OrderStatus::Unknown,
        other => return Err(VenueError::Ambiguous(format!("Unknown Kraken order status: {}", other.unwrap_or("")))),
    };
    if !matches!(o["descr"]["ordertype"].as_str(), Some("market") | Some("limit")) {
        return Err(VenueError::Ambiguous(format!("Unknown Kraken order type: {}", o["descr"]["ordertype"].as_str().unwrap_or(""))));
    }
    let viqc = o["oflags"].as_str().is_some_and(|f| f.split(',').any(|x| x == "viqc"));
    let limit = o["descr"]["ordertype"] == "limit";
    // Kraken's parse_venue_number requires every order number; absent fills never mean zero.
    let required = |value: &Value| dec(value)?.ok_or_else(unreadable);
    let vol = Some(required(&o["vol"])?);
    let mut price = required(&o["price"])?;
    if price.is_zero() && limit { price = required(&o["descr"]["price"])?; }
    Ok(OrderState { own_id: Some(txid.into()), client_id: super::reference(&o["cl_ord_id"]), zero_fill_at: None,
        asset_class: None,
        txid: txid.into(),
        status,
        price: (!price.is_zero()).then_some(price), amount: if viqc { None } else { vol.clone() }, quote_amount: if viqc { vol } else { None },
        amount_exec: required(&o["vol_exec"])?, quote_amount_exec: Some(required(&o["cost"])?), limit,
        sell: o["descr"]["type"] == "sell",
        pair: o["descr"]["pair"].as_str().map(str::to_string),
    })
}

/// A28-3d-4: the order lists the history read asks, ClosedOrders' page cap, and the errors that refuse the key
/// (docs.kraken.com/exchange/guides/general/errors). Everything else, "EAPI:Invalid nonce" included, is retried.
pub const OPEN_ORDERS: &str = "/0/private/OpenOrders";
pub const CLOSED_ORDERS: &str = "/0/private/ClosedOrders";
pub const HISTORY_PAGES: usize = 5;
pub const HISTORY_REFUSED: [&str; 3] = [
    // "The `API-Key` header is missing, malformed, or refers to a key that has been deleted or revoked."
    "EAPI:Invalid key",
    // "The `API-Sign` header does not match the expected HMAC-SHA512 signature."
    "EAPI:Invalid signature",
    // "The API key exists and authenticated correctly, but does not have the permission required for this endpoint."
    "EGeneral:Permission denied",
];

/// A28-3d-4 (D-HISTORY-DOC-BUILT): one Open/ClosedOrders row read strictly in `parse_order`'s fields (2.x's QueryOrders
/// shape, its status and type maps): `txid` non-empty (the id `add_order` stores); `descr.pair` one of `symbols` exactly (the
/// altname 2.x stores as `tickers.ticker`); `opentm` the creation time; `descr.type` buy/sell; `descr.ordertype` limit
/// (`descr.price` > 0) or market; `vol` > 0, in the quote with `viqc` in `oflags`, else the base; `vol_exec` and `cost` (the
/// filled quote) not negative. Status: open open, closed (something filled) filled, canceled / expired ended; pending
/// (Unknown in 2.x's map) and anything else None.
pub fn created_order(symbols: &[String], txid: &str, o: &Value) -> Option<super::CreatedOrder> {
    use super::{CreatedKind, CreatedOrder, CreatedSize, CreatedState, Side};
    if txid.is_empty() { return None; }
    let pair = o["descr"]["pair"].as_str().filter(|p| symbols.iter().any(|s| s == p))?;
    // Branch r1.1: `oflags` decides the size's denomination (viqc): a missing or non-string one is unreadable, never base.
    o["oflags"].as_str()?;
    let s = parse_order(txid, o).ok()?;
    let side = match o["descr"]["type"].as_str()? { "buy" => Side::Buy, "sell" => Side::Sell, _ => return None };
    let kind = if s.limit { CreatedKind::Limit { price: dec(&o["descr"]["price"]).ok().flatten().filter(BigDec::is_positive)? } } else { CreatedKind::Market };
    let size = match (s.amount, s.quote_amount) {
        (Some(b), None) if b.is_positive() => CreatedSize::Base(b),
        (None, Some(q)) if q.is_positive() => CreatedSize::Quote(q),
        _ => return None,
    };
    let zero = BigDec::zero();
    let filled_quote = s.quote_amount_exec.filter(|q| *q >= zero)?;
    if s.amount_exec < zero { return None; }
    let filled = s.amount_exec.is_positive();
    let state = match s.status {
        OrderStatus::Open => CreatedState::of(true, filled),
        OrderStatus::Closed if filled => CreatedState::Filled,
        OrderStatus::Cancelled => CreatedState::of(false, filled),
        _ => return None,
    };
    Some(CreatedOrder { external_id: txid.into(), symbol: pair.into(), created_at: opentm(&o["opentm"])?, side, kind, size, state, filled_base: s.amount_exec,
                        filled_quote: Some(filled_quote) })
}

/// `opentm`: Unix seconds as a JSON number to the microsecond (what A28-2's facts store); a finer one (branch r1.2: it would
/// round into the window or onto another order's time) and anything else None.
// ponytail: digits are checked after JSON decoding has made the number an f64, so a raw time within ~0.2 µs of a whole
// microsecond passes as that microsecond. Harmless here: Kraken is report only (no booking compares times), orders are
// deduplicated by txid, and the window is already the obligation's ± AROUND margin. Read the raw token if Kraken is ever booked.
fn opentm(v: &Value) -> Option<DateTime<Utc>> {
    let Value::Number(n) = v else { return None };
    let text = n.to_string();
    let (secs, frac) = text.split_once('.').unwrap_or((&text, ""));
    if secs.is_empty() || !secs.bytes().all(|b| b.is_ascii_digit()) || !frac.bytes().all(|b| b.is_ascii_digit()) || frac.bytes().skip(6).any(|b| b != b'0') { return None; }
    let micros: u32 = format!("{:0<6}", &frac[..frac.len().min(6)]).parse().ok()?;
    DateTime::from_timestamp(secs.parse().ok().filter(|s: &i64| *s > 0)?, micros * 1_000)
}

/// Exchanges::Kraken#get_ask_price / #get_bid_price / #get_last_price over a checked Ticker body: the first result entry's
/// `a[0]` / `b[0]` / `c[0]`. A
/// zero book raises "Wrong … price", naming the pair.
pub(crate) fn ticker_price(body: &Value, ticker: &Ticker, side: PriceSide) -> Result<BigDec, VenueError> {
    let Some((_, t)) = body["result"].as_object().and_then(|m| m.iter().next()) else {
        return Err(VenueError::Rejected(vec![format!("Failed to get Kraken {} ticker information", ticker.ticker)]));
    };
    let (key, label) = match side { PriceSide::Ask => ("a", "ask"), PriceSide::Bid => ("b", "bid"), PriceSide::Last => ("c", "last") };
    let p = dec(&t[key][0])?.unwrap_or_else(BigDec::zero);
    if p.is_zero() { return Err(VenueError::Rejected(vec![format!("Wrong {label} price for {}: {}", ticker.ticker, p.to_s_f())])); }
    Ok(p)
}

/// One Ticker entry's last price as Exchanges::Kraken#get_tickers_prices reads it: `parse_venue_number(dig_or_raise(data,
/// 'c')[0])`. A missing or null `c` raises (unreadable); a `c[0]` that is no finite decimal (null, `[]`, "x", "Infinity")
/// is 2.x's rescued ArgumentError: None, the pair omitted.
pub(crate) fn last_price(data: &Value) -> Result<Option<BigDec>, VenueError> {
    let first = match super::dig_or_raise(data, "c")? {
        Value::Array(c) => c.first().cloned().unwrap_or(Value::Null),
        // String#[0]: its first character.
        Value::String(c) => Value::String(c.chars().take(1).collect()),
        // Hash#[0]: no such key.
        Value::Object(_) => Value::Null,
        _ => return Err(unreadable()),
    };
    // BigDecimal(value.to_s): the gem's JSON hands a number over as an Integer (exact) or a Float, whose to_s → BigDecimal
    // keeps Float#to_d's digits (recorded: 1.2345678901234567 reads 1.234567890123457).
    Ok(match &first { Value::String(_) | Value::Number(_) => crate::v2::json_to_d(&first).ok().flatten(), _ => None })
}

/// Clients::Kraken#get_ticker_information's path: the whole market with no pair, one pair with one.
pub const TICKER: &str = "/0/public/Ticker";
/// Clients::Kraken#get_ohlc_data's path.
pub const OHLC: &str = "/0/public/OHLC";
/// Exchanges::Kraken#get_candles' OHLC interval (minutes) for each timeframe. 3 days, 1 week and 1 month have none that
/// follows TradingView's start, so they are read daily and built (`builds`).
pub const OHLC_INTERVALS: [(Timeframe, &str); 10] = [(Timeframe::Minute, "1"), (Timeframe::FiveMinutes, "5"), (Timeframe::FifteenMinutes, "15"),
    (Timeframe::ThirtyMinutes, "30"), (Timeframe::Hour, "60"), (Timeframe::FourHours, "240"), (Timeframe::Day, "1440"),
    (Timeframe::ThreeDays, "1440"), (Timeframe::Week, "1440"), (Timeframe::Month, "1440")];
/// The timeframes 2.x builds from daily candles (CandleBuilder).
pub fn builds(timeframe: Timeframe) -> bool { matches!(timeframe, Timeframe::ThreeDays | Timeframe::Week | Timeframe::Month) }
pub fn ohlc_interval(timeframe: Timeframe) -> &'static str {
    OHLC_INTERVALS.iter().find(|(t, _)| *t == timeframe).map(|(_, i)| *i).expect("every timeframe has an interval")
}
/// Clients::Kraken#get_ohlc_data: one public OHLC read of `pair` at `interval` since `since` (seconds). Kraken answers
/// with at most its 720 most recent candles whatever `since` says; nothing pages.
pub fn ohlc_request(base: &str, pair: &str, interval: &str, since: i64) -> HttpRequest {
    let mut query = vec![("interval", interval.into()), ("pair", pair.into()), ("since", since.to_string())];
    query.extend(asset_class(pair));
    HttpRequest { method: "GET", base: base.into(), path: OHLC.into(), body: None, not_after: None, query }
}

/// D-KRAKEN-TOKENIZED (plan A15): a Kraken xStock code (pair `NVDAxUSD`, base `NVDAx`). Kraken spells every xStock with a
/// lowercase `x` and every currency code in capitals, so a lowercase letter is the tokenized_asset class.
// ponytail: Kraken's naming convention, not a documented contract; the upgrade is the AssetPairs `aclass_base` carried in
// the catalogue. A tokenized pair named otherwise gets no asset_class and Kraken refuses it: it fails closed.
pub fn tokenized(code: &str) -> bool { code.bytes().any(|b| b.is_ascii_lowercase()) }

/// AddOrder, Ticker and OHLC: "required on requests for non-crypto pairs, i.e. use `tokenized_asset` for xStocks" (Kraken's
/// REST docs). 2.x never sends it, so 2.x lists these pairs untradable.
fn asset_class(pair: &str) -> Option<(&'static str, String)> { tokenized(pair).then(|| ("asset_class", "tokenized_asset".to_string())) }

/// One pair's public Ticker query, for the adapter and the page reader alike: `pair`, and an xStock's class.
pub fn ticker_query(pair: &str) -> Vec<(&'static str, String)> { std::iter::once(("pair", pair.to_string())).chain(asset_class(pair)).collect() }
/// The rows of an OHLC answer as Exchanges::Kraken#get_candles walks them, each with its time in whole seconds: a missing
/// or null `error` is dig_or_raise's KeyError, a non-empty one the venue's refusal; the rows sit under `result`'s first key
/// but `last`. Every structural miss 2.x raises on (no `result`, no pair key, rows or a row that is no array, a time that
/// is no integer) is unreadable. A float time (2.x's `Time.at` takes it) is unreadable too: Kraken sends integers.
pub fn ohlc_rows(body: &Value) -> Result<Vec<(i64, &[Value])>, VenueError> {
    let errors = super::dig_or_raise(body, "error")?.as_array().ok_or_else(unreadable)?;
    if !errors.is_empty() { return Err(VenueError::Rejected(errors.iter().map(v2_to_s).collect())); }
    let result = body.get("result").and_then(Value::as_object).ok_or_else(unreadable)?;
    let rows = result.iter().find(|(name, _)| *name != "last").and_then(|(_, rows)| rows.as_array()).ok_or_else(unreadable)?;
    rows.iter().map(|row| {
        let row = row.as_array().ok_or_else(unreadable)?;
        Ok((row.first().and_then(Value::as_i64).ok_or_else(unreadable)?, row.as_slice()))
    }).collect()
}
/// One row as a candle: `[time, open, high, low, close, vwap, volume, count]` (candles::read).
fn candle(at: DateTime<Utc>, row: &[Value]) -> Result<Candle, VenueError> {
    let field = |i: usize| row.get(i).unwrap_or(&Value::Null);
    candles::read(at, [field(1), field(2), field(3), field(4)], field(6)).ok_or_else(unreadable)
}
/// Prices by code, in the venue's order.
pub type Prices = Vec<(String, BigDec)>;
/// Exchanges::Kraken#get_tickers_prices over the bulk Ticker answer: the wanted codes it returned, each priced by
/// `last_price` (an unreadable price left out), and the wanted codes it did not return as a key, which are asked for one
/// by one (`pair_price`). A non-empty `error` is the venue's failure. Shared by the engine (`tickers_prices`) and the
/// figures.
pub fn ticker_prices(body: &Value, symbols: &[String]) -> Result<(Prices, Vec<String>), VenueError> {
    let errors = super::dig_or_raise(body, "error")?.as_array().ok_or_else(unreadable)?;
    if !errors.is_empty() { return Err(VenueError::Rejected(errors.iter().map(v2_to_s).collect())); }
    let returned = body["result"].as_object().ok_or_else(unreadable)?;
    let mut out = vec![];
    for (code, data) in returned {
        if !symbols.contains(code) { continue; }
        if let Some(p) = last_price(data)? { out.push((code.clone(), p)); }
    }
    Ok((out, symbols.iter().filter(|s| !returned.contains_key(*s)).cloned().collect()))
}
/// The per-pair fallback's answer for `code`: an `Unknown asset pair` skips it (None), any other error or an empty
/// `result` fails the whole read, and the first entry's price is the code's, whatever key Kraken names it by.
pub fn pair_price(body: &Value, code: &str) -> Result<Option<BigDec>, VenueError> {
    let errors = super::dig_or_raise(body, "error")?.as_array().ok_or_else(unreadable)?;
    if errors.iter().any(|e| v2_to_s(e).contains("Unknown asset pair")) { return Ok(None); }
    if !errors.is_empty() { return Err(VenueError::Rejected(errors.iter().map(v2_to_s).collect())); }
    let entries = super::dig_or_raise(body, "result")?.as_object().ok_or_else(unreadable)?;
    let Some(data) = entries.values().next() else {
        return Err(VenueError::Rejected(vec![format!("Failed to get Kraken tickers prices (ticker: {code})")]));
    };
    last_price(data)
}

/// Exchanges::Kraken#get_balances for one asset: balance − hold_trade under the gem's ASSET_MAP. 2.x assigns per row, so
/// with several rows for one asset (ZEUR, EUR.HOLD) the last in body order wins; absent is 0. `asset_symbol` is the code
/// after ASSET_MAP: for a base, the ticker's own base code (XXBT → "XBT", which #asset_from_symbol resolves through the
/// tickers' `base`), never the asset's symbol ("BTC" names no Kraken row, so it would read 0).
pub(crate) fn free_balance(body: &Value, asset_symbol: &str) -> Result<BigDec, VenueError> {
    let mut free = BigDec::zero();
    for (code, b) in body["result"].as_object().into_iter().flatten() {
        let head = code.split('.').next().unwrap_or(code);
        let name = ASSET_MAP.iter().find(|(k, _)| *k == head).map_or(head, |(_, v)| *v);
        if name == asset_symbol {
            free = &dec(&b["balance"])?.unwrap_or_else(BigDec::zero) - &dec(&b["hold_trade"])?.unwrap_or_else(BigDec::zero);
        }
    }
    Ok(free)
}

/// Clients::Kraken#aggregate_trades per wanted order, as Exchanges::Kraken#order_data_from_trade_aggregate maps
/// it: closed, VWAP price, amounts unknown. The aggregate names its first trade's pair (2.x looks it up as a ticker).
/// TradesHistory's `count.to_i`: an Integer, a numeric String, or else 0.
pub(crate) fn trades_count(body: &Value) -> u64 {
    match &body["result"]["count"] { Value::Number(n) => n.as_u64().unwrap_or(0), Value::String(s) => s.trim().parse().unwrap_or(0), _ => 0 }
}

pub(crate) fn aggregate_trades(trades: &[Value], txids: &[String]) -> Result<Vec<OrderState>, VenueError> {
    let mut by: Vec<(String, BigDec, BigDec, bool, bool, Option<String>)> = vec![];
    for trade in trades {
        let Some(o) = trade["ordertxid"].as_str().filter(|o| txids.iter().any(|t| t == o)) else { continue };
        // Both amounts are required, as in parse_order (the gem raises converting a missing one): a malformed trade makes the
        // answer unreadable, so the order stays waiting, never a closed zero fill that frees its money.
        let required = |value: &Value| dec(value)?.ok_or_else(unreadable);
        let (vol, cost) = (required(&trade["vol"])?, required(&trade["cost"])?);
        match by.iter_mut().find(|(t, ..)| t == o) {
            Some(e) => { e.1 = &e.1 + &vol; e.2 = &e.2 + &cost; }
            None => by.push((o.to_string(), vol, cost, trade["ordertype"] == "limit", trade["type"] == "sell", trade["pair"].as_str().map(str::to_string))),
        }
    }
    Ok(by.into_iter().map(|(txid, vol, cost, limit, sell, pair)| OrderState { client_id: None, own_id: None, zero_fill_at: None,
        asset_class: None,
        txid, status: OrderStatus::Closed, price: cost.div(&vol), amount: None, quote_amount: None, amount_exec: vol, quote_amount_exec: Some(cost), limit, sell, pair,
    }).collect())
}

/// Clients::Kraken#get_extended_balance's path.
pub const BALANCE_EX: &str = "/0/private/BalanceEx";
/// Clients::Kraken#get_ledgers' path.
pub const LEDGERS: &str = "/0/private/Ledgers";

// ---- the adapter

#[derive(Clone)]
pub struct KrakenVenue<T: Transport> { transport: T, base: String, identity: Option<Value> }

impl<T: Transport> KrakenVenue<T> {
    pub fn new(transport: T) -> Self { Self { transport, base: URL.into(), identity: None } }
    /// The key this venue sends with (`venue::key_identity`), recorded in each intent and compared before a recovery asks.
    pub fn with_identity(mut self, credentials: &crate::crypto::Credentials) -> Self { self.identity = Some(super::key_identity(&self.base, credentials)); self }
    /// Another host: local test servers only.
    #[doc(hidden)]
    pub fn with_base(mut self, base: &str) -> Self { self.base = base.into(); self }

    /// One private POST as 2.x's #with_rescue returns it to a sync: the 2xx body of at most `limit` bytes, unparsed
    /// (`Ok`), else the failure's text: the answer's body, or Faraday's (or the transport's) message.
    pub async fn read_text(&self, path: &str, limit: usize) -> Result<String, String> { self.read_form(path, &[], limit, false).await }

    /// `read_text` with the call's private `fields` (the transport adds the nonce). `throttle_status`: an HTTP 429/418 answer
    /// reads as Kraken's throttle text, as a read through `answer` does (Spec E §2.10).
    pub async fn read_form(&self, path: &str, fields: &[(&str, String)], limit: usize, throttle_status: bool) -> Result<String, String> {
        let r = self.private(path, fields);
        match self.transport.send_limited(&r, limit).await {
            Err(TransportError::Permanent(m) | TransportError::NotSent(m) | TransportError::MaybeSent(m)) => Err(self.transport.redact_diagnostic(&m)),
            Ok(resp) if (200..300).contains(&resp.status) => Ok(resp.body),
            Ok(resp) if throttle_status && matches!(resp.status, 429 | 418) => Err(format!("the server responded with status {} ({HTTP_THROTTLE})", resp.status)),
            Ok(resp) if !resp.body.is_empty() => Err(resp.body),
            Ok(resp) => Err(format!("the server responded with status {} for POST {}", resp.status, r.url())),
        }
    }

    /// A28-3d-4: one history answer's rows under `result[key]` (keyed by txid) and, for ClosedOrders, its `cursor.next`:
    /// None when the answer names none (the last page), Some("") when it can't be read (no next page asked). A failure is the
    /// key's refusal on HTTP 401/403 or an `error` in HISTORY_REFUSED, else retryable.
    async fn history_page(&self, r: &HttpRequest, key: &str) -> Result<(Map<String, Value>, Option<String>), super::HistoryError> {
        use super::HistoryError::{Refused, Retry};
        let resp = super::binance::history_response(&self.transport, r).await?;
        let message = |text: &str| self.transport.redact_diagnostic(&format!("HTTP {}: {text}", resp.status));
        let body = http::decode_json(&resp.body).ok();
        let errors = body.as_ref().and_then(|b| b["error"].as_array()).cloned().unwrap_or_default();
        // A28-3d-1 r2.1: a refusing error is the key's whatever the HTTP status.
        let refused = errors.iter().any(|e| e.as_str().is_some_and(|e| HISTORY_REFUSED.contains(&e)));
        let text = if errors.is_empty() { resp.body.clone() } else { errors.iter().map(v2_to_s).collect::<Vec<_>>().join(", ") };
        if refused || !(200..300).contains(&resp.status) || !errors.is_empty() {
            return Err(if refused || matches!(resp.status, 401 | 403) { Refused(message(&text)) } else { Retry(message(&text)) });
        }
        let body = body.filter(|b| b["error"].is_array()).ok_or_else(|| Retry(UNREADABLE.into()))?;
        let rows = body["result"][key].as_object().ok_or_else(|| Retry(UNREADABLE.into()))?.clone();
        let next = match body["result"].get("cursor") {
            None | Some(Value::Null) => None,
            Some(c) => match c.get("next") { None | Some(Value::Null) => None, Some(Value::String(t)) => Some(t.clone()), Some(_) => Some(String::new()) },
        };
        Ok((rows, next))
    }

    fn public(&self, path: &str, query: Vec<(&'static str, String)>) -> HttpRequest {
        HttpRequest { method: "GET", base: self.base.clone(), path: path.into(), query, body: None, not_after: None }
    }
    /// A private call: its fields as a JSON object of strings, in the gem's order. The transport adds the nonce and signs.
    fn private(&self, path: &str, fields: &[(&str, String)]) -> HttpRequest {
        let body: Map<String, Value> = fields.iter().map(|(k, v)| (k.to_string(), Value::String(v.clone()))).collect();
        HttpRequest { method: "POST", base: self.base.clone(), path: path.into(), query: vec![], body: Some(Value::Object(body)), not_after: None }
    }

    /// One call as 2.x's with_rescue + Exchanges::Kraken read it, then the body's `error`/`result` check. A transport
    /// failure that sent nothing is Transient; one that may have sent is Transient on a read and Ambiguous on a placement
    /// (Exchange#ambiguous_placement_error?). A non-2xx answer is Faraday's raise_error: the body (or its status) refused,
    /// except that on a placement only a 4xx is definitive. A 2xx that is not a readable JSON object is unreadable.
    async fn call(&self, r: &HttpRequest, placement: bool) -> Result<Value, VenueError> {
        let body = self.fetch(r, placement).await?;
        check(&body)?;
        Ok(body)
    }

    /// `call` before the body's `error`/`result` check: what 2.x returns, for a reader that inspects `error` itself.
    async fn fetch(&self, r: &HttpRequest, placement: bool) -> Result<Value, VenueError> {
        match http::decode_json(&self.answer(r, placement).await?) {
            Ok(v) if v.is_object() => Ok(v),
            Ok(_) | Err(DecodeError::NotJson | DecodeError::OutOfRange(_)) => Err(unreadable()),
        }
    }

    /// `fetch` for a bulk price read: a 2xx body that is not JSON is 2.x's Failure (its text), as
    /// Exchanges::Kraken#get_tickers_prices returns it, never a raise.
    async fn fetch_prices(&self, r: &HttpRequest) -> Result<Value, VenueError> {
        let text = self.answer(r, false).await?;
        match http::decode_json(&text) {
            Ok(v) if v.is_object() => Ok(v),
            Err(DecodeError::NotJson) => Err(VenueError::Rejected(vec![self.transport.redact_diagnostic(&text)])),
            Ok(_) | Err(DecodeError::OutOfRange(_)) => Err(unreadable()),
        }
    }

    /// One send as 2.x's with_rescue reads it: the 2xx body's text, or the failure.
    async fn answer(&self, r: &HttpRequest, placement: bool) -> Result<String, VenueError> {
        let redact = |m: String| self.transport.redact_diagnostic(&m);
        let resp = match self.transport.send(r).await {
            Ok(resp) => resp,
            Err(TransportError::Permanent(m)) => return Err(VenueError::Rejected(vec![redact(m)])),
            Err(TransportError::NotSent(m)) => return Err(VenueError::Transient(redact(m))),
            Err(TransportError::MaybeSent(m)) if placement => return Err(VenueError::Ambiguous(redact(m))),
            Err(TransportError::MaybeSent(m)) => return Err(VenueError::Transient(redact(m))),
        };
        if !(200..300).contains(&resp.status) {
            // Spec E §2.10, a listed divergence: HTTP 429/418 on a read is a throttle (polling's RateLimited wait); 2.x fails
            // it as a generic error. Never on a placement, where the answer below stays definitive.
            if !placement && matches!(resp.status, 429 | 418) {
                return Err(VenueError::Rejected(vec![format!("the server responded with status {} ({HTTP_THROTTLE})", resp.status)]));
            }
            // Faraday's own message for an empty body names the request (Faraday::Response::RaiseError).
            let message = if resp.body.trim().is_empty() { format!("the server responded with status {} for {} {}", resp.status, r.method, r.url()) } else { resp.body.clone() };
            if !placement && resp.status == 401 { return Err(VenueError::Unauthorized(vec![message])); }
            return Err(if placement && !(400..500).contains(&resp.status) { VenueError::Ambiguous(message) } else { VenueError::Rejected(vec![message]) });
        }
        Ok(resp.body)
    }
}

impl<T: Transport> Venue for KrakenVenue<T> {
    async fn withdrawal_networks(&self, _: &str) -> Result<Option<super::withdrawal::Coin>, VenueError> { Ok(None) }
    async fn withdraw(&self, request: &crate::engine::withdrawal::Request) -> crate::engine::withdrawal::SendResult {
        self.send_withdrawal(request).await
    }
    async fn withdrawal_lookup(&self, request: &crate::engine::withdrawal::Request) -> crate::engine::withdrawal::LookupResult {
        self.lookup_withdrawal(request).await
    }

    fn rules(&self) -> &'static VenueRules { &KRAKEN }

    /// Exchanges::Kraken#list_withdrawal_addresses' read: WithdrawAddresses for `coin` (no method), every entry.
    async fn withdrawal_addresses(&self, coin: &str) -> Result<Vec<super::withdrawal::Entry>, VenueError> {
        let body = self.fetch(&self.private(super::withdrawal::KRAKEN_ADDRESSES, &[("asset", coin.to_string())]), false).await.map_err(super::withdrawal::scrub)?;
        super::withdrawal::kraken_entries(&body).map_err(super::withdrawal::scrub)
    }

    /// D-RULE-KRAKEN-QUOTE: WithdrawInfo(asset, key, amount), the fee for exactly `amount` (`withdrawal::kraken_quote`).
    async fn withdrawal_fee(&self, destination: &super::withdrawal::Destination, amount: &BigDec) -> Result<Option<BigDec>, VenueError> {
        let super::withdrawal::Destination::Kraken { asset, key, .. } = destination else { return Err(super::withdrawal::not_connected()) };
        let fields = [("asset", asset.clone()), ("key", key.clone()), ("amount", amount.to_s_f())];
        let body = self.fetch(&self.private(super::withdrawal::KRAKEN_INFO, &fields), false).await.map_err(super::withdrawal::scrub)?;
        super::withdrawal::kraken_quote(&body, amount).map_err(super::withdrawal::scrub)
    }
    fn placement_identity(&self) -> Option<Value> { self.identity.clone() }

    /// Exchanges::Kraken#get_ticker_information: public Ticker by the ticker's own pair.
    async fn price(&self, ticker: &Ticker, side: PriceSide) -> Result<BigDec, VenueError> {
        let body = self.call(&self.public(TICKER, ticker_query(&ticker.ticker)), false).await?;
        ticker_price(&body, ticker, side)
    }

    /// #set_market_order / #set_limit_order through Clients::Kraken#add_order: the gem's fields in its order, plus Rust's
    /// `asset_class` for an xStock (D-KRAKEN-TOKENIZED), `cl_ord_id` and `deadline` (RFC 3339, UTC, milliseconds; Kraken drops the order after it). Sent at most once.
    async fn add_order(&self, o: &NewOrder) -> Result<String, VenueError> {
        let (ordertype, price) = match &o.kind { OrderKind::Market => ("market", None), OrderKind::Limit { price } => ("limit", Some(price.clone())),
                                                 OrderKind::Crossed { .. } => return Err(super::not_crossing("Kraken")) };
        let mut fields = vec![("ordertype", ordertype.to_string()), ("type", o.side.as_str().into()), ("volume", o.volume.clone()), ("pair", o.pair.clone())];
        fields.extend(asset_class(&o.pair));
        fields.push(("cl_ord_id", o.cl_ord_id.clone()));
        if let Some(p) = price { fields.push(("price", p)); }
        if o.quote_volume { fields.push(("oflags", "viqc".into())); }
        fields.push(("deadline", o.deadline.to_rfc3339_opts(SecondsFormat::Millis, true)));
        // The absolute bound on the send, as for every venue: `deadline` is `at` + the send window, plus the request budget.
        let r = HttpRequest { not_after: Some(o.deadline + chrono::Duration::from_std(http::TOTAL_TIMEOUT).expect("45 s")),
                              ..self.private("/0/private/AddOrder", &fields) };
        let body = self.call(&r, true).await?;
        // Accepted with no id: Exchanges::Kraken's `unacknowledged`, which may have placed the order.
        body["result"]["txid"][0].as_str().filter(|t| !t.is_empty()).map(str::to_string)
            .ok_or_else(|| VenueError::Ambiguous(format!("Failed to set Kraken {ordertype} order (order_id is nil)")))
    }

    /// #get_orders over one slice (the engine slices by 50): QueryOrders with the ids joined; ids Kraken omits are absent.
    /// Kraken answers a txid it does not know (another account's) with `EOrder:Invalid order` alone, failing the whole query:
    /// the ids are asked again in halves until each unknown one is alone, and one alone is absent too
    /// (VenueRules::confirms_missing). A success's `result` must be an object.
    async fn orders(&self, txids: &[String]) -> Result<Vec<OrderState>, VenueError> {
        let (mut out, mut queue) = (vec![], vec![txids.to_vec()]);
        while let Some(ids) = queue.pop() {
            if ids.is_empty() { continue; }
            let body = self.fetch(&self.private("/0/private/QueryOrders", &[("txid", ids.join(",")), ("consolidate_taker", "true".into())]), false).await?;
            if body["error"].as_array().is_some_and(|e| e.len() == 1 && e[0] == "EOrder:Invalid order") {
                if ids.len() > 1 { let (a, b) = ids.split_at(ids.len() / 2); queue.push(b.to_vec()); queue.push(a.to_vec()); }
                continue;
            }
            check(&body)?;
            if !body["result"].is_object() { return Err(unreadable()); }
            for t in &ids { if let Some(raw) = body["result"].get(t) { out.push(parse_order(t, raw)?); } }
        }
        Ok(out)
    }

    /// OpenOrders, then ClosedOrders since `since`, each filtered by `cl_ord_id`; a row whose echo matches is the order.
    /// Finding nothing never proves absence (ABSENCE_UNPROVEN).
    async fn order_by_client_id(&self, cl_ord_id: &str, _symbol: &str, since: DateTime<Utc>) -> Result<Option<OrderState>, VenueError> {
        // ponytail: one ClosedOrders page; with the filter honoured one page answers. A miss stays unproven either way.
        for (path, key, fields) in [("/0/private/OpenOrders", "open", vec![("cl_ord_id", cl_ord_id.to_string())]),
                                    ("/0/private/ClosedOrders", "closed", vec![("cl_ord_id", cl_ord_id.to_string()), ("start", since.timestamp().to_string())])] {
            let body = self.call(&self.private(path, &fields), false).await?;
            for (txid, raw) in body["result"][key].as_object().into_iter().flatten() {
                if raw["cl_ord_id"] == cl_ord_id { return parse_order(txid, raw).map(Some); }
            }
        }
        Err(VenueError::Ambiguous(ABSENCE_UNPROVEN.into()))
    }

    /// Exchanges::Kraken#recover_missing_from_trades → Clients::Kraken#closed_orders_from_trades: TradesHistory from `since`
    /// (the engine passes created_at − 1 h), paged by `ofs` until `count` or 20 pages, a trade served twice counted once.
    /// An id still unseen is never-filled only when the window's `count` (#trades_history_count: ofs 0 again) is at most
    /// TRADES_RECOVERY_REACH; over it, the id comes back `Unknown` (2.x's :inconclusive): neither found nor gone.
    async fn fills_from_trades(&self, txids: &[String], since: DateTime<Utc>) -> Result<Vec<OrderState>, VenueError> {
        if txids.is_empty() { return Ok(vec![]); }
        let page_at = |offset: usize| self.private("/0/private/TradesHistory", &[("start", since.timestamp().to_string()), ("ofs", offset.to_string())]);
        // A page that cannot be read (no trades object, no readable count, a trade without its order's txid) is no proof an
        // order never filled: an error, never an empty page.
        let read = |body: &Value| -> Result<(serde_json::Map<String, Value>, u64), VenueError> {
            let page = body["result"]["trades"].as_object().cloned().ok_or_else(unreadable)?;
            let count = match &body["result"]["count"] { Value::Number(n) => n.as_u64(), Value::String(c) => c.trim().parse().ok(), _ => None }.ok_or_else(unreadable)?;
            if page.values().any(|t| t["ordertxid"].as_str().is_none_or(|o| o.trim().is_empty())) { return Err(unreadable()); }
            Ok((page, count))
        };
        let (mut trades, mut seen, mut offset) = (vec![], std::collections::HashSet::new(), 0usize);
        for _ in 0..TRADES_MAX_PAGES {
            let (page, count) = read(&self.call(&page_at(offset), false).await?)?;
            if page.is_empty() { break; }
            offset += page.len();
            for (id, t) in page { if seen.insert(id) { trades.push(t); } }
            if count <= offset as u64 { break; }
        }
        let found = aggregate_trades(&trades, txids)?;
        if txids.iter().all(|t| found.iter().any(|o| &o.txid == t)) { return Ok(found); }
        // The count read is the newest page: a trade it shows first is read too.
        let (page, count) = read(&self.call(&page_at(0), false).await?)?;
        for (id, t) in page { if seen.insert(id) { trades.push(t); } }
        let mut found = aggregate_trades(&trades, txids)?;
        let unseen: Vec<&String> = txids.iter().filter(|t| !found.iter().any(|o| &&o.txid == t)).collect();
        if unseen.is_empty() || count <= TRADES_RECOVERY_REACH { return Ok(found); }
        found.extend(unseen.into_iter().map(|txid| OrderState { client_id: None, own_id: None, zero_fill_at: None, asset_class: None, txid: txid.clone(), status: OrderStatus::Unknown, price: None, amount: None,
            quote_amount: None, amount_exec: BigDec::zero(), quote_amount_exec: None, limit: false, sell: false, pair: None }));
        Ok(found)
    }

    /// A28-3d-4 (D-HISTORY-DOC-BUILT: the window listing is the docs'; 2.x reads Kraken orders by txid only): OpenOrders
    /// (every open order), then ClosedOrders with `start` = floor(from) − 1 (exclusive), `end` = ceil(to), `closetime=open`
    /// (r1.1: by opening time, so an order closed after the window is listed) and `with_cursor=true`, each next page by the
    /// previous `cursor.next` (r2.1): none is the last page; a repeated or unreadable one, or one still left after the fifth
    /// page, leaves the read incomplete. `count` is never read. Rows of another pair are skipped; the rest read strictly.
    async fn orders_created(&self, symbols: &[String], from: DateTime<Utc>, to: DateTime<Utc>, deadline: tokio::time::Instant) -> Result<super::Created, super::HistoryError> {
        let mut out = super::Created { orders: vec![], complete: true };
        let mut twice = vec![];
        let asked = |raw: &Value| raw["descr"]["pair"].as_str().is_none_or(|p| symbols.iter().any(|s| s == p));
        let mut read = |out: &mut super::Created, rows: Map<String, Value>| for (txid, raw) in rows.iter().filter(|(_, raw)| asked(raw)) {
            match created_order(symbols, txid, raw) { Some(o) => super::binance::push_once(out, &mut twice, o), None => out.complete = false }
        };
        let (open, _) = super::by_deadline(deadline, self.history_page(&self.private(OPEN_ORDERS, &[]), "open")).await?;
        read(&mut out, open);
        let end = to.timestamp() + i64::from(to.timestamp_subsec_nanos() > 0);
        let mut cursors: Vec<String> = vec![];
        for n in 1..=HISTORY_PAGES {
            let mut fields = vec![("start", (from.timestamp() - 1).to_string()), ("end", end.to_string()), ("closetime", "open".into()), ("with_cursor", "true".into())];
            fields.extend(cursors.last().map(|c| ("cursor", c.clone())));
            let (rows, next) = match super::by_deadline(deadline, self.history_page(&self.private(CLOSED_ORDERS, &fields), "closed")).await {
                Ok(page) => page,
                Err(e) if !super::binance::any_in(&out, from, to) => return Err(e),
                Err(_) => { out.complete = false; break; }
            };
            read(&mut out, rows);
            let Some(next) = next else { break };
            if n == HISTORY_PAGES || next.is_empty() || cursors.contains(&next) { out.complete = false; break; }
            cursors.push(next);
        }
        Ok(super::binance::in_window(out, from, to))
    }

    /// Bot::Fundable's free balance: BalanceEx's balance − hold_trade.
    async fn balance(&self, asset_symbol: &str, _all_crypto: bool) -> Result<BigDec, VenueError> {
        let body = self.call(&self.private("/0/private/BalanceEx", &[]), false).await?;
        free_balance(&body, asset_symbol)
    }

    /// The base's free balance for a seller: the same BalanceEx, under the ticker's base code.
    async fn free_base_balance(&self, ticker: &Ticker) -> Result<BigDec, VenueError> {
        let body = self.call(&self.private("/0/private/BalanceEx", &[]), false).await?;
        free_balance(&body, &ticker.base_code)
    }

    async fn settled_quote_balance<F>(&self, ticker: &Ticker, _catalog: F) -> Result<BigDec, VenueError>
    where F: FnOnce() -> Result<crate::sync::balances::Catalog, VenueError> {
        let body = self.call(&self.private("/0/private/BalanceEx", &[]), false).await?;
        free_balance(&body, &ticker.quote_code)
    }

    /// Exchanges::Kraken#get_tickers_prices(symbols:): one bulk Ticker with no pair, kept to the wanted codes; then one
    /// Ticker per wanted code the bulk did not return as a key (Kraken names some pairs its own way: XBTEUR comes back as
    /// XXBTZEUR), keyed by the requested code. A returned key whose price is unreadable is left out, never retried. In the
    /// fallback an `Unknown asset pair` skips that code; any other error, or an empty `result`, fails the whole read.
    /// 2.x caches the answer for a minute; this reads fresh (the 6b cache divergence). Each price is its decimal's
    /// `to_s('F')`.
    async fn tickers_prices(&self, symbols: &[String]) -> Result<Vec<(String, Value)>, VenueError> {
        let body = self.fetch_prices(&self.public(TICKER, vec![])).await?;
        let (mut prices, missing) = ticker_prices(&body, symbols)?;
        for code in missing {
            // The all-pairs read is the currency class only; an xStock comes back missing and is asked for with its class.
            let body = self.fetch_prices(&self.public(TICKER, ticker_query(&code))).await?;
            if let Some(p) = pair_price(&body, &code)? { prices.push((code, p)); }
        }
        Ok(prices.into_iter().map(|(code, p)| (code, Value::String(p.to_s_f()))).collect())
    }

    /// Exchanges::Kraken#get_candles: one OHLC read since a second before the start (`start_at -= 1.second`, then `to_i`),
    /// the rows from that mutated start on (fractions kept, so a row in its second is dropped after a fractional start),
    /// the forming candle with them; 3 days, 1 week and 1 month built from the daily ones. No cache, as in 2.x. A 2xx
    /// that is not JSON is 2.x's Failure (its text).
    async fn candles(&self, ticker: &Ticker, start_at: DateTime<Utc>, timeframe: Timeframe) -> Result<Vec<Candle>, VenueError> {
        let since = start_at - chrono::Duration::seconds(1);
        let body = self.fetch_prices(&ohlc_request(&self.base, &ticker.ticker, ohlc_interval(timeframe), since.timestamp())).await?;
        let mut out = vec![];
        for (at, row) in ohlc_rows(&body)? {
            let at = DateTime::from_timestamp(at, 0).ok_or_else(unreadable)?;
            if at >= since { out.push(candle(at, row)?); }
        }
        Ok(if builds(timeframe) { candles::build(&out, timeframe) } else { out })
    }

    /// #cancel_order through Clients::Kraken#cancel_order: CancelOrder by txid; the body's `error` is the failure.
    async fn cancel(&self, txid: &str) -> Result<(), VenueError> {
        self.call(&self.private("/0/private/CancelOrder", &[("txid", txid.to_string())]), false).await.map(|_| ())
    }
}

// D-RULE-KRAKEN-KEY / D-RULE-KRAKEN-MAXFEE: persisted key and re-quote cap only.
// The address is sent as 2.x sends it: Kraken refuses a withdrawal whose address does not match the key's.
impl<T: Transport> KrakenVenue<T> {
    async fn send_withdrawal(
        &self,
        r: &crate::engine::withdrawal::Request,
    ) -> crate::engine::withdrawal::SendResult {
        use super::withdrawal::Destination;
        use crate::engine::{rules, withdrawal::SendResult};
        let unknown = || SendResult::Ambiguous {
            reason: "Kraken withdrawal reply is unconfirmed".into(),
        };
        let Destination::Kraken { asset, key, address, .. } = &r.destination else {
            return SendResult::NotSent { reason: "the withdrawal destination is not Kraken's; not sent".into() };
        };
        let fields = [
            ("asset", asset.clone()),
            ("key", key.clone()),
            ("address", address.clone()),
            ("amount", r.amount.clone()),
            ("max_fee", r.fee_cap.clone()),
        ];
        // The absolute bound on the send, as add_order's: the request's creation + E0's send window, plus the request
        // budget. Past it the transport refuses before signing, which proves nothing was sent.
        let Ok(created) = crate::codec::parse_time(&r.created_at) else {
            return SendResult::NotSent { reason: "the withdrawal request has no readable creation time; not sent".into() };
        };
        let not_after = created
            + chrono::Duration::seconds(crate::engine::withdrawal::SEND_WINDOW_SECONDS)
            + chrono::Duration::from_std(http::TOTAL_TIMEOUT).expect("45 s");
        let request = HttpRequest { not_after: Some(not_after), ..self.private("/0/private/Withdraw", &fields) };
        // Do not use the trading classifier: an HTTP status alone never proves rejection.
        let response = match self.transport.send_limited(&request, 64 * 1024).await {
            Ok(response) => response,
            Err(TransportError::NotSent(_)) => {
                return SendResult::NotSent { reason: "the withdrawal request was not sent".into() }
            }
            Err(_) => return unknown(),
        };
        if !(200..300).contains(&response.status) && !(400..500).contains(&response.status) {
            return unknown();
        }
        let Ok(body) = http::decode_json(&response.body) else {
            return unknown();
        };
        let Some(errors) = body["error"].as_array() else {
            return unknown();
        };
        if !errors.is_empty() {
            // Mixed or malformed errors and every EGeneral/EService reply stay ambiguous (E2).
            // Keep E0's shared allowlist for all other codes; never interpret an arbitrary message.
            if !body["result"].is_null()
                || !errors.iter().all(|e| {
                    e.as_str().is_some_and(|e| {
                        e.starts_with('E')
                            && !e.starts_with("EGeneral:")
                            && !e.starts_with("EService:")
                            && rules::definitive("Kraken", e)
                    })
                })
            {
                return unknown();
            }
            return SendResult::Rejected {
                definitive: true,
                reason: response.body,
            };
        }
        if !(200..300).contains(&response.status) {
            return unknown();
        }
        match body["result"]["refid"]
            .as_str()
            .filter(|id| !crate::v2::blank(id))
        {
            Some(id) => SendResult::Accepted { id: id.into() },
            None => unknown(),
        }
    }

    /// Candidates only, even for Success or Failure. No time window can prove this attempt absent.
    /// https://docs.kraken.com/api-reference/funding/get-status-of-recent-withdrawals
    async fn lookup_withdrawal(
        &self,
        r: &crate::engine::withdrawal::Request,
    ) -> crate::engine::withdrawal::LookupResult {
        use super::withdrawal::Destination;
        use crate::engine::withdrawal::LookupResult;
        let unknown = |reason: &str, candidates: Vec<Value>| LookupResult::Unknown {
            reason: format!("{reason}; operator recovery via resolve-withdrawal is required"),
            candidates,
        };
        let Destination::Kraken { asset, key, method, .. } = &r.destination else {
            return unknown("Kraken withdrawal destination is not Kraken's", vec![]);
        };
        // WithdrawStatus takes the method as an optional filter; an entry listed without one is looked up by asset.
        let method = method.as_deref().filter(|m| !crate::v2::blank(m));
        let Ok(at) = crate::codec::parse_time(&r.created_at) else {
            return unknown("Kraken withdrawal time is unreadable", vec![]);
        };
        let Ok(amount) = BigDec::parse(&r.amount) else {
            return unknown("Kraken withdrawal amount is unreadable", vec![]);
        };
        let (start, end) = (at.timestamp() - 60, at.timestamp() + 3600);
        let mut cursor = "true".to_string();
        let mut seen = std::collections::HashSet::new();
        let mut candidates = Vec::new();
        // A bound on broken pagination, not evidence of absence. Partial candidates remain visible.
        for _ in 0..100 {
            if !seen.insert(cursor.clone()) {
                return unknown("Kraken withdrawal cursor repeated", candidates);
            }
            let mut fields = vec![("asset", asset.clone())];
            if let Some(method) = method { fields.push(("method", method.to_string())); }
            fields.extend([
                ("start", start.to_string()),
                ("end", end.to_string()),
                ("cursor", cursor.clone()),
            ]);
            let Ok(response) = self
                .transport
                .send_limited(
                    &self.private("/0/private/WithdrawStatus", &fields),
                    2 * 1024 * 1024,
                )
                .await
            else {
                return unknown("Kraken withdrawal lookup failed", candidates);
            };
            if !(200..300).contains(&response.status) {
                return unknown("Kraken withdrawal lookup failed", candidates);
            }
            let Ok(body) = http::decode_json(&response.body) else {
                return unknown("Kraken withdrawal lookup is unreadable", candidates);
            };
            if check(&body).is_err() {
                return unknown("Kraken withdrawal lookup failed", candidates);
            }
            let result = &body["result"];
            // Kraken also documents the unpaged array form. It is useful only as candidate evidence.
            let (rows, next) = if let Some(rows) = result.as_array() {
                (rows, None)
            } else {
                let Some(rows) = result["withdrawals"].as_array() else {
                    return unknown("Kraken withdrawal page is unreadable", candidates);
                };
                let next = match result.get("cursor") {
                    Some(Value::Null) => None,
                    Some(Value::String(s)) if s.is_empty() => None,
                    Some(Value::String(s)) => Some(s.clone()),
                    _ => return unknown("Kraken withdrawal cursor is unreadable", candidates),
                };
                (rows, next)
            };
            for row in rows {
                let (Some(row_key), Some(time), Some(id), Some(status)) = (
                    row["key"].as_str(),
                    row["time"].as_i64(),
                    row["refid"].as_str(),
                    row["status"].as_str(),
                ) else {
                    return unknown("Kraken withdrawal candidate is unreadable", candidates);
                };
                let Some(row_amount) = crate::v2::json_to_d(&row["amount"]).ok().flatten() else {
                    return unknown(
                        "Kraken withdrawal candidate amount is unreadable",
                        candidates,
                    );
                };
                if row_key != key || row_amount != amount || !(start..=end).contains(&time) {
                    continue;
                }
                if method.is_some_and(|method| row["method"].as_str().is_some_and(|m| m != method)) {
                    continue;
                }
                if crate::v2::blank(id) {
                    return unknown("Kraken withdrawal candidate id is unreadable", candidates);
                }
                let prop = match row.get("status-prop") {
                    None | Some(Value::Null) => "",
                    Some(Value::String(s)) => s.as_str(),
                    _ => {
                        return unknown(
                            "Kraken withdrawal status property is unreadable",
                            candidates,
                        )
                    }
                };
                let interpretation = if status == "Failure" || matches!(prop, "canceled" | "return")
                {
                    "looks failed"
                } else if matches!(prop, "onhold" | "cancel-pending") {
                    "in review"
                } else {
                    status
                };
                // E0 stores only id/status/amount/at. Preserve status-prop and its interpretation
                // in the displayed status; neither a successful nor failed-looking candidate settles.
                let shown = if !prop.is_empty() {
                    format!("{status} ({prop}; {interpretation})")
                } else if interpretation != status {
                    format!("{status} ({interpretation})")
                } else {
                    status.to_string()
                };
                let Some(time) = DateTime::<Utc>::from_timestamp(time, 0) else {
                    return unknown("Kraken withdrawal candidate time is unreadable", candidates);
                };
                let safe = crate::engine::rules::safe_message;
                let candidate = serde_json::json!({"id":safe(id),"amount":row_amount.to_s_f(),
                    "at":crate::codec::format_time(time),"status":safe(&shown)});
                if !candidates.contains(&candidate) {
                    candidates.push(candidate);
                }
            }
            let Some(next) = next else {
                return unknown("Kraken withdrawals are candidates only", candidates);
            };
            cursor = next;
        }
        unknown(
            "Kraken withdrawal lookup exceeded the page limit",
            candidates,
        )
    }
}

#[cfg(test)]
mod withdrawal_wire_tests {
    use super::*;
    use crate::{
        engine::{withdrawal::Request, FixedClock},
        venue::{
            http::ScriptedTransport,
            sign::{self, Keys, Wire},
            withdrawal::Destination,
        },
    };
    use serde_json::json;
    #[tokio::test]
    async fn kraken_lookup_without_a_listed_method_filters_by_asset_only() {
        let t = ScriptedTransport::default();
        t.reply("POST /0/private/WithdrawStatus", 200, json!({"error":[],"result":{"withdrawals":[],"next_cursor":null}}));
        let venue = KrakenVenue::new(t.clone());
        let request = Request {
            rule_id: 1, user_id: 1, exchange_id: 1, asset_id: 1, exchange: "Exchanges::Kraken".into(), symbol: "BTC".into(),
            coin: "XBT".into(), client_id: "unused".into(),
            destination: Destination::Kraken { asset: "XBT".into(), key: "cold".into(), address: "destination".into(), method: None },
            amount: "0.99".into(), fee_cap: "0.0099".into(), free_balance: "1".into(), percentage: "100".into(),
            created_at: "2026-10-28T12:00:00Z".into(), wallet_type: None,
        };
        venue.withdrawal_lookup(&request).await;
        let sent = t.requests();
        assert_eq!(sent.len(), 1, "an entry listed without a method is still looked up");
        let body = sent[0].body.as_ref().unwrap();
        assert_eq!(body["asset"], "XBT");
        assert!(body.get("method").is_none(), "no method filter: {body}");
    }
    #[tokio::test]
    async fn kraken_withdrawal_signed_fields_exact() {
        let t = ScriptedTransport::default();
        t.reply(
            "POST /0/private/Withdraw",
            200,
            json!({"error":[],"result":{"refid":"K-1"}}),
        );
        let venue = KrakenVenue::new(t.clone());
        let request = Request {
            rule_id: 1,
            user_id: 1,
            exchange_id: 1,
            asset_id: 1,
            exchange: "Exchanges::Kraken".into(),
            symbol: "BTC".into(),
            coin: "XBT".into(),
            client_id: "unused".into(),
            destination: Destination::Kraken {
                asset: "XBT".into(),
                key: "cold & storage".into(),
                address: "destination".into(),
                method: Some("Bitcoin".into()),
            },
            amount: "0.99".into(),
            fee_cap: "0.0099".into(),
            free_balance: "1".into(),
            percentage: "100".into(),
            created_at: "2026-10-28T12:00:00Z".into(),
            wallet_type: None,
        };
        venue.withdraw(&request).await;
        let r = t.requests().remove(0);
        assert_eq!(r.not_after, Some("2026-10-28T12:00:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap()
            + chrono::Duration::seconds(crate::engine::withdrawal::SEND_WINDOW_SECONDS) + chrono::Duration::seconds(45)),
            "the send carries add_order's absolute bound");
        let unreadable = Request { created_at: "not a time".into(), ..request.clone() };
        assert!(matches!(venue.withdraw(&unreadable).await, crate::engine::withdrawal::SendResult::NotSent { .. }));
        assert_eq!(t.requests().len(), 1, "an unreadable creation time sends nothing");
        let signed = sign::request(
            Wire::Kraken,
            &reqwest::Client::new(),
            &r,
            Keys {
                key: "key",
                secret: "c2VjcmV0",
                passphrase: "",
            },
            &FixedClock("2026-10-28T12:00:00Z".parse().unwrap()),
        )
        .build()
        .unwrap();
        let body = std::str::from_utf8(signed.body().unwrap().as_bytes().unwrap()).unwrap();
        let fields: std::collections::BTreeMap<_, _> = form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect();
        let nonce = fields["nonce"].parse::<u64>().unwrap();
        assert!(nonce > 0);
        assert_eq!(
            fields,
            std::collections::BTreeMap::from([
                ("nonce".into(), nonce.to_string()),
                ("asset".into(), "XBT".into()),
                ("key".into(), "cold & storage".into()),
                ("address".into(), "destination".into()),
                ("amount".into(), "0.99".into()),
                ("max_fee".into(), "0.0099".into())
            ])
        );
        assert!(body.starts_with("nonce="));
        let headers = private_headers("/0/private/Withdraw", body, "key", "c2VjcmV0");
        assert_eq!(signed.headers()["API-Key"], "key");
        assert_eq!(
            signed.headers()["API-Sign"],
            headers.iter().find(|(k, _)| k == "API-Sign").unwrap().1
        );
    }
}
