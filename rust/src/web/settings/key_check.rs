//! The key checks of the venues that report what a key may do: Exchanges::Kraken#key_permission_validity (GetApiKeyInfo's
//! permission list against KEY_PERMISSIONS) and Exchanges::Binance#trading_key_validity / #reading_key_validity (the
//! apiRestrictions flags). Each verdict is a pure function of the venue's answer, replayed against the recorded 2.x
//! verdicts (tests/fixtures/key_verdicts.json); `check` sends the one request and reads it. Exchanges::Kucoin#get_api_key_validity
//! probes instead (a cancel of the zero order id, or a trading-account read for a withdrawal key). Exchanges::BinanceUs has no
//! apiRestrictions: a signed account read, then (for a key that may trade or withdraw) a cancel of an order that cannot
//! exist (`binance_us_check`).
use super::validator::{Diagnostic, Validity};
use crate::venue::http::{HttpRequest, HttpResponse, Transport, TransportError};
use crate::web::i18n;
use serde_json::Value;

/// What 2.x's check answers: `Success(true|false)`, `Success({missing_permissions:, forbidden_permissions:})`, or a Failure.
#[derive(Clone, Debug, PartialEq)]
pub enum Verdict { Valid(bool), Permissions { missing: Vec<String>, forbidden: Vec<String> }, Failure(String),
    /// A failure OKX named (PLAN-okx-eea D5): no verdict, shown to the user in Rust's own words.
    Okx(OkxCause) }

impl Verdict {
    /// ApiKey#validate_credentials! / #update_status!: a permission problem is an incorrect key that names its flags.
    pub fn validity(self, status: Option<u16>, body: &str) -> Validity {
        match self {
            Verdict::Valid(true) => Validity::Correct,
            Verdict::Valid(false) => Validity::Incorrect,
            Verdict::Permissions { missing, forbidden } => Validity::Permissions { missing, forbidden },
            Verdict::Failure(text) => Validity::Pending(Diagnostic { text, status, body: body.into(), refusal: false, shown: None }),
            Verdict::Okx(cause) => Validity::Pending(Diagnostic { text: cause.text(), status, body: body.into(), refusal: false, shown: Some(cause.reason()) }),
        }
    }
}

/// Exchanges::Kraken::ERRORS[:invalid_key].
pub const KRAKEN_INVALID_KEY: [&str; 2] = ["EAPI:Invalid key", "EAPI:Invalid signature"];
/// Exchanges::Binance::ERROR_CODES[:invalid_key].
pub const BINANCE_INVALID_KEY: [i64; 3] = [-2008, -2014, -2015];
pub const KRAKEN_PATH: &str = "/0/private/GetApiKeyInfo";
/// `kraken_verdict`'s reading of an answer with no permission list.
pub const KRAKEN_NO_PERMISSIONS: &str = "Kraken returned no permission list for this key";
pub const BINANCE_PATH: &str = "/sapi/v1/account/apiRestrictions";

/// Exchanges::Kraken::KEY_PERMISSIONS[key_type]: (required, forbidden). key_type as stored: 0 trading, 1 withdrawal, 2 read_only.
pub fn kraken_permissions(kind: i64) -> (&'static [&'static str], &'static [&'static str]) {
    match kind {
        1 => (&["query-funds", "withdraw-funds"], &["query-open-trades", "query-closed-trades", "modify-trades", "close-trades"]),
        2 => (&["query-funds", "query-ledger"], &["withdraw-funds"]),
        _ => (&["query-funds", "query-open-trades", "query-closed-trades", "modify-trades", "close-trades", "query-ledger"], &["withdraw-funds"]),
    }
}

/// Faraday's message for an answer it raised on (raise_error), as 2.x returns it: the body, or the status line.
fn raised(response: &HttpResponse, method: &str, url: &str) -> String {
    if response.body.is_empty() { format!("the server responded with status {} for {method} {url}", response.status) } else { response.body.clone() }
}

fn transport(error: &TransportError) -> String {
    match error { TransportError::NotSent(m) | TransportError::MaybeSent(m) | TransportError::Permanent(m) => m.clone() }
}

/// 2.x's truthiness of a decoded value.
fn truthy(value: &Value) -> bool { !matches!(value, Value::Null | Value::Bool(false)) }

/// Exchanges::Kraken#key_permission_validity on GetApiKeyInfo's answer.
pub fn kraken_verdict(kind: i64, answer: &Result<HttpResponse, TransportError>) -> Verdict {
    let response = match answer { Ok(response) => response, Err(error) => return Verdict::Failure(transport(error)) };
    if !(200..300).contains(&response.status) { return Verdict::Failure(raised(response, "POST", &format!("{}{KRAKEN_PATH}", crate::venue::kraken::URL))); }
    // An empty or non-JSON 200 parses to nil or a String (or not at all): no verdict either way.
    let data = match serde_json::from_str::<Value>(&response.body) {
        Ok(Value::Object(data)) => data,
        Ok(_) => return Verdict::Failure("Kraken sent an unreadable answer to the key check".into()),
        Err(_) if response.body.trim().is_empty() => return Verdict::Failure("Kraken sent an unreadable answer to the key check".into()),
        Err(_) => return Verdict::Failure(response.body.clone()),
    };
    // `Array(result.data['error'])`.
    let errors: Vec<Value> = match data.get("error") { None | Some(Value::Null) => vec![], Some(Value::Array(items)) => items.clone(), Some(other) => vec![other.clone()] };
    if errors.iter().any(|error| error.as_str().is_some_and(|text| KRAKEN_INVALID_KEY.contains(&text))) { return Verdict::Valid(false); }
    if errors.iter().any(truthy) {
        return Verdict::Failure(errors.iter().map(|e| e.as_str().map_or_else(|| e.to_string(), str::to_string)).collect::<Vec<_>>().join(", "));
    }
    // ponytail: a `result` that is not an object makes 2.x's `dig` raise (a 500); here it is no permission list.
    let Some(Value::Array(held)) = data.get("result").and_then(|result| result.get("permissions")) else {
        return Verdict::Failure(KRAKEN_NO_PERMISSIONS.into());
    };
    let holds = |flag: &str| held.iter().any(|value| value.as_str() == Some(flag));
    let (required, forbidden) = kraken_permissions(kind);
    let missing: Vec<String> = required.iter().filter(|flag| !holds(flag)).map(|flag| flag.to_string()).collect();
    let forbidden: Vec<String> = forbidden.iter().filter(|flag| holds(flag)).map(|flag| flag.to_string()).collect();
    if missing.is_empty() && forbidden.is_empty() { Verdict::Valid(true) } else { Verdict::Permissions { missing, forbidden } }
}

/// Exchanges::Binance#trading_key_validity (`reading` false) or #reading_key_validity on apiRestrictions' answer.
pub fn binance_verdict(kind: i64, reading: bool, answer: &Result<HttpResponse, TransportError>, url: &str) -> Verdict {
    let response = match answer { Ok(response) => response, Err(error) => return Verdict::Failure(transport(error)) };
    if !(200..300).contains(&response.status) {
        // #parse_error_code: the failure text's JSON `code`, compared as 2.x's Integer#== does (a "-2015" string is not one).
        let text = raised(response, "GET", url);
        let code = serde_json::from_str::<Value>(&text).ok().and_then(|value| value.get("code").cloned());
        let invalid = code.as_ref().and_then(Value::as_f64).is_some_and(|code| BINANCE_INVALID_KEY.iter().any(|known| *known as f64 == code));
        return if invalid { Verdict::Valid(false) } else { Verdict::Failure(text) };
    }
    let data = match serde_json::from_str::<Value>(&response.body) {
        Ok(Value::Object(data)) => data,
        Err(_) if !response.body.trim().is_empty() => return Verdict::Failure(response.body.clone()),
        _ => return Verdict::Failure("Binance sent an unreadable answer to the key check".into()),
    };
    let is = |flag: &str, expected: bool| data.get(flag) == Some(&Value::Bool(expected));
    if reading { return Verdict::Valid(is("enableReading", true) && !is("enableWithdrawals", true)); }
    let common = is("ipRestrict", true) && is("enableFixApiTrade", false) && is("enableFixReadOnly", false) && is("enableFutures", false)
        && is("enableInternalTransfer", false) && is("enableMargin", false) && is("enablePortfolioMarginTrading", false) && is("enableReading", true)
        && is("enableVanillaOptions", false) && is("permitsUniversalTransfer", false);
    Verdict::Valid(if kind == 1 { common && is("enableWithdrawals", true) && is("enableSpotAndMarginTrading", false) }
                   else { common && is("enableSpotAndMarginTrading", true) && is("enableWithdrawals", false) })
}

/// Exchanges::Kucoin::KEY_CHECK_REJECTED and KEY_CHECK_INCONCLUSIVE.
pub const KUCOIN_REJECTED: [&str; 5] = ["400003", "400004", "400005", "400006", "400007"];
pub const KUCOIN_INCONCLUSIVE: [&str; 7] = ["400001", "400002", "429000", "500000", "230005", "404000", "200002"];
/// The order id #get_api_key_validity cancels: no order has it, so only the key is judged.
pub const KUCOIN_PROBE_ORDER: &str = "000000000000000000000000";

/// Exchanges::Kucoin#get_api_key_validity on its probe's answer (`kind` 1, a withdrawal key, read its trading account): the
/// envelope's or error body's code and msg (#response_field) decide; any other venue code passes a trading probe.
pub fn kucoin_verdict(kind: i64, answer: &Result<HttpResponse, TransportError>, method: &str, url: &str) -> Verdict {
    let (body, failure) = match answer {
        Err(error) => (None, Some(transport(error))),
        Ok(response) if (200..300).contains(&response.status) => match serde_json::from_str::<Value>(&response.body) {
            Ok(value) => (Some(value), None),
            // Faraday's JSON middleware leaves an empty body nil, and raises on one it cannot parse (#with_rescue: its body).
            Err(_) if response.body.trim().is_empty() => (None, None),
            Err(_) => (None, Some(response.body.clone())),
        },
        Ok(response) => { let text = raised(response, method, url); (serde_json::from_str::<Value>(&text).ok(), Some(text)) }
    };
    let field = |name: &str| body.as_ref().filter(|b| b.is_object()).and_then(|b| b.get(name)).filter(|v| !v.is_null())
        .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string));
    let (code, message) = (field("code"), field("msg").unwrap_or_default());
    if code.as_deref() == Some("200000") { return Verdict::Valid(true); }
    if code.as_deref().is_some_and(|c| KUCOIN_REJECTED.contains(&c)) || crate::engine::venue_rules::KUCOIN.is_invalid_key(std::slice::from_ref(&message)) {
        return Verdict::Valid(false);
    }
    if code.is_none() || code.as_deref().is_some_and(|c| KUCOIN_INCONCLUSIVE.contains(&c)) || kind == 1 {
        return Verdict::Failure(failure.unwrap_or_else(|| if message.is_empty() { format!("KuCoin answered code {}", code.map_or("nil".into(), |c| format!("{c:?}"))) } else { message }));
    }
    Verdict::Valid(true)
}

/// Exchange#get_read_api_key_validity on KuCoin (a reading key): #get_balances(asset_ids: []), its trading-account read. Balances
/// only under the success code with `data`; else the failure Exchanges::Kucoin#get_balances writes, and a key the venue's
/// invalid_key words condemn (#condemning_invalid_key_error?) is incorrect.
pub fn kucoin_read_verdict(answer: &Result<HttpResponse, TransportError>, method: &str, url: &str) -> Verdict {
    let text = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_string);
    let failure = match answer {
        Err(error) => transport(error),
        Ok(response) if !(200..300).contains(&response.status) => raised(response, method, url),
        Ok(response) => match serde_json::from_str::<Value>(&response.body) {
            Ok(Value::Object(body)) => {
                let code = body.get("code").filter(|v| !v.is_null()).map(text);
                if code.as_deref() == Some("200000") && body.get("data").is_some_and(|data| !data.is_null()) {
                    // The balances, read as #get_balances walks them (each one's `currency` first): any other shape raises there.
                    let readable = match &body["data"] {
                        Value::Array(balances) => balances.iter().all(|balance| balance.get("currency").is_some_and(|currency| !currency.is_null())),
                        Value::Object(pairs) => pairs.is_empty(),
                        _ => false,
                    };
                    return if readable { Verdict::Valid(true) } else { Verdict::Failure("KuCoin sent balances it cannot read".into()) };
                }
                let parts: Vec<String> = ["code", "msg"].iter().filter_map(|name| body.get(*name).filter(|v| !v.is_null()).map(text)).collect();
                format!("Failed to get KuCoin balances: {}", parts.join(" "))
            }
            // ponytail: 2.x raises on an envelope that is not a Hash (a 500); here it is no verdict.
            _ => "KuCoin sent an unreadable answer to the key check".into(),
        },
    };
    if crate::engine::venue_rules::KUCOIN.is_invalid_key(std::slice::from_ref(&failure)) { Verdict::Valid(false) } else { Verdict::Failure(failure) }
}

/// What 2.x's #with_rescue hands Exchanges::Gemini for a key check's answer: the parsed 2xx body (`Ok(None)` for an empty
/// one, which Faraday's JSON middleware reads as nil), or the failure's text (the body, else Faraday's message).
fn gemini_result(answer: &Result<HttpResponse, TransportError>, url: &str) -> Result<Option<Value>, String> {
    let response = answer.as_ref().map_err(transport)?;
    if !(200..300).contains(&response.status) { return Err(raised(response, "POST", url)); }
    if response.body.trim().is_empty() { return Ok(None); }
    serde_json::from_str::<Value>(&response.body).map(Some).map_err(|_| response.body.clone())
}

/// Exchange#response_field(result, field): a success's data, or the failure's first error parsed as JSON, read as a hash.
fn gemini_field(result: &Result<Option<Value>, String>, field: &str) -> Option<Value> {
    let body = match result { Ok(data) => data.clone(), Err(text) => serde_json::from_str::<Value>(text).ok() };
    body.filter(Value::is_object).and_then(|b| b.get(field).cloned()).filter(|v| !v.is_null())
}

/// `x.to_s` of a decoded JSON value (nil is "").
fn v2_to_s(v: Option<&Value>) -> String { match v { None => String::new(), Some(Value::String(s)) => s.clone(), Some(other) => other.to_string() } }

/// Exchanges::Gemini#get_api_key_validity on its probe's answer (`kind` 1, a withdrawal key, read its balances): a success
/// that is no error envelope is valid; for a trading key Gemini's OrderNotFound to the probe is too (the key got past the
/// role check); MissingRole or an invalid-key reason is incorrect; anything else no verdict.
pub fn gemini_verdict(kind: i64, answer: &Result<HttpResponse, TransportError>, url: &str) -> Verdict {
    let result = gemini_result(answer, url);
    let reason = v2_to_s(gemini_field(&result, "reason").as_ref());
    if result.is_ok() && gemini_field(&result, "result").is_none_or(|r| r != "error") { return Verdict::Valid(true); }
    if kind != 1 && reason == crate::venue::gemini::ORDER_NOT_FOUND { return Verdict::Valid(true); }
    let invalid = crate::engine::venue_rules::GEMINI.kinds.iter().find(|(k, _)| *k == "invalid_key").map_or(&[][..], |(_, p)| *p);
    if reason == "MissingRole" || invalid.contains(&reason.as_str()) { return Verdict::Valid(false); }
    match result {
        Err(text) => Verdict::Failure(text),
        Ok(_) => Verdict::Failure(match gemini_field(&result, "message") {
            Some(Value::String(m)) if !crate::v2::blank(&m) => m,
            _ => format!("Gemini answered {}", if reason.trim().is_empty() { "an error" } else { reason.as_str() }),
        }),
    }
}

/// Exchange#get_read_api_key_validity on Gemini (a reading key): #get_balances(asset_ids: []), its balances read. Balances
/// are valid when 2.x can walk them (a list of rows each naming its currency); null is "Failed to get Gemini balances";
/// a failure is incorrect where Gemini's invalid-key reasons condemn it, else no verdict. Rows 2.x cannot walk raise in
/// 2.x (no verdict either).
pub fn gemini_read_verdict(answer: &Result<HttpResponse, TransportError>, url: &str) -> Verdict {
    let failure = match gemini_result(answer, url) {
        Ok(Some(Value::Array(rows))) => {
            let walkable = rows.iter().all(|row| row.get("currency").is_some_and(Value::is_string));
            return if walkable { Verdict::Valid(true) } else { Verdict::Failure("Gemini sent balances it cannot read".into()) };
        }
        Ok(None | Some(Value::Null)) => "Failed to get Gemini balances".to_string(),
        Ok(Some(_)) => return Verdict::Failure("Gemini sent balances it cannot read".into()),
        Err(text) => text,
    };
    if crate::engine::venue_rules::GEMINI.is_invalid_key(std::slice::from_ref(&failure)) { Verdict::Valid(false) } else { Verdict::Failure(failure) }
}

/// Exchanges::Gemini#get_api_key_validity's probe: 2.x's #cancel_order(order_id: 0), or #get_raw_balances for a
/// withdrawal key and for a reading key's balance read. The params are the signed payload's (`sign::Wire::Gemini`).
pub fn gemini_request(base: &str, kind: i64) -> HttpRequest {
    let (path, params) = if kind != 0 { (crate::venue::gemini::BALANCES, serde_json::Map::new()) }
                         else { (crate::venue::gemini::ORDER_CANCEL, serde_json::Map::from_iter([("order_id".to_string(), Value::from(0))])) };
    HttpRequest { method: "POST", base: base.into(), path: path.into(), query: vec![], body: Some(Value::Object(params)), not_after: None }
}

/// #get_api_key_validity's probe: 2.x's #cancel_order of the zero id, or #get_accounts(type: 'trade') for a withdrawal key
/// and for a reading key's balance read.
/// D-KUCOIN-HF-MODE: whether GET /api/v1/user/api-key names KuCoin's `permission` (`Spot` on HF, `Unified` on UTA) as an
/// exact comma-separated token. None when the answer cannot tell: not 2xx, not the success code, or `data.permission`
/// not a string.
pub fn holds_permission(status: u16, body: &str, permission: &str) -> Option<bool> {
    let v: Value = serde_json::from_str(body).ok().filter(|_| (200..300).contains(&status))?;
    if v["code"].as_str() != Some("200000") { return None; }
    Some(v["data"]["permission"].as_str()?.split(',').any(|p| p.trim() == permission))
}

pub fn kucoin_request(base: &str, kind: i64) -> HttpRequest {
    let (method, path, query) = if kind != 0 { ("GET", "/api/v1/accounts".to_string(), vec![("type", "trade".to_string())]) }
                                else { ("DELETE", format!("/api/v1/orders/{KUCOIN_PROBE_ORDER}"), vec![]) };
    HttpRequest { method, base: base.into(), path, query, body: None, not_after: None }
}

/// 2.x's GetApiKeyInfo call: a private POST with only its nonce (added and signed by the Kraken wire at send time).
pub fn kraken_request(base: &str) -> HttpRequest {
    HttpRequest { method: "POST", base: base.into(), path: KRAKEN_PATH.into(), query: vec![], body: Some(Value::Object(Default::default())), not_after: None }
}

/// 2.x's api_description: a signed GET with the gem's default recvWindow.
pub fn binance_request<T: Transport>(venue: &crate::venue::binance::BinanceVenue<T>, now: chrono::DateTime<chrono::Utc>) -> HttpRequest {
    venue.signed("GET", BINANCE_PATH, vec![("recvWindow", crate::venue::binance::PLACE_RECV_WINDOW.into())], now)
}

/// Exchanges::BinanceUs::TRADE_PROBE: a cancel of an order that cannot exist (ETHBTC is listed there).
pub const BINANCE_US_PROBE: [(&str, &str); 2] = [("symbol", "ETHBTC"), ("orderId", "9999999999")];
/// What Exchanges::BinanceUs reads a key with: GET /api/v3/account (Binance's read recvWindow), and the probe (the gem's).
pub const BINANCE_US_ACCOUNT_PATH: &str = "/api/v3/account";
pub const BINANCE_US_PROBE_PATH: &str = "/api/v3/order";

/// 2.x's `#to_i` of a decoded `code` (an Integer, a Float truncated, a String's leading digits); None where 2.x raises.
fn code_to_i(code: &Value) -> Option<i64> {
    match code { Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)), Value::String(s) => Some(crate::v2::to_i(s)), _ => None }
}

/// #parse_error_code of a failure's text: the JSON object's `code` (any type), else none.
fn error_code(text: &str) -> Option<Value> {
    serde_json::from_str::<Value>(text).ok().and_then(|v| v.as_object().and_then(|o| o.get("code").cloned())).filter(|c| !c.is_null())
}

/// `code == n` as 2.x compares a decoded number with an Integer (a String never equals one).
fn code_is(code: Option<&Value>, n: i64) -> bool { code.and_then(Value::as_f64).is_some_and(|c| c == n as f64) }

/// An answer as 2.x hands it to the check: the 2xx body decoded (Ok(None) when it is not a JSON object), or the
/// failure's text.
fn decoded(answer: &Result<HttpResponse, TransportError>, method: &str, url: &str) -> Result<Option<serde_json::Map<String, Value>>, String> {
    match answer {
        Err(error) => Err(transport(error)),
        Ok(response) if !(200..300).contains(&response.status) => Err(raised(response, method, url)),
        Ok(response) => match serde_json::from_str::<Value>(&response.body) {
            Ok(Value::Object(data)) => Ok(Some(data)),
            Err(_) if !response.body.trim().is_empty() => Err(response.body.clone()),
            _ => Ok(None),
        },
    }
}

/// Exchanges::BinanceUs#reading_key_validity on the account read's answer: a readable account is a key that reads; a
/// Binance-style error envelope inside a 200 is the venue's answer (an invalid-key code: incorrect; any other: no verdict).
pub fn binance_us_read_verdict(answer: &Result<HttpResponse, TransportError>, url: &str) -> Verdict {
    let unreadable = || Verdict::Failure("Binance.US sent an unreadable answer to the key check".into());
    match decoded(answer, "GET", url) {
        Err(text) => if error_code(&text).as_ref().and_then(Value::as_f64).is_some_and(|c| BINANCE_INVALID_KEY.iter().any(|k| *k as f64 == c)) { Verdict::Valid(false) } else { Verdict::Failure(text) },
        Ok(None) => unreadable(),
        Ok(Some(data)) => match data.get("code").filter(|c| !matches!(c, Value::Null)) {
            None => Verdict::Valid(true),
            Some(code) => match code_to_i(code) {
                Some(n) if BINANCE_INVALID_KEY.contains(&n) => Verdict::Valid(false),
                _ => Verdict::Failure(format!("Binance.US answered the key check with code {}", code.as_str().map_or_else(|| code.to_string(), str::to_string))),
            },
        },
    }
}

/// Exchanges::BinanceUs#trading_key_validity on the probe's answer, the account read having passed: -2011 (unknown order),
/// or a cancel that went through, is a key that may trade; an invalid-key code one that may not; anything else no verdict.
/// A withdrawal key (`kind` 1) is held to the opposite: it reads and cannot trade.
pub fn binance_us_probe_verdict(kind: i64, answer: &Result<HttpResponse, TransportError>, url: &str) -> Verdict {
    let can_trade = match decoded(answer, "DELETE", url) {
        Err(text) => {
            let code = error_code(&text);
            if code_is(code.as_ref(), -2011) { true }
            else if BINANCE_INVALID_KEY.iter().any(|k| code_is(code.as_ref(), *k)) { false }
            else { return Verdict::Failure(text) }
        }
        Ok(None) => return Verdict::Failure("Binance.US sent an unreadable answer to the key check".into()),
        // `probe.data['code'].to_i` when the code is truthy.
        Ok(Some(data)) => match data.get("code").filter(|c| !matches!(c, Value::Null | Value::Bool(false))) {
            None => true,
            Some(code) => match code_to_i(code) {
                Some(-2011) => true,
                Some(n) if BINANCE_INVALID_KEY.contains(&n) => false,
                Some(n) => return Verdict::Failure(format!("Binance.US answered the key check with code {n}")),
                None => return Verdict::Failure(format!("Binance.US answered the key check with code {code}")),
            },
        },
    };
    Verdict::Valid(if kind == 1 { !can_trade } else { can_trade })
}

/// Exchanges::BinanceUs's key check of a key of `kind` (`reading`: #get_read_api_key_validity, the account read alone),
/// sent through `transport`: the account read, then the probe when the read passed and the key is not read-only. The last
/// answer (for the diagnostics) and the verdict.
pub async fn binance_us_check<T: Transport>(transport: &T, venue: &crate::venue::binance::BinanceVenue<T>, kind: i64, reading: bool)
                                           -> (Result<HttpResponse, TransportError>, Verdict) {
    let (answer, verdict, _) = binance_us_check_identified(transport, venue, kind, reading).await;
    (answer, verdict)
}

/// `binance_us_check`, with the account id its account read states (`uid`, crate::identity), taken from the answer
/// before the transport scrubs it. No extra request: the read is the check's own.
pub async fn binance_us_check_identified<T: Transport>(transport: &T, venue: &crate::venue::binance::BinanceVenue<T>, kind: i64, reading: bool)
                                           -> (Result<HttpResponse, TransportError>, Verdict, crate::identity::Observed) {
    use crate::venue::binance::{PLACE_RECV_WINDOW, READ_RECV_WINDOW};
    use crate::identity::Observed;
    let read = venue.signed("GET", BINANCE_US_ACCOUNT_PATH, vec![("omitZeroBalances", "true".into()), ("recvWindow", READ_RECV_WINDOW.into())], transport.now());
    let (answer, observed) = match transport.send_observed(&read, &crate::identity::binance_answer).await {
        Ok((response, observed)) => (Ok(response), observed),
        Err(e) => (Err(e), Observed::Failed("transport".into())),
    };
    let verdict = binance_us_read_verdict(&answer, read.url().as_str());
    if reading || verdict != Verdict::Valid(true) { return (answer, verdict, observed); }
    let mut query: Vec<(&'static str, String)> = BINANCE_US_PROBE.iter().map(|(k, v)| (*k, v.to_string())).collect();
    query.push(("recvWindow", PLACE_RECV_WINDOW.into()));
    let probe = venue.signed("DELETE", BINANCE_US_PROBE_PATH, query, transport.now());
    let answer = transport.send(&probe).await;
    let verdict = binance_us_probe_verdict(kind, &answer, probe.url().as_str());
    (answer, verdict, observed)
}

/// Exchanges::Bitvavo's probe: a cancel of an order that cannot exist on a listed market.
pub const BITVAVO_PROBE: [(&str, &str); 2] = [("market", "BTC-EUR"), ("orderId", "00000000-0000-0000-0000-000000000000")];
/// Exchanges::Bitvavo::KEY_CHECK_REFUSED: 310 no Trade, 311 no View.
pub const BITVAVO_REFUSED: [i64; 2] = [310, 311];

/// `code == n` as 2.x compares a decoded number with an Integer (a String never equals one).
fn number_is(code: Option<&Value>, n: i64) -> bool { code.and_then(Value::as_f64).is_some_and(|c| c == n as f64) }

/// Exchanges::Bitvavo#get_api_key_validity on one probe's answer: None when the key got past it (a success without an
/// errorCode, or 240: no order found), else the verdict. 310/311, or the venue's invalid-key words in the answer, are an
/// incorrect key; any other failure is no verdict, with its text; any other errorCode in a 2xx its `error` (or the code).
pub fn bitvavo_probe_verdict(answer: &Result<HttpResponse, TransportError>, method: &str, url: &str) -> Option<Verdict> {
    let (data, failure): (Option<Value>, Option<String>) = match answer {
        Err(error) => (None, Some(transport(error))),
        Ok(response) if !(200..300).contains(&response.status) => (None, Some(raised(response, method, url))),
        Ok(response) => match serde_json::from_str::<Value>(&response.body) {
            Ok(value) => (Some(value), None),
            // Faraday's JSON middleware leaves an empty body nil, and raises on one it cannot parse (#with_rescue: its body).
            Err(_) if response.body.trim().is_empty() => (None, None),
            Err(_) => (None, Some(response.body.clone())),
        },
    };
    // #response_field: the success's Hash, or the failure's text parsed as one.
    let body = match &failure { Some(text) => serde_json::from_str::<Value>(text).ok(), None => data.clone() };
    let field = |name: &str| body.as_ref().filter(|b| b.is_object()).and_then(|b| b.get(name)).filter(|v| !v.is_null()).cloned();
    let code = field("errorCode");
    if (failure.is_none() && code.is_none()) || number_is(code.as_ref(), crate::venue::bitvavo::ORDER_NOT_FOUND) { return None; }
    let text = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_string);
    let answer_text = failure.clone().unwrap_or_else(|| data.as_ref().map_or_else(|| "null".into(), Value::to_string));
    if BITVAVO_REFUSED.iter().any(|n| number_is(code.as_ref(), *n)) || crate::engine::venue_rules::BITVAVO.is_invalid_key(&[answer_text]) {
        return Some(Verdict::Valid(false));
    }
    Some(Verdict::Failure(match failure {
        Some(text) => text,
        None => field("error").map(|e| text(&e)).filter(|e| !crate::v2::blank(e))
            .unwrap_or_else(|| format!("Bitvavo answered errorCode {}", code.as_ref().map(text).unwrap_or_default())),
    }))
}

/// Exchanges::Bitvavo's key check (#get_api_key_validity; #get_read_api_key_validity is the same): the balance read, then
/// for a key that is not a withdrawal key the cancel probe. The last answer (for the diagnostics) and the verdict.
pub async fn bitvavo_check<T: Transport>(transport: &T, venue: &crate::venue::bitvavo::BitvavoVenue<T>, kind: i64) -> (Result<HttpResponse, TransportError>, Verdict) {
    use crate::venue::bitvavo::{BALANCE_PATH, OPERATOR_ID, ORDER_PATH};
    let mut probes = vec![venue.request("GET", BALANCE_PATH, vec![], None)];
    if kind != 1 {
        let mut query: Vec<(&'static str, String)> = BITVAVO_PROBE.iter().map(|(k, v)| (*k, v.to_string())).collect();
        query.push(("operatorId", OPERATOR_ID.to_string()));
        probes.push(venue.request("DELETE", ORDER_PATH, query, None));
    }
    let mut last = Err(TransportError::NotSent("no probe sent".into()));
    for probe in probes {
        last = transport.send(&probe).await;
        if let Some(verdict) = bitvavo_probe_verdict(&last, probe.method, probe.url().as_str()) { return (last, verdict); }
    }
    (last, Verdict::Valid(true))
}

/// Exchanges::Bitget::ORDER_NOT_FOUND_CODES (the probe got past the permission gate) and NO_TRADE_PERMISSION_CODES.
pub const BITGET_ORDER_NOT_FOUND: [&str; 2] = ["43001", "43025"];
pub const BITGET_NO_TRADE: [&str; 1] = ["40014"];
/// Exchanges::Bitget#get_api_key_validity's probe: a cancel of order 0 on BTCUSDT.
pub const BITGET_PROBE: [(&str, &str); 2] = [("symbol", "BTCUSDT"), ("orderId", "0")];

/// What 2.x's #with_rescue hands Exchanges::Bitget for a key check's answer: the parsed 2xx body (`Ok(None)` for an
/// empty one, which Faraday's JSON middleware reads as nil), or the failure's text (the body, else Faraday's message).
fn bitget_result(answer: &Result<HttpResponse, TransportError>, method: &str, url: &str) -> Result<Option<Value>, String> {
    let response = answer.as_ref().map_err(transport)?;
    if !(200..300).contains(&response.status) { return Err(raised(response, method, url)); }
    if response.body.trim().is_empty() { return Ok(None); }
    serde_json::from_str::<Value>(&response.body).map(Some).map_err(|_| response.body.clone())
}

/// 2.x's `#inspect` of a decoded code, as "Bitget answered code …" names it.
fn inspect(v: Option<&Value>) -> String { match v { None => "nil".into(), Some(Value::String(s)) => format!("{s:?}"), Some(other) => other.to_string() } }

/// Exchanges::Bitget#classify_api_key_validity on the probe's answer (`kind` 1, a withdrawal key, read its assets), the code
/// read by #bitget_envelope from a success's Hash or a failure's JSON body: 00000 is valid; 43001/43025 (order not found)
/// prove the key can trade, valid unless it is a withdrawal key; 40014, or the venue's invalid-key words in `msg`, are an
/// incorrect key; anything else no verdict.
pub fn bitget_verdict(kind: i64, answer: &Result<HttpResponse, TransportError>, method: &str, url: &str) -> Verdict {
    let result = bitget_result(answer, method, url);
    let (code, msg) = match &result {
        Ok(Some(Value::Object(o))) => (o.get("code").cloned().filter(|v| !v.is_null()), o.get("msg").cloned().filter(|v| !v.is_null())),
        Ok(_) => (None, None),
        Err(text) => crate::venue::bitget::envelope(text),
    };
    let code_is = |list: &[&str]| code.as_ref().and_then(Value::as_str).is_some_and(|c| list.contains(&c));
    if code_is(&[crate::venue::bitget::OK]) { return Verdict::Valid(true); }
    if code_is(&BITGET_ORDER_NOT_FOUND) { return Verdict::Valid(kind != 1); }
    let message = msg.as_ref().and_then(Value::as_str).filter(|m| !crate::v2::blank(m));
    if code_is(&BITGET_NO_TRADE) || message.is_some_and(|m| crate::engine::venue_rules::BITGET.is_invalid_key(&[m.to_string()])) { return Verdict::Valid(false); }
    match result {
        Ok(_) => Verdict::Failure(message.map_or_else(|| format!("Bitget answered code {}", inspect(code.as_ref())), str::to_string)),
        Err(text) => Verdict::Failure(text),
    }
}

/// Exchange#get_read_api_key_validity on Bitget (a reading key): #get_balances(asset_ids: []), its assets read. Balances only
/// under the success code with `data`, each row naming its coin; else "Failed to get Bitget balances: <code> <msg>"; a failure
/// the venue's invalid-key words condemn (#condemning_invalid_key_error?) is incorrect. An answer 2.x cannot walk raises
/// there (no verdict here).
pub fn bitget_read_verdict(answer: &Result<HttpResponse, TransportError>, url: &str) -> Verdict {
    let text = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_string);
    let failure = match bitget_result(answer, "GET", url) {
        Err(failure) => failure,
        Ok(Some(Value::Object(body))) => {
            let code = body.get("code").filter(|v| !v.is_null()).map(text).unwrap_or_default();
            match body.get("data").filter(|v| !v.is_null()) {
                Some(Value::Array(rows)) if code == crate::venue::bitget::OK => {
                    let walkable = rows.iter().all(|row| row.get("coin").is_some_and(|c| !c.is_null()));
                    return if walkable { Verdict::Valid(true) } else { Verdict::Failure("Bitget sent balances it cannot read".into()) };
                }
                Some(_) if code == crate::venue::bitget::OK => return Verdict::Failure("Bitget sent balances it cannot read".into()),
                _ => {
                    let parts: Vec<String> = ["code", "msg"].iter().filter_map(|name| body.get(*name).filter(|v| !v.is_null()).map(text)).collect();
                    format!("Failed to get Bitget balances: {}", parts.join(" "))
                }
            }
        }
        // ponytail: 2.x raises on an answer that is not a Hash (a 500); here it is no verdict.
        Ok(_) => return Verdict::Failure("Bitget sent an unreadable answer to the key check".into()),
    };
    if crate::engine::venue_rules::BITGET.is_invalid_key(std::slice::from_ref(&failure)) { Verdict::Valid(false) } else { Verdict::Failure(failure) }
}

/// Exchanges::Bitget's key check (ApiKey#get_validity): a trading key's cancel probe, a withdrawal key's assets read
/// (#get_api_key_validity), a reading key's balances read (#get_read_api_key_validity). One request; its answer and the verdict.
pub async fn bitget_check<T: Transport>(transport: &T, venue: &crate::venue::bitget::BitgetVenue<T>, kind: i64) -> (Result<HttpResponse, TransportError>, Verdict) {
    use crate::venue::bitget::{ASSETS_PATH, CANCEL_PATH};
    let request = if kind == 0 {
        let body: serde_json::Map<String, Value> = BITGET_PROBE.iter().map(|(k, v)| (k.to_string(), Value::from(*v))).collect();
        venue.request("POST", CANCEL_PATH, vec![], Some(Value::Object(body)))
    } else { venue.request("GET", ASSETS_PATH, vec![], None) };
    let answer = transport.send(&request).await;
    let url = request.url();
    let verdict = if kind == 2 { bitget_read_verdict(&answer, url.as_str()) } else { bitget_verdict(kind, &answer, request.method, url.as_str()) };
    (answer, verdict)
}

/// Bitrue's trading/withdrawal account check, or the inherited read-only balance check.
/// A withdrawal key needs a readable account; 2.x does not inspect canWithdraw here.
pub fn bitrue_verdict(kind: i64, reading: bool, answer: &Result<HttpResponse, TransportError>, url: &str) -> Verdict {
    let response = match answer { Ok(r) => r, Err(e) => return Verdict::Failure(transport(e)) };
    if !(200..300).contains(&response.status) {
        let message = raised(response, "GET", url);
        let parsed = crate::venue::binance::error_message(&message);
        return if (!reading && response.status == 401) || crate::engine::venue_rules::BITRUE.is_invalid_key(std::slice::from_ref(&parsed)) {
            Verdict::Valid(false)
        } else { Verdict::Failure(if reading { parsed } else { message }) };
    }
    let data = match serde_json::from_str::<Value>(&response.body) {
        Ok(v) => v,
        Err(_) if !response.body.trim().is_empty() && response.body.trim().starts_with(['{', '[']) => return Verdict::Failure(response.body.clone()),
        _ => return Verdict::Failure("Bitrue sent an unreadable answer to the key check".into()),
    };
    if !data.is_object() { return Verdict::Failure("Bitrue sent an unreadable answer to the key check".into()); }
    if reading {
        match data.get("balances") {
            Some(Value::Array(rows)) if rows.iter().all(Value::is_object) => Verdict::Valid(true),
            _ => Verdict::Failure("Bitrue sent balances it cannot read".into()),
        }
    } else { Verdict::Valid(kind == 1 || data["canTrade"] == Value::Bool(true)) }
}

pub async fn bitrue_check<T: Transport>(transport: &T, venue: &crate::venue::bitrue::BitrueVenue<T>, kind: i64, reading: bool) -> (Result<HttpResponse, TransportError>, Verdict) {
    use crate::venue::bitrue::{ACCOUNT_PATH, RECV_WINDOW};
    let read = venue.signed("GET", ACCOUNT_PATH, vec![("recvWindow", RECV_WINDOW.into())], transport.now());
    let answer = transport.send(&read).await;
    let verdict = bitrue_verdict(kind, reading, &answer, read.url().as_str());
    (answer, verdict)
}

/// Exchanges::Mexc::KEY_CHECK_REJECTED: 700007 no permission for the endpoint, 10072 an invalid key.
pub const MEXC_REJECTED: [i64; 2] = [700_007, 10_072];
pub const MEXC_DEPOSITS_PATH: &str = "/api/v3/capital/deposit/hisrec";
/// #710 slice 9 G4: MEXC's documented credential refusals (700001 key format, 700002 signature, 700007 no permission, 10072
/// invalid key), the codes `identity` holds definite: an incorrect key under any status but a 429 or a 5xx.
pub const MEXC_REFUSED: [i64; 4] = [700_001, 700_002, 700_007, 10_072];

/// Exchanges::Mexc#key_check_verdict on one answer: `Ok(data)` when the call succeeded without a code (or with 0), its
/// payload (None: Faraday's nil for an empty body); else the verdict. A refusal code (`MEXC_REFUSED`, D-MEXC-CODE-NOT-TEXT)
/// is an incorrect key; any other code in a success is no verdict with its `msg`; any other failure no verdict with its text.
/// Divergence D-MEXC-5XX-NO-VERDICT (#710 slice 9): a 5xx or a 429 is no verdict whatever code its body carries (2.x read
/// KEY_CHECK_REJECTED under any status).
pub fn mexc_answer_verdict(answer: &Result<HttpResponse, TransportError>, method: &str, url: &str) -> Result<Option<Value>, Verdict> {
    if let Ok(r) = answer { if r.status >= 500 || r.status == 429 { return Err(Verdict::Failure(raised(r, method, url))); } }
    let (data, failure): (Option<Value>, Option<String>) = match answer {
        Err(error) => (None, Some(transport(error))),
        Ok(response) if !(200..300).contains(&response.status) => (None, Some(raised(response, method, url))),
        Ok(response) => match serde_json::from_str::<Value>(&response.body) {
            Ok(value) => (Some(value), None),
            Err(_) if response.body.trim().is_empty() => (None, None),
            Err(_) => (None, Some(response.body.clone())),
        },
    };
    // #response_field: the success's Hash, or the failure's text parsed as one.
    let body = match &failure { Some(text) => serde_json::from_str::<Value>(text).ok(), None => data.clone() };
    let field = |name: &str| body.as_ref().filter(|b| b.is_object()).and_then(|b| b.get(name)).filter(|v| !v.is_null()).cloned();
    let code = field("code");
    // Divergence D-MEXC-CODE-NOT-TEXT (review r1 #1): the code decides, never the message (2.x also read MEXC's invalid-key
    // words, which made 602, a signature failure, an incorrect key).
    if MEXC_REFUSED.iter().any(|n| number_is(code.as_ref(), *n)) { return Err(Verdict::Valid(false)); }
    let text = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_string);
    let Some(failure) = failure else {
        // `code.nil? || code.to_i.zero?`
        let zero = match &code { None => true, Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f.trunc() == 0.0), Some(Value::String(s)) => crate::v2::to_i(s) == 0, Some(_) => false };
        if zero { return Ok(data); }
        return Err(Verdict::Failure(field("msg").map(|m| text(&m)).filter(|m| !crate::v2::blank(m))
            .unwrap_or_else(|| format!("MEXC answered code {}", code.as_ref().map(text).unwrap_or_default()))));
    };
    Err(Verdict::Failure(failure))
}

/// Exchanges::Mexc's key check: the account read (#account_check), its boolean `canTrade` deciding a trading key (a
/// withdrawal key passes on the read); for a reading key (#get_read_api_key_validity, `reading`) the deposit history then
/// (`limit: 1`), MEXC granting it under its own permission. The last answer (for the diagnostics) and the verdict.
pub async fn mexc_check<T: Transport>(transport: &T, venue: &crate::venue::mexc::MexcVenue<T>, kind: i64, reading: bool) -> (Result<HttpResponse, TransportError>, Verdict) {
    let (answer, verdict, _) = mexc_check_identified(transport, venue, kind, reading).await;
    (answer, verdict)
}
/// `mexc_check`, with what its last answer states as an identity read (`identity::mexc_answer`: its status and code), read
/// as it arrived, before the transport scrubs a body that echoes the key.
pub async fn mexc_check_identified<T: Transport>(transport: &T, venue: &crate::venue::mexc::MexcVenue<T>, kind: i64, reading: bool)
                                                -> (Result<HttpResponse, TransportError>, Verdict, Option<crate::identity::Observed>) {
    use crate::venue::mexc::{ACCOUNT_PATH, RECV_WINDOW};
    let send = |r: HttpRequest| async move { match transport.send_observed(&r, &crate::identity::mexc_answer).await { Ok((a, p)) => (Ok(a), Some(p), r), Err(e) => (Err(e), None, r) } };
    let (answer, probe, read) = send(venue.signed("GET", ACCOUNT_PATH, vec![("recvWindow", RECV_WINDOW.into())], transport.now())).await;
    let data = match mexc_answer_verdict(&answer, read.method, read.url().as_str()) { Ok(data) => data, Err(verdict) => return (answer, verdict, probe) };
    let Some(can_trade) = data.as_ref().filter(|d| d.is_object()).and_then(|d| d.get("canTrade")).and_then(Value::as_bool) else {
        return (answer, Verdict::Failure("MEXC answered without an account payload".into()), probe);
    };
    if !reading { return (answer, Verdict::Valid(kind == 1 || can_trade), probe); }
    let (answer, probe, deposits) = send(venue.signed("GET", MEXC_DEPOSITS_PATH, vec![("limit", "1".into()), ("recvWindow", RECV_WINDOW.into())], transport.now())).await;
    let verdict = mexc_answer_verdict(&answer, deposits.method, deposits.url().as_str()).err().unwrap_or(Verdict::Valid(true));
    (answer, verdict, probe)
}

/// What 2.x's #post_info (#with_rescue) hands Exchanges::Hyperliquid for a key check's answer: the parsed 2xx body
/// (`Ok(None)` for an empty one, which Faraday's JSON middleware reads as nil), or the failure's text (the body, else
/// Faraday's message).
fn hyperliquid_result(answer: &Result<HttpResponse, TransportError>, url: &str) -> Result<Option<Value>, String> {
    let response = answer.as_ref().map_err(transport)?;
    if !(200..300).contains(&response.status) { return Err(raised(response, "POST", url)); }
    if response.body.trim().is_empty() { return Ok(None); }
    serde_json::from_str::<Value>(&response.body).map(Some).map_err(|_| response.body.clone())
}

/// Exchanges::Hyperliquid#get_api_key_validity on userRole's answer for `signer` (the address the secret signs as): an agent
/// of the key's address, or the address's own key (role user), is valid; any other role (a sub-account, missing, vault, an
/// agent of another account) is not; a failed read is no verdict. Addresses compare case-insensitively (String#casecmp?).
pub fn hyperliquid_verdict(address: &str, signer: &str, answer: &Result<HttpResponse, TransportError>, url: &str) -> Verdict {
    let role = match hyperliquid_result(answer, url) { Err(text) => return Verdict::Failure(text), Ok(Some(Value::Object(role))) => role, Ok(_) => return Verdict::Valid(false) };
    let to_s = |v: Option<&Value>| match v { None | Some(Value::Null) => String::new(), Some(Value::String(s)) => s.clone(), Some(other) => other.to_string() };
    Verdict::Valid(match role.get("role").and_then(Value::as_str) {
        Some("agent") => match role.get("data") {
            // `role.dig('data', 'user')`: dig raises on a `data` that is no Hash (no verdict, as 2.x's job is discarded).
            Some(Value::Object(data)) => to_s(data.get("user")).eq_ignore_ascii_case(address),
            None | Some(Value::Null) => false,
            Some(_) => return Verdict::Failure("Hyperliquid sent a role it cannot read".into()),
        },
        Some("user") => signer.eq_ignore_ascii_case(address),
        _ => false,
    })
}

/// Exchange#get_read_api_key_validity on Hyperliquid (a reading key): #get_balances(asset_ids: []), the address's
/// spotClearinghouseState. Valid when 2.x can walk the answer (an object whose `balances` is absent, null or a list of
/// objects); a failure is incorrect where "User or API Wallet" condemns it, else no verdict. An answer 2.x cannot walk
/// raises there (no verdict here).
pub fn hyperliquid_read_verdict(answer: &Result<HttpResponse, TransportError>, url: &str) -> Verdict {
    match hyperliquid_result(answer, url) {
        Ok(Some(Value::Object(body))) => match body.get("balances") {
            None | Some(Value::Null) => Verdict::Valid(true),
            // A row that is a String names no coin (String#[] is nil): skipped, as an object is.
            Some(Value::Array(rows)) if rows.iter().all(|r| r.is_object() || r.is_string()) => Verdict::Valid(true),
            Some(_) => Verdict::Failure("Hyperliquid sent balances it cannot read".into()),
        },
        Ok(_) => Verdict::Failure("Hyperliquid sent an unreadable answer to the key check".into()),
        Err(failure) if crate::engine::venue_rules::HYPERLIQUID.is_invalid_key(std::slice::from_ref(&failure)) => Verdict::Valid(false),
        Err(failure) => Verdict::Failure(failure),
    }
}

/// Exchanges::Hyperliquid's key check (ApiKey#get_validity), one /info read: a trading or withdrawal key's userRole for the
/// address its secret signs as (#agent_address: a secret that is no private key is incorrect and nothing is sent), a
/// reading key's spotClearinghouseState for its address. The answer (none when nothing was sent) and the verdict.
pub async fn hyperliquid_check<T: Transport>(venue: &crate::venue::hyperliquid::HyperliquidVenue<T>, transport: &T, address: &str, secret: &str, kind: i64)
                                             -> (Result<HttpResponse, TransportError>, Verdict) {
    use crate::venue::hyperliquid::HyperliquidVenue;
    let (kind_name, user) = if kind == 2 { ("spotClearinghouseState", address.to_string()) } else {
        match crate::venue::signers::hyperliquid::signing_key(secret) {
            Some(key) => ("userRole", crate::venue::signers::hyperliquid::address(&key)),
            None => return (Err(TransportError::NotSent("Hyperliquid: the API secret is not a private key".into())), Verdict::Valid(false)),
        }
    };
    let request = venue.info_request(HyperliquidVenue::<T>::info_body(kind_name, vec![("user", Value::from(user.clone()))]));
    let answer = transport.send(&request).await;
    let url = request.url();
    let verdict = if kind == 2 { hyperliquid_read_verdict(&answer, url.as_str()) } else { hyperliquid_verdict(address, &user, &answer, url.as_str()) };
    (answer, verdict)
}

/// Exchanges::Bybit#get_api_key_validity: cancel alone for trading; wallet for withdrawals.
/// Divergence D-BYBIT-5XX-NO-VERDICT (#710 slice 9, Bybit review r1 #3): a 5xx or a 429 is no verdict whatever retCode its
/// body carries (2.x read the code under any status).
pub fn bybit_verdict(kind: i64, answer: &Result<HttpResponse, TransportError>, method: &str, url: &str) -> Verdict {
    use crate::venue::bybit::{failure_text, to_s};
    if let Ok(r) = answer { if r.status >= 500 || r.status == 429 { return Verdict::Failure(raised(r, method, url)); } }
    let result = bitget_result(answer, method, url);
    let body = match &result { Ok(Some(v)) => Some(v.clone()), Err(text) => serde_json::from_str::<Value>(text).ok(), _ => None };
    let code = body.as_ref().and_then(|b| b.get("retCode")).filter(|v| !v.is_null()).map(to_s);
    let message = body.as_ref().and_then(|b| b.get("retMsg")).and_then(Value::as_str).filter(|s| !crate::v2::blank(s));
    if kind == 2 {
        if let Ok(Some(b)) = &result {
            if b["retCode"].as_i64() == Some(0) {
                let walkable = b["result"]["list"].as_array().is_some_and(|accounts| accounts.iter().all(|a| a["coin"].as_array().is_some()));
                return if walkable { Verdict::Valid(true) } else { Verdict::Failure("Bybit sent balances it cannot read".into()) };
            }
        }
        let text = match result { Err(e) => failure_text(&e), _ => message.unwrap_or_default().to_string() };
        return if crate::engine::venue_rules::BYBIT.is_invalid_key(std::slice::from_ref(&text)) { Verdict::Valid(false) } else { Verdict::Failure(text) };
    }
    if code.as_deref() == Some("0") || (kind != 1 && matches!(code.as_deref(), Some("170213" | "110001"))) { return Verdict::Valid(true); }
    if matches!(code.as_deref(), Some("10003" | "10004" | "10005")) || message.is_some_and(|m| crate::engine::venue_rules::BYBIT.is_invalid_key(&[m.into()])) { return Verdict::Valid(false); }
    match result { Err(e) => Verdict::Failure(e), _ => Verdict::Failure(message.map(str::to_string).unwrap_or_else(|| format!("Bybit answered retCode {}", inspect(code.as_ref().map(|s| Value::String(s.clone())).as_ref())))) }
}
pub async fn bybit_check<T: Transport>(transport: &T, venue: &crate::venue::bybit::BybitVenue<T>, kind: i64) -> (Result<HttpResponse, TransportError>, Verdict) {
    let (answer, verdict, _) = bybit_check_identified(transport, venue, kind).await;
    (answer, verdict)
}
/// `bybit_check`, with what the probe's answer states as an identity read (`identity::bybit_answer`: its status and
/// retCode), read as it arrived, before the transport scrubs a body that echoes the key (Bybit review r1 #4).
pub async fn bybit_check_identified<T: Transport>(transport: &T, venue: &crate::venue::bybit::BybitVenue<T>, kind: i64)
                                                 -> (Result<HttpResponse, TransportError>, Verdict, Option<crate::identity::Observed>) {
    use crate::venue::bybit::{ASSETS_PATH, CANCEL_PATH};
    let r = if kind == 0 { venue.request("POST", CANCEL_PATH, vec![], Some(serde_json::json!({"category":"spot","symbol":"BTCUSDT","orderId":"0"}))) }
            else { venue.request("GET", ASSETS_PATH, vec![("accountType", "UNIFIED".into())], None) };
    let (answer, probe) = match transport.send_observed(&r, &crate::identity::bybit_answer).await { Ok((a, p)) => (Ok(a), Some(p)), Err(e) => (Err(e), None) };
    let verdict = bybit_verdict(kind, &answer, r.method, r.url().as_str());
    (answer, verdict, probe)
}

/// What Exchanges::Ibkr#get_api_key_validity comes to: the one account the login names (correct), IBKR's activation wait,
/// an incorrect key (D-IBKR-ACCOUNT: a login with several accounts), or no verdict.
#[derive(Clone, Debug, PartialEq)]
pub enum IbkrVerdict { Account(String), PendingActivation, Incorrect(&'static str), Failure(String) }

/// Exchanges::Ibkr#get_api_key_validity on `/iserver/accounts`' answer (through Session#signed_request, healed once):
/// - accounts listed → correct; none → pending activation;
/// - a 401 (an unactivated key and a revoked one answer alike), a failed LST mint (Session::AuthError) or key material
///   that does not open (2.x's StandardError, no status) → pending activation;
/// - any other status, an unreadable answer, a lost connection → no verdict.
///
/// Divergences: D-IBKR-ACCOUNT (several accounts → incorrect; an account id that is not U…/DU…/DF… → no verdict, as a
/// non-JSON 200 2.x reads as one account is); D-IBKR-LOCK-TIMEOUT (a login busy past its wait → no verdict: 2.x reads
/// IbkrLock::Timeout's status-less failure as pending activation, restarting the 14-day clock its own comment rules out).
pub fn ibkr_verdict(answer: &Result<Value, crate::venue::ibkr::Error>) -> IbkrVerdict {
    use crate::venue::ibkr::Error;
    match answer {
        Err(Error::Http { status: 401, .. } | Error::Auth(_) | Error::Key(_)) => IbkrVerdict::PendingActivation,
        Err(e) => IbkrVerdict::Failure(e.clone().message()),
        Ok(data) => match crate::venue::ibkr_account::listed(data).as_slice() {
            [] => IbkrVerdict::PendingActivation,
            [one] => match one.as_str().and_then(crate::venue::ibkr_account::parse) {
                Some(account) => IbkrVerdict::Account(account.into()),
                None => IbkrVerdict::Failure("IBKR named no account Deltabadger can read".into()),
            },
            _ => IbkrVerdict::Incorrect(crate::venue::ibkr_account::MULTI_ACCOUNT),
        },
    }
}

/// The IBKR key check over `session`: its login's lock, then GET /iserver/accounts.
pub async fn ibkr_check<T: Transport, C: crate::engine::Clock + ?Sized>(session: &crate::venue::ibkr::Session<'_, T, C>) -> IbkrVerdict { ibkr_check_taken(session).await.0 }
/// `ibkr_check`, with the read's place in its login's order (#710 7b §2: the verdict is acted on only while it is the latest).
pub async fn ibkr_check_taken<T: Transport, C: crate::engine::Clock + ?Sized>(session: &crate::venue::ibkr::Session<'_, T, C>) -> (IbkrVerdict, Option<crate::venue::ibkr_account::Taken>) {
    let (answer, taken) = match session.lock().await {
        Ok(held) => session.accounts(&held, None).await,
        Err(e) => (Err(e), None),
    };
    (ibkr_verdict(&answer), taken)
}

/// The IBKR key check of `credentials` (made under `producer`) through `client` to `base`, as a Validity. The check has a
/// login of its own: an LST minted for credentials being checked is never kept for another.
/// #710 7b §2: with the read's place in its login's order (`reads`: where it is numbered).
pub(crate) async fn ibkr_validity(base: &str, client: reqwest::Client, credentials: &crate::crypto::Credentials, producer: &crate::engine::model::CredentialVersion,
                                  reads: Option<crate::venue::ibkr_account::Reads>) -> (Validity, Option<crate::venue::ibkr_account::Taken>) {
    let failure = |text: String| Validity::Pending(Diagnostic { text, status: None, body: String::new(), refusal: false, shown: None });
    let Some(material) = credentials.ibkr.as_deref() else { return (failure("the IBKR connection is incomplete".into()), None) };
    let login = match crate::venue::ibkr::Login::new(material.clone(), producer.clone()) {
        Ok(login) => std::sync::Arc::new(login),
        // Session#initialize raises on DH params or keys that do not parse: 2.x's StandardError, no status.
        Err(_) => return (Validity::PendingActivation, None),
    };
    let transport = crate::venue::http::ReqwestTransport::ibkr(client, login.clone()).with_sensitive_values(credentials.redaction_values.clone());
    let session = crate::venue::ibkr::Session::new(&transport, login, &crate::engine::SystemClock).with_base(base).with_reads(reads);
    let (verdict, taken) = ibkr_check_taken(&session).await;
    (match verdict {
        IbkrVerdict::Account(account) => Validity::Account(account),
        IbkrVerdict::PendingActivation => Validity::PendingActivation,
        IbkrVerdict::Incorrect(why) => { crate::engine::log(&format!("[Interactive Brokers] API key validation: {why}")); Validity::Incorrect }
        IbkrVerdict::Failure(text) => failure(credentials.venue_text(&text)),
    }, taken)
}

/// The key check of `venue` (an exchanges.type this module ports) for a key of `kind`, sent through `client` to `base`.
pub async fn check(venue: &str, base: &str, client: reqwest::Client, credentials: &crate::crypto::Credentials, kind: i64) -> Validity {
    check_identified(venue, base, client, credentials, kind).await.0
}

/// `check`, and for a correct key of a venue with a confirmed account id (crate::identity::VENUES) what its identity read
/// came to (D-ACCOUNT-ID-READ: one more signed read on KuCoin and Binance, D-BYBIT-IDENTITY-READ on Bybit, D-MEXC-IDENTITY-READ
/// on MEXC; Binance.US's is its check's own account read, Coinbase's its permission read).
/// None: no read was made.
pub async fn check_identified(venue: &str, base: &str, client: reqwest::Client, credentials: &crate::crypto::Credentials, kind: i64)
                              -> (Validity, Option<crate::identity::Observed>) {
    let (validity, observed, _) = check_identified_captured(venue, base, client, credentials, kind, None).await;
    (validity, observed)
}

pub(crate) async fn check_identified_captured(venue: &str, base: &str, client: reqwest::Client, credentials: &crate::crypto::Credentials, kind: i64,
                                              version: Option<&crate::engine::model::CredentialVersion>)
                                              -> (Validity, Option<crate::identity::Observed>, Option<crate::venue::okx::OkxRegion>) {
    use crate::venue::http::ReqwestTransport;
    let (venue_type, mut observed, mut okx_region) = (venue, None, None);
    let redaction = credentials.redaction_values.clone();
    use crate::venue::registry::KeyCheck;
    let scheme = crate::venue::registry::row(venue).and_then(|r| r.key_check);
    // IBKR's is checked through its validation handle (`ValidationHandle::check_via`), which knows the credential version.
    if scheme == Some(KeyCheck::Ibkr) { return (Validity::Pending(Diagnostic { text: "IBKR keys are checked through their handle".into(), status: None, body: String::new(), refusal: false, shown: None }), None, None); }
    let (answer, verdict) = if scheme == Some(KeyCheck::Kraken) {
        let transport = ReqwestTransport::new(client, credentials.key.clone(), credentials.secret.clone()).kraken().with_sensitive_values(redaction);
        // GetApiKeyInfo's `result.apiKey` is the key itself, so `settle` replaces the whole answer: the verdict is read from
        // the answer as it came, before that scrub. A failure's text, read from the raw answer, is scrubbed the same way.
        let read = |status: u16, body: &str| kraken_verdict(kind, &Ok(HttpResponse { status, body: body.into() }));
        match transport.send_observed(&kraken_request(base), &read).await {
            Ok((answer, verdict)) => (Ok(answer), match verdict { Verdict::Failure(text) => Verdict::Failure(transport.redact_diagnostic(&text)), other => other }),
            Err(error) => { let verdict = kraken_verdict(kind, &Err(error.clone())); (Err(error), verdict) }
        }
    } else if scheme == Some(KeyCheck::Kucoin) {
        let passphrase = credentials.passphrase.clone().unwrap_or_default();
        let transport = ReqwestTransport::kucoin(client, credentials.key.clone(), credentials.secret.clone(), passphrase).with_sensitive_values(redaction);
        let request = kucoin_request(base, kind);
        let answer = transport.send(&request).await;
        let verdict = if kind == 2 { kucoin_read_verdict(&answer, request.method, request.url().as_str()) }
                      else { kucoin_verdict(kind, &answer, request.method, request.url().as_str()) };
        // D-KUCOIN-HF-MODE: a key 2.x's check judges correct is then read for its account mode; an unknown mode is a
        // failure. UTA r1.9: a trading or read key it does not judge correct is read once too, and only a Unified
        // account changes the outcome (the classic probe does not decide there); any other mode or a failed read keeps
        // 2.x's verdict. An incorrect key stays incorrect: the mode read is authenticated.
        use crate::venue::kucoin_account::AccountMode;
        let mut mode = None;
        if let Some(version) = version {
            let resolver = crate::venue::kucoin_account::Resolver::shared();
            resolver.invalidate(base, version.id);
            if verdict == Verdict::Valid(true) {
                match resolver.resolve(&transport, base, version).await.value {
                    Err(e) => return (Validity::Pending(Diagnostic { text: e.message(), status: None, body: String::new(), refusal: true, shown: None }), None, None),
                    Ok(d) => mode = Some(d.mode),
                }
            } else if kind != 1 {
                mode = resolver.resolve(&transport, base, version).await.value.ok().map(|d| d.mode).filter(|m| *m == AccountMode::Uta);
            }
        }
        let verdict = if mode == Some(AccountMode::Uta) && kind != 1 { Verdict::Valid(true) } else { verdict };
        // A trading key needs KuCoin's Spot permission on HF and its Unified permission on UTA.
        let needs = match mode { Some(AccountMode::ClassicHf) if kind == 0 => Some("Spot"), Some(AccountMode::Uta) if kind == 0 => Some("Unified"), _ => None };
        let verdict = if let (Verdict::Valid(true), Some(needs)) = (&verdict, needs) {
            // The identity read's one answer gives both, read before the transport scrubs a body that echoes the key.
            let request = crate::identity::request(venue, &transport, base, &credentials.secret).expect("KuCoin has an identity read");
            let read = transport.send_observed(&request, &|status, body| (crate::identity::kucoin_answer(status, body), holds_permission(status, body, needs))).await;
            let (identity, holds) = read.map_or((crate::identity::Observed::Failed("transport".into()), None), |(_, read)| read);
            observed = Some(identity);
            match holds {
                Some(true) => verdict,
                Some(false) => Verdict::Permissions { missing: vec![needs.into()], forbidden: vec![] },
                None => Verdict::Failure(format!("KuCoin did not say whether this key holds the {needs} permission")),
            }
        } else {
            if verdict == Verdict::Valid(true) { observed = crate::identity::read(venue, &transport, base, &credentials.secret).await; }
            verdict
        };
        (answer, verdict)
    } else if scheme == Some(KeyCheck::Bitvavo) {
        let transport = ReqwestTransport::bitvavo(client, credentials.key.clone(), credentials.secret.clone()).with_sensitive_values(redaction);
        let venue = crate::venue::bitvavo::BitvavoVenue::new(transport.clone(), base);
        bitvavo_check(&transport, &venue, kind).await
    } else if scheme == Some(KeyCheck::Bitget) {
        let passphrase = credentials.passphrase.clone().unwrap_or_default();
        let transport = ReqwestTransport::bitget(client, credentials.key.clone(), credentials.secret.clone(), passphrase).with_sensitive_values(redaction);
        let venue = crate::venue::bitget::BitgetVenue::new(transport.clone(), base);
        bitget_check(&transport, &venue, kind).await
    } else if scheme == Some(KeyCheck::Mexc) {
        let transport = ReqwestTransport::mexc(client, credentials.key.clone(), credentials.secret.clone()).with_sensitive_values(redaction);
        let venue = crate::venue::mexc::MexcVenue::new(transport.clone(), base, &credentials.secret);
        let (answer, verdict, probe) = mexc_check_identified(&transport, &venue, kind, kind == 2).await;
        // #710 slice 9 (D-MEXC-IDENTITY-READ): a key the check judges correct is read once more, for its UID. A probe MEXC
        // refused with one of its definite refusal codes (G4) is the key's own answer; a transient one (a 503) reads nothing.
        if verdict == Verdict::Valid(true) { observed = crate::identity::read(venue_type, &transport, base, &credentials.secret).await; }
        else if let Some(probe @ crate::identity::Observed::Failed(code)) = &probe {
            if crate::identity::definite_failure(venue_type, code) { observed = Some(probe.clone()); }
        }
        (answer, verdict)
    } else if scheme == Some(KeyCheck::BinanceUs) {
        let transport = ReqwestTransport::binance(client, credentials.key.clone(), credentials.secret.clone()).with_sensitive_values(redaction);
        let venue = crate::venue::binance::BinanceVenue::new(transport.clone(), base, &credentials.secret);
        let (answer, verdict, identity) = binance_us_check_identified(&transport, &venue, kind, kind == 2).await;
        // #710 7a rule S2: an account read that named its account is recorded whatever the probe after it answered.
        if verdict == Verdict::Valid(true) || matches!(identity, crate::identity::Observed::Read(_)) { observed = Some(identity); }
        (answer, verdict)
    } else if scheme == Some(KeyCheck::Coinbase) {
        let transport = ReqwestTransport::coinbase(client, credentials.key.clone(), credentials.secret.clone()).with_sensitive_values(redaction);
        // #710 slice 9: the permission read is the identity read; what it stated is kept whatever the check concludes.
        let (answer, verdict, identity) = coinbase_check_identified(&transport, base, kind, std::time::Duration::from_secs(1)).await;
        observed = Some(identity);
        (answer, verdict)
    } else if scheme == Some(KeyCheck::Hyperliquid) {
        let transport = ReqwestTransport::hyperliquid(client, credentials.key.clone(), credentials.secret.clone()).with_sensitive_values(redaction);
        let venue = crate::venue::hyperliquid::HyperliquidVenue::new(transport.clone(), base, &credentials.key);
        hyperliquid_check(&venue, &transport, &credentials.key, &credentials.secret, kind).await
    } else if scheme == Some(KeyCheck::Gemini) {
        let transport = ReqwestTransport::gemini(client, credentials.key.clone(), credentials.secret.clone()).with_sensitive_values(redaction);
        let request = gemini_request(base, kind);
        let answer = transport.send(&request).await;
        let url = request.url();
        let verdict = if kind == 2 { gemini_read_verdict(&answer, url.as_str()) } else { gemini_verdict(kind, &answer, url.as_str()) };
        (answer, verdict)
    } else if scheme == Some(KeyCheck::Bybit) {
        let transport = ReqwestTransport::bybit(client, credentials.key.clone(), credentials.secret.clone()).with_sensitive_values(redaction);
        let venue = crate::venue::bybit::BybitVenue::new(transport.clone(), base);
        let (answer, verdict, probe) = bybit_check_identified(&transport, &venue, kind).await;
        // #710 slice 9 (D-BYBIT-IDENTITY-READ): a key the check judges correct is read once more, for its UID. A probe Bybit
        // refused with one of its definite refusal codes (G4) is the key's own answer; a transient one (10006) reads nothing.
        if verdict == Verdict::Valid(true) { observed = crate::identity::read(venue_type, &transport, base, &credentials.secret).await; }
        else if let Some(probe @ crate::identity::Observed::Failed(code)) = &probe {
            if crate::identity::definite_failure(venue_type, code) { observed = Some(probe.clone()); }
        }
        (answer, verdict)
    } else if scheme == Some(KeyCheck::Bitrue) {
        let transport = ReqwestTransport::bitrue(client, credentials.key.clone(), credentials.secret.clone()).with_sensitive_values(redaction);
        let venue = crate::venue::bitrue::BitrueVenue::new(transport.clone(), base, &credentials.secret);
        bitrue_check(&transport, &venue, kind, kind == 2).await
    } else if scheme == Some(KeyCheck::Okx) {
        let passphrase = credentials.passphrase.clone().unwrap_or_default();
        let transport = ReqwestTransport::okx(client, credentials.key.clone(), credentials.secret.clone(), passphrase).with_sensitive_values(redaction);
        // PLAN-okx-eea D2: the EEA host after the global one; a test's server stands in for both.
        let eea = if base == crate::venue::okx::URL { crate::venue::okx::EEA_URL } else { base };
        // A stored key is asked on its own host first; new material (Global by default) is found global-first.
        let checked = okx_check(&transport, base, eea, kind, credentials.okx_region).await;
        let said = match &checked.answer {
            _ if checked.authenticated => "authenticated".to_string(),
            Ok(r) => crate::venue::http::diagnostic(Some(r.status), &r.body),
            Err(_) => crate::venue::http::diagnostic(None, ""),
        };
        crate::engine::log(&format!("[OKX] API key check on host {}: {}", checked.host.label(), crate::venue::http::logged(transport.redact_diagnostic(&said),||match &checked.answer { Ok(r) => transport.redact_diagnostic(&crate::venue::http::summary(Some(r.status), &r.body)), Err(_) => crate::venue::http::summary(None, "") })));
        okx_region = checked.region();
        (checked.answer, checked.verdict)
    } else if scheme == Some(KeyCheck::Bingx) {
        let transport = ReqwestTransport::bingx(client, credentials.key.clone(), credentials.secret.clone()).with_sensitive_values(redaction);
        let venue = crate::venue::bingx::BingxVenue::new(transport.clone(), base, &credentials.secret);
        bingx_check(&transport, &venue, kind, kind == 2).await
    } else {
        let transport = ReqwestTransport::binance(client, credentials.key.clone(), credentials.secret.clone()).with_sensitive_values(redaction);
        let venue = crate::venue::binance::BinanceVenue::new(transport.clone(), base, &credentials.secret);
        let request = binance_request(&venue, transport.now());
        let answer = transport.send(&request).await;
        let verdict = binance_verdict(kind, kind == 2, &answer, request.url().as_str());
        if verdict == Verdict::Valid(true) { observed = crate::identity::read(venue_type, &transport, base, &credentials.secret).await; }
        (answer, verdict)
    };
    let (status, body) = answer.as_ref().map_or((None, String::new()), |response| (Some(response.status), response.body.clone()));
    let body = credentials.venue_text(&body);
    let validity = match verdict {
        Verdict::Failure(text) => Verdict::Failure(credentials.venue_text(&text)),
        other => other,
    }.validity(status, &body);
    let validity = match validity {
        Validity::Pending(mut d) if scheme == Some(KeyCheck::Kraken) && d.shown.is_none() => { d.shown = kraken_cause(&d.text); Validity::Pending(d) }
        other => other,
    };
    (validity, observed, okx_region)
}

/// What the user reads for a Kraken key check with no verdict, in plain words, when its answer names a known cause (the
/// errors `kraken_verdict` joins, or its own reading of an answer with no permission list); None leaves the generic line.
/// https://docs.kraken.com/exchange/guides/general/errors
pub fn kraken_cause(text: &str) -> Option<String> {
    // The errors as `kraken_verdict` joins them, or a non-2xx answer's body that carries them (`"error":["…"]`).
    let has = |code: &str| text.split(", ").any(|e| e == code) || text.contains(&format!("\"{code}\""));
    let key = if has("EGeneral:Permission denied") { "kraken_refused" }
        else if has("EAPI:Invalid nonce") { "kraken_nonce" }
        else if has("EGeneral:Temporary lockout") { "kraken_lockout" }
        else if has("EService:Unavailable") || has("EService:Busy") { "kraken_busy" }
        else { return None };
    Some(format!("{}{key}", super::keys::SHOWN))
}

/// Whether the locale has `key` itself or a list under it, no fallback (`I18n.exists?(key, locale:, fallback: false)`).
pub fn exists_in(locale: &str, key: &str) -> bool {
    let full = format!("{locale}.{key}");
    let nested = format!("{full}.");
    i18n::all().iter().any(|(name, _)| *name == full || name.starts_with(&nested))
}

/// BotHelper#api_key_instructions_key.
fn instructions_key(name_id: &str, kind: i64) -> String {
    match kind {
        1 => format!("withdrawal_api.{name_id}.instructions"),
        2 if exists_in(i18n::DEFAULT, &format!("read_only_api.{name_id}.instructions")) => format!("read_only_api.{name_id}.instructions"),
        _ => format!("bot.api.{name_id}.instructions"),
    }
}

/// BotHelper#api_key_permission_label: a flag in the words of the steps it is listed in, in the locale those steps render in.
fn permission_label(locale: &str, name_id: &str, kind: i64, flag: &str) -> String {
    let steps = if exists_in(locale, &instructions_key(name_id, kind)) { locale } else { i18n::DEFAULT };
    i18n::text_chain(steps, &[format!("api_key_permissions.{name_id}.{}", flag.replace('-', "_"))], &[]).unwrap_or_else(|| flag.to_string())
}

/// BotHelper#api_key_permission_message: what the key lacks, what it must not hold, and what to do.
pub fn permission_message(locale: &str, name_id: &str, exchange: &str, kind: i64, missing: &[String], forbidden: &[String]) -> String {
    let labels = |flags: &[String]| flags.iter().map(|flag| permission_label(locale, name_id, kind, flag)).collect::<Vec<_>>().join(", ");
    let mut parts = vec![];
    if !missing.is_empty() { parts.push(i18n::text(locale, "errors.api_key_missing_permissions", &[("permissions", i18n::Arg::Text(&labels(missing)))])); }
    if !forbidden.is_empty() { parts.push(i18n::text(locale, "errors.api_key_forbidden_permissions", &[("permissions", i18n::Arg::Text(&labels(forbidden)))])); }
    parts.push(i18n::text(locale, "errors.api_key_update_permissions", &[("exchange", i18n::Arg::Text(exchange))]));
    parts.join(" ")
}

/// BotHelper#whitelist_ip_html_for: the host of the venue's proxy (ExchangeProxy.for), the IP its keys are bound to, or the
/// fallback words when the install talks to the venue directly.
pub fn whitelist_ip_html(locale: &str, proxy: Option<&str>) -> String {
    match proxy.and_then(|url| reqwest::Url::parse(url).ok()).and_then(|url| url.host_str().map(str::to_string)) {
        Some(host) => format!("<code>{host}</code>"),
        None => i18n::t(locale, "bot.api.whitelist_ip_fallback_html", &[]),
    }
}

/// BotHelper#render_instructions_from(prefix, exchange): the walkthrough `prefix.<name_id>.instructions` as the locale has it
/// (English when the locale has none), a paragraph when it is one line, else the steps as a list whose second level is
/// numbered and deeper ones bulleted. `None` when no locale has it.
pub fn instructions_html(locale: &str, prefix: &str, name_id: &str, exchange_name: &str, whitelist_ip: &str) -> Option<String> {
    let key = format!("{prefix}.{name_id}.instructions");
    let locale = if exists_in(locale, &key) { locale } else if exists_in(i18n::DEFAULT, &key) { i18n::DEFAULT } else { return None };
    let leaf = |path: &str| i18n::all().iter().find(|(name, _)| *name == format!("{locale}.{path}")).map(|(_, text)| *text);
    let text = |raw: &str| raw.replace("%{exchange_link}", exchange_name).replace("%{whitelist_ip}", whitelist_ip);
    if let Some(line) = leaf(&key) { return Some(format!("<p>{}</p>", text(line))); }
    fn steps(path: &str, level: usize, leaf: &dyn Fn(&str) -> Option<&'static str>, text: &dyn Fn(&str) -> String) -> String {
        let mut out = String::new();
        for index in 0.. {
            let item = format!("{path}.{index}");
            let Some(line) = leaf(&format!("{item}.text_html")) else { break };
            out.push_str("<li>");
            out.push_str(&text(line));
            let nested = steps(&format!("{item}.sub_instructions"), level + 1, leaf, text);
            if !nested.is_empty() {
                let tag = if level == 1 { "ol" } else { "ul" };
                out.push_str(&format!("<{tag}>{nested}</{tag}>"));
            }
            out.push_str("</li>");
        }
        out
    }
    Some(format!("<ol class=\"set-api__list\">{}</ol>", steps(&key, 1, &leaf, &text)))
}

/// Coinbase's flag verdict. Only 401 is an invalid key; other failures remain inconclusive.
pub fn coinbase_verdict(kind:i64, answer:&Result<HttpResponse,TransportError>, url:&str)->Verdict {
    let response=match answer {Err(e)=>return Verdict::Failure(transport(e)),Ok(r)=>r};
    if response.status==401{return Verdict::Valid(false);}
    if !(200..300).contains(&response.status){return Verdict::Failure(raised(response,"GET",url));}
    let Ok(Value::Object(p))=serde_json::from_str::<Value>(&response.body)else{return Verdict::Failure("Coinbase sent an unreadable answer to the key check".into())};
    let flag=|k:&str|p.get(k).and_then(Value::as_bool);
    Verdict::Valid(flag("can_view")==Some(true) && if kind==1 {flag("can_transfer")==Some(true)&&flag("can_trade")==Some(false)}else{flag("can_trade")==Some(true)&&flag("can_transfer")==Some(false)})
}
/// Trading and withdrawal: at most three total permission reads, retrying only HTTP 500.
/// Read-only: fresh permission read for portfolio_uuid, then breakdown, without retry or a flag verdict.
pub async fn coinbase_check<T:Transport>(transport:&T,base:&str,kind:i64,pause:std::time::Duration)->(Result<HttpResponse,TransportError>,Verdict){
    let (answer,verdict,_)=coinbase_check_identified(transport,base,kind,pause).await;
    (answer,verdict)
}
/// `coinbase_check`, with what its last permission read states of the key's portfolio (`portfolio_uuid`, #710 slice 9),
/// taken from that answer as it arrived, before the breakdown read replaces it, and kept whatever the breakdown answers.
/// No extra request: the read is the check's own.
pub async fn coinbase_check_identified<T:Transport>(transport:&T,base:&str,kind:i64,pause:std::time::Duration)
                                                   ->(Result<HttpResponse,TransportError>,Verdict,crate::identity::Observed){
    use crate::identity::Observed;
    let request=|path:&str|HttpRequest{method:"GET",base:base.into(),path:path.into(),query:vec![],body:None,not_after:None};
    let r=request(crate::venue::coinbase::PERMISSIONS);
    let permissions=||async{match transport.send_observed(&r,&crate::identity::coinbase_answer).await{
        Ok((response,observed))=>(Ok(response),observed),Err(e)=>(Err(e),Observed::Failed("transport".into()))}};
    let (mut answer,mut observed)=permissions().await;
    if kind!=2{
        for _ in 1..3{if !matches!(&answer,Ok(r)if r.status==500){break;}
            if !pause.is_zero(){tokio::time::sleep(pause).await;}(answer,observed)=permissions().await;}
        let verdict=coinbase_verdict(kind,&answer,r.url().as_str());return(answer,verdict,observed);
    }
    let failure=|answer:&Result<HttpResponse,TransportError>,url:&str|match answer{
        Err(e)=>Some(Verdict::Failure(self::transport(e))),
        Ok(r)if !(200..300).contains(&r.status)=>Some(Verdict::Failure(raised(r,"GET",url))),_=>None};
    if let Some(v)=failure(&answer,r.url().as_str()){return(answer,v,observed);}
    let parsed=answer.as_ref().ok().and_then(|r|serde_json::from_str::<Value>(&r.body).ok());
    let Some(Value::Object(p))=parsed else{return(answer,Verdict::Failure("Coinbase sent an unreadable answer to the key check".into()),observed)};
    let uuid=p.get("portfolio_uuid").and_then(Value::as_str).unwrap_or("");
    let r=request(&format!("/api/v3/brokerage/portfolios/{uuid}"));answer=transport.send(&r).await;
    let verdict=failure(&answer,r.url().as_str()).unwrap_or_else(||{
        let parsed=answer.as_ref().ok().and_then(|r|serde_json::from_str::<Value>(&r.body).ok());
        if parsed.as_ref().is_some_and(|p|p["breakdown"]["spot_positions"].is_array()){Verdict::Valid(true)}else{Verdict::Failure("Coinbase sent an unreadable answer to the key check".into())}
    });(answer,verdict,observed)
}
/// Why OKX refused a key check (PLAN-okx-eea D5): shown to the user as `text`, never OKX's own words.
#[derive(Clone, Debug, PartialEq)]
pub enum OkxCause {
    /// 50119 on the host that decided: a key neither host knows (US/AU keys, or a wrong one).
    Region,
    /// 50101: a demo-trading key.
    Demo,
    /// 50110: the request's IP is not on the key's list; the IP OKX named, when its message has one.
    IpNotTrusted(Option<std::net::IpAddr>),
    /// A trading key of an account in a mode `tdMode=cash` does not trade (acctLv 3 or 4).
    Mode,
}
impl OkxCause {
    /// The refusal reason `keys::refusal_text` translates: `SHOWN`, the `errors.` key, and for an untrusted IP the parsed
    /// address after `\u{1}`.
    pub fn reason(&self) -> String {
        let key = match self { Self::Region => "okx_region", Self::Demo => "okx_demo", Self::IpNotTrusted(_) => "okx_ip_not_trusted", Self::Mode => "okx_mode" };
        let ip = match self { Self::IpNotTrusted(Some(ip)) => format!("\u{1}{ip}"), _ => String::new() };
        format!("{}{key}{ip}", super::keys::SHOWN)
    }
    /// The English sentence (logs and diagnostics); the user reads it in their language.
    pub fn text(&self) -> String { okx_refusal("en", &self.reason()).unwrap_or_default() }
}
/// An OKX refusal reason (`OkxCause::reason`) or a Kraken cause (`kraken_cause`) in `locale`; None for any other reason. Only an address that parses as one is
/// shown.
pub fn okx_refusal(locale: &str, reason: &str) -> Option<String> {
    let cause = reason.strip_prefix(super::keys::SHOWN)?;
    let (key, ip) = cause.split_once('\u{1}').map_or((cause, None), |(key, ip)| (key, ip.parse::<std::net::IpAddr>().ok()));
    if matches!(key, "kraken_refused" | "kraken_nonce" | "kraken_lockout" | "kraken_busy") { return Some(i18n::text(locale, &format!("errors.{key}"), &[])); }
    if !matches!(key, "okx_region" | "okx_demo" | "okx_ip_not_trusted" | "okx_mode") { return None; }
    let ip = ip.map_or_else(|| i18n::text(locale, "errors.okx_ip_unknown_address", &[]), |ip| ip.to_string());
    Some(i18n::text(locale, &format!("errors.{key}"), &[("ip", i18n::Arg::Text(&ip))]))
}

/// The first word of OKX's 50110 message that is an IP address: only the parsed address is ever shown.
fn okx_ip(msg: &str) -> Option<std::net::IpAddr> {
    msg.split_whitespace().find_map(|w| w.trim_matches(|c: char| !(c.is_ascii_hexdigit() || c == '.' || c == ':')).parse().ok())
}

/// One OKX key check: the last answer, its verdict, the host that decided it, and whether that host authenticated the key
/// (HTTP 2xx, code "0" and a readable config): only then is `host` the key's region.
pub struct OkxChecked { pub answer: Result<HttpResponse, TransportError>, pub verdict: Verdict, pub host: crate::venue::okx::OkxRegion, pub authenticated: bool }
impl OkxChecked {
    pub fn region(&self) -> Option<crate::venue::okx::OkxRegion> { self.authenticated.then_some(self.host) }
}

/// PLAN-okx D11, PLAN-okx-eea D2: GET /api/v5/account/config on the global host `base`, then, only when it answers 50119
/// (the key's region is another host: what the global host answers an EEA key), the same on `eea`. The
/// host that answered decides: the EEA host's failures are its own, never the global one's. A reading key needs only a
/// readable config; a trading key `trade` in `perm` and the account in Spot or Futures mode (`acctLv` 1/2; 3/4 is the mode
/// message, anything else an unreadable config). 50111/50113/50105/50114 are an invalid key; 50119 neither host knows;
/// 50101 a demo key; 50110 an untrusted IP; anything else (timestamp, throttle, 5xx, transport) no verdict.
/// `first`: the host asked first — a stored key's own region on revalidation (an EEA key asks EEA, then global on 50119), Global for new material.
pub async fn okx_check<T: Transport>(transport: &T, base: &str, eea: &str, kind: i64, first: crate::venue::okx::OkxRegion) -> OkxChecked {
    use crate::venue::okx::OkxRegion::{Eea, Global};
    let (first, then) = if first == Eea { ((eea, Eea), (base, Global)) } else { ((base, Global), (eea, Eea)) };
    let ask = |base: &str| HttpRequest { method: "GET", base: base.into(), path: crate::venue::okx::CONFIG_PATH.into(), query: vec![], body: None, not_after: None };
    let request = ask(first.0);
    let answer = transport.send(&request).await;
    let (verdict, authenticated, code) = okx_verdict(&answer, kind, request.url().as_str());
    if authenticated || code != "50119" { return OkxChecked { answer, verdict, host: first.1, authenticated }; }
    let request = ask(then.0);
    let answer = transport.send(&request).await;
    let (verdict, authenticated, _) = okx_verdict(&answer, kind, request.url().as_str());
    OkxChecked { answer, verdict, host: then.1, authenticated }
}

/// One host's answer to the config read: its verdict, whether it authenticated the key, and OKX's code ("" for none).
fn okx_verdict(answer: &Result<HttpResponse, TransportError>, kind: i64, url: &str) -> (Verdict, bool, String) {
    let response = match answer { Ok(r) => r, Err(e) => return (Verdict::Failure(transport(e)), false, String::new()) };
    let ok = (200..300).contains(&response.status);
    // A throttle or a server error is no verdict whatever its body says, and no reason to ask the other host.
    if response.status == 429 || response.status >= 500 { return (Verdict::Failure(raised(response, "GET", url)), false, String::new()); }
    let Ok(body) = serde_json::from_str::<Value>(&response.body) else {
        return (Verdict::Failure(if ok { "OKX sent an unreadable answer to the key check".into() } else { raised(response, "GET", url) }), false, String::new());
    };
    let code = body["code"].as_str().unwrap_or_default().to_string();
    if code != "0" {
        let verdict = match code.as_str() {
            "50119" => Verdict::Okx(OkxCause::Region),
            "50101" => Verdict::Okx(OkxCause::Demo),
            "50110" => Verdict::Okx(OkxCause::IpNotTrusted(body["msg"].as_str().and_then(okx_ip))),
            "50111" | "50113" | "50105" | "50114" => Verdict::Valid(false),
            _ => Verdict::Failure(crate::venue::okx::api_error(&body)),
        };
        return (verdict, false, code);
    }
    if !ok { return (Verdict::Failure(raised(response, "GET", url)), false, code); }
    let Some(config) = body["data"].as_array().and_then(|rows| rows.first()).filter(|c| c["perm"].is_string()) else {
        return (Verdict::Failure("OKX sent an unreadable answer to the key check".into()), false, code);
    };
    if kind == 2 { return (Verdict::Valid(true), true, code); }
    let perm = config["perm"].as_str().unwrap_or_default();
    if !perm.split(',').any(|p| p.trim() == "trade") { return (Verdict::Permissions { missing: vec!["trade".into()], forbidden: vec![] }, true, code); }
    match config["acctLv"].as_str() {
        Some("1" | "2") => (Verdict::Valid(true), true, code),
        Some("3" | "4") => (Verdict::Okx(OkxCause::Mode), true, code),
        // An unreadable config authenticates nothing: a stored host stays as it is.
        _ => (Verdict::Failure("OKX sent an unreadable account configuration".into()), false, code),
    }
}

/// BingX probes order 0 for trading and reads balances for withdrawal/read-only keys.
pub async fn bingx_check<T: Transport>(transport: &T, venue: &crate::venue::bingx::BingxVenue<T>, kind: i64, reading: bool) -> (Result<HttpResponse, TransportError>, Verdict) {
    use crate::venue::bingx::{ACCOUNT_PATH, CANCEL_PATH};
    let (method,path,q) = if reading || kind == 1 { ("GET",ACCOUNT_PATH,vec![]) }
        else { ("POST",CANCEL_PATH,vec![("symbol","BTC-USDT".into()),("orderId","0".into())]) };
    let request = venue.signed(method,path,q,transport.now());
    let answer = transport.send(&request).await;
    let result = bitget_result(&answer,method,request.url().as_str());
    let value = match &result { Ok(v) => v.clone(), Err(e) => serde_json::from_str::<Value>(e).ok() };
    let code = value.as_ref().and_then(crate::venue::bingx::code);
    let msg = value.as_ref().and_then(|v| v["msg"].as_str()).unwrap_or_default();
    let invalid = |m: &str| crate::engine::venue_rules::BINGX.is_invalid_key(&[m.into()]);
    let verdict = if reading {
        let failure = match &result {
            Err(e) => crate::venue::binance::error_message(e),
            Ok(Some(v)) if code.unwrap_or(0) == 0 => {
                if v["data"]["balances"].is_array() { return (answer,Verdict::Valid(true)); }
                return (answer,Verdict::Failure("BingX sent balances it cannot read".into()));
            }
            Ok(Some(_)) => msg.into(),
            _ => return (answer,Verdict::Failure("BingX sent an unreadable answer".into())),
        };
        if invalid(&failure) { Verdict::Valid(false) } else { Verdict::Failure(failure) }
    } else if code == Some(0) || (kind != 1 && code == Some(100404) && msg.to_lowercase().contains("order")) {
        Verdict::Valid(true)
    } else if matches!(code,Some(100413 | 100004)) || invalid(msg) { Verdict::Valid(false) }
    else { match result {
        Err(e) => Verdict::Failure(e),
        Ok(_) => Verdict::Failure(if msg.is_empty() { format!("BingX answered code {}",inspect(value.as_ref().and_then(|v| v.get("code")))) } else { msg.into() }),
    }};
    (answer, verdict)
}
