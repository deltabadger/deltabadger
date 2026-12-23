//! The HTTP layer beneath the in-app venue clients (Alpaca): reqwest for real requests, and a scripted transport that
//! replays recorded bodies (tests and the parity harness). A transport failure says whether the request can have
//! reached the venue; the placement protocol depends on that split.
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::time::Duration;

/// Client::OPTIONS: open 5 s, read 30 s, write 10 s. reqwest has no write timeout, so the whole request is capped at
/// their sum: nothing this client sends can reach the venue later than TOTAL_TIMEOUT after the send began.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const READ_TIMEOUT: Duration = Duration::from_secs(30);
pub const TOTAL_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Clone, Debug, PartialEq)]
pub struct HttpRequest {
    pub method: &'static str,
    /// Scheme and host, e.g. "https://paper-api.alpaca.markets".
    pub base: String,
    pub path: String,
    pub query: Vec<(&'static str, String)>,
    pub body: Option<Value>,
    /// The latest moment this request may still be in flight (the intent's `at` + send window + request budget), carried
    /// from the order intent so a process suspended after the freshness check cannot start a fresh 45 s request on resume.
    /// `None` for reads. ScriptedTransport ignores it (its replies are instantaneous).
    pub not_after: Option<DateTime<Utc>>,
}

impl HttpRequest {
    /// The URL as Faraday sends and prints it: query values form-encoded, so "BTC/USD" is "BTC%2FUSD".
    pub fn url(&self) -> reqwest::Url {
        let u = format!("{}{}", self.base, self.path);
        let parsed = if self.query.is_empty() { reqwest::Url::parse(&u) } else { reqwest::Url::parse_with_params(&u, &self.query) };
        parsed.unwrap_or_else(|e| panic!("{u} is not a URL: {e}"))
    }
}

/// "METHOD /path?k=v&k=v", the query sorted and not encoded: how both parity harnesses name a request
/// (the recording harness's ScriptedDataApi.key builds the same).
pub fn request_key(r: &HttpRequest) -> String {
    let mut q: Vec<String> = r.query.iter().map(|(k, v)| format!("{k}={v}")).collect();
    q.sort();
    if q.is_empty() { format!("{} {}", r.method, r.path) } else { format!("{} {}?{}", r.method, r.path, q.join("&")) }
}

#[derive(Clone, Debug, PartialEq)]
pub struct HttpResponse { pub status: u16, pub body: String }

#[derive(Clone, Debug, PartialEq)]
pub enum TransportError {
    /// Provably never transmitted: refused, DNS, connect timeout, TLS handshake (Client.pre_transmission?).
    NotSent(String),
    /// May have reached the venue: a timeout or a lost connection after the request was written.
    MaybeSent(String),
    /// A failure Client.network_failure returns as a Failure instead of raising (it is not retried): a TLS certificate or
    /// protocol failure, or a local permission refusal. Both happen while connecting, so nothing was sent.
    Permanent(String),
}

/// The most a response body may hold unless the caller states less (`Transport::send_limited`): far above any order,
/// quote or account answer, so no existing caller meets it.
pub const MAX_BODY: usize = 16 * 1024 * 1024;

fn over_limit(limit: usize) -> TransportError { TransportError::MaybeSent(format!("the response body is over {limit} bytes")) }

pub trait Transport {
    fn producer(&self)->Option<crate::engine::model::CredentialVersion>{None}
    fn redact_diagnostic(&self,text:&str)->String{text.to_string()}
    /// The moment a request signed now is stamped with (Binance's `timestamp`), read just before it is sent: the transport's
    /// own clock, the one that also bounds a placement's send (`not_after`). A scripted transport reads the system clock.
    fn now(&self) -> DateTime<Utc> { Utc::now() }
    /// The clock an order's send deadline is checked against after an adapter's own pre-send read (PLAN-A9 O4 r1 §1):
    /// `now`. None where replies take no time and no clock was set (a scripted transport left unset, as it ignores
    /// `not_after`), so no deadline can pass during its reads.
    fn deadline_clock(&self) -> Option<DateTime<Utc>> { Some(self.now()) }
    async fn send(&self, req: &HttpRequest) -> Result<HttpResponse, TransportError>;
    /// `send`, refusing a response body over `limit` bytes. The real transport stops reading at the limit; a transport
    /// that has the whole answer in hand (the scripted one, a test wrapper) is checked after the fact.
    async fn send_limited(&self, req: &HttpRequest, limit: usize) -> Result<HttpResponse, TransportError> {
        let resp = self.send(req).await?;
        if resp.body.len() > limit { Err(over_limit(limit)) } else { Ok(resp) }
    }
    /// `send`, with `observe` run over the answer as it arrived: the account-identity read (crate::identity) takes its one
    /// field here, before the production transport scrubs a body that echoes a credential. The answer is then returned
    /// as `send` returns it.
    async fn send_observed<O>(&self, req: &HttpRequest, observe: &(dyn Fn(u16, &str) -> O + Sync)) -> Result<(HttpResponse, O), TransportError> {
        let resp = self.send(req).await?;
        let observed = observe(resp.status, &resp.body);
        Ok((resp, observed))
    }
    /// `send`, with the answer's Content-Type ("" when it had none), for a client that parses by it as Faraday's json
    /// middleware does (venue::ibkr). `None`: this transport cannot tell, and the answer is read as JSON.
    async fn send_typed(&self, req: &HttpRequest) -> Result<(HttpResponse, Option<String>), TransportError> {
        Ok((self.send(req).await?, None))
    }
    /// The gate a request to `base` passes (`venue::gate`): Binance's shared weight, for the transport that reads its
    /// answers' headers. None: this transport counts nothing, and nothing waits.
    fn gate(&self, _base: &str) -> Option<std::sync::Arc<super::gate::Gate>> { None }
}

#[derive(Debug, PartialEq)]
pub enum DecodeError {
    /// A bare number outside the venue caps: serde would turn it into 0.0 (1e-350), ±Inf or an error (1e400), or round it.
    OutOfRange(String),
    /// Not JSON at all.
    NotJson,
}

/// Every identified venue value is decoded here. Order readers may first retain RawValue tokens to exclude rows with
/// no identity, without interpreting their numbers. serde_json otherwise reads a bare JSON number as an
/// f64, so `1e-350` would arrive as 0.0 before any cap could see it. The raw text is scanned first: every bare number
/// (string contents skipped, escapes honoured) must be within the venue caps (v2::VENUE_MAX_EXPONENT for the effective
/// exponent, mantissa included; v2::VENUE_MAX_DIGITS significant digits), or the whole answer is unreadable.
pub fn decode_json(body: &str) -> Result<Value, DecodeError> {
    let b = body.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' { i += if b[i] == b'\\' { 2 } else { 1 }; }
                i += 1;
            }
            b'-' | b'0'..=b'9' => {
                let start = i;
                while i < b.len() && matches!(b[i], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E') { i += 1; }
                number_in_caps(&body[start..i])?;
            }
            _ => i += 1,
        }
    }
    serde_json::from_str(body).map_err(|_| DecodeError::NotJson)
}

/// Over borrowed slices only: a hostile token of any length costs no allocation, and its diagnostic quotes a short prefix.
fn number_in_caps(token: &str) -> Result<(), DecodeError> {
    use crate::v2::{VENUE_MAX_DIGITS, VENUE_MAX_EXPONENT};
    // The scanner only takes ASCII bytes into a token, so any byte index is a char boundary.
    let bad = || DecodeError::OutOfRange(format!("unreadable number {}{} ({} characters) in the venue's answer",
        &token[..token.len().min(32)], if token.len() > 32 { "…" } else { "" }, token.len()));
    let t = token.strip_prefix('-').unwrap_or(token);
    let (mantissa, exp) = t.split_once(['e', 'E']).unwrap_or((t, "0"));
    let exp = i128::from(exp.parse::<i64>().map_err(|_| bad())?);
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = || int.bytes().chain(frac.bytes());
    if int.is_empty() || !digits().all(|d| d.is_ascii_digit()) { return Err(bad()); }
    let Some(first) = digits().position(|d| d != b'0') else { return Ok(()) }; // a true zero
    let last = int.len() + frac.len() - 1 - digits().rev().position(|d| d != b'0').unwrap_or(0);
    let exponent = int.len() as i128 - 1 - first as i128 + exp; // the most significant digit's power of ten
    if (last - first + 1) as i64 > VENUE_MAX_DIGITS || exponent.abs() > i128::from(VENUE_MAX_EXPONENT) { return Err(bad()); }
    Ok(())
}

pub fn client() -> reqwest::Client { client_with(CONNECT_TIMEOUT, READ_TIMEOUT, TOTAL_TIMEOUT) }

pub fn client_with(connect: Duration, read: Duration, total: Duration) -> reqwest::Client {
    builder(connect, read, total).build().expect("a static reqwest configuration builds")
}

/// ExchangeProxy.for(name), for every proxied venue (Binance, Binance.US, Kraken): AppConfig `proxy_<name>` when present,
/// else ENV `PROXY_<NAME>` when present (2.x's `presence`: a blank value is none). `app_config` is the decrypted AppConfig
/// value, read when the venue's client is built.
pub fn proxy_for(name: &str, app_config: Option<String>, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let present = |v: Option<String>| v.filter(|v| !crate::v2::blank(v));
    present(app_config).or_else(|| present(env(&format!("PROXY_{}", name.to_uppercase()))))
}

/// `client`, sent through `proxy` (ExchangeProxy.for's URL): every request goes to the proxy, never directly. A URL
/// reqwest cannot use is an error, and then nothing is sent at all.
pub fn client_via(proxy: &str) -> Result<reqwest::Client, String> {
    let proxy = reqwest::Proxy::all(proxy).map_err(|_| "the configured exchange proxy is not a usable URL".to_string())?;
    builder(CONNECT_TIMEOUT, READ_TIMEOUT, TOTAL_TIMEOUT).proxy(proxy).build().map_err(|_| "the configured exchange proxy is not a usable URL".to_string())
}

fn builder(connect: Duration, read: Duration, total: Duration) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(connect)
        .read_timeout(read)
        .timeout(total)
        // Drop idle pooled connections after 5 s: a server has likely closed an older one, and an order POST written to a
        // dead socket would fail as a spurious MaybeSent and cost a needless recovery wait.
        .pool_idle_timeout(Duration::from_secs(5))
        // 2.x's effective User-Agent: Clients::Alpaca replaces Faraday's headers, so Net::HTTP sends its default agent (the wire value below).
        .user_agent("Ruby")
        // 2.x reaches Alpaca directly (there is no PROXY_ALPACA); never pick up HTTP(S)_PROXY from the environment.
        // (`client_via` adds its one proxy after this.)
        .no_proxy()
        // Faraday has no follow-redirects middleware here: a 3xx is an answer, never a second request to another host
        // (a followed 307/308 would re-send the order elsewhere).
        .redirect(reqwest::redirect::Policy::none())
        // One call, one request: a transport retry could re-send an order and blur "never sent" into "sent twice".
        .retry(reqwest::retry::never())
}

#[derive(Clone)]
pub struct ReqwestTransport { client: reqwest::Client, key: String, secret: String, passphrase: String, refused: Option<String>, sensitive: Vec<String>, clock: std::sync::Arc<dyn crate::engine::Clock + Send + Sync>, wire: Wire, ibkr: Option<std::sync::Arc<super::ibkr::Login>> }

use super::sign::Wire;

impl ReqwestTransport {
    /// Use the same clock that creates the order deadline; production defaults to SystemClock.
    pub fn with_clock(mut self, clock: std::sync::Arc<dyn crate::engine::Clock + Send + Sync>) -> Self { self.clock = clock; self }
    /// `key`/`secret` as Clients::Alpaca sends them (`@api_key.to_s`: a missing key is an empty header).
    pub fn new(client: reqwest::Client, key: String, secret: String) -> Self { Self { client, sensitive:vec![key.clone(),secret.clone()],key, secret, passphrase: String::new(), refused: None, clock: std::sync::Arc::new(crate::engine::SystemClock), wire: Wire::Alpaca, ibkr: None } }
    /// Clients::Binance's wire.
    /// The request exactly as this transport would sign and send it, unsent. For the live withdrawal recorder's
    /// --drop-reply, which sends it itself and discards the reply; production sends go through `send`.
    pub fn signed_request(&self, r: &HttpRequest) -> reqwest::RequestBuilder {
        let keys = super::sign::Keys { key: &self.key, secret: &self.secret, passphrase: &self.passphrase, ibkr: self.ibkr.as_deref() };
        super::sign::request(self.wire, &self.client, r, keys, &*self.clock)
    }
    pub fn binance(client: reqwest::Client, key: String, secret: String) -> Self { Self { wire: Wire::Binance, ..Self::new(client, key, secret) } }
    /// Clients::Kucoin's wire: the passphrase is HMAC'd with the secret, and neither is ever sent as it is.
    pub fn kucoin(client: reqwest::Client, key: String, secret: String, passphrase: String) -> Self {
        let mut t = Self { wire: Wire::Kucoin, ..Self::new(client, key, secret) };
        if !passphrase.is_empty() { t.sensitive.push(passphrase.clone()); }
        t.passphrase = passphrase;
        t
    }
    /// Clients::Bitvavo's wire: the secret only signs and is never sent.
    pub fn bitvavo(client: reqwest::Client, key: String, secret: String) -> Self { Self { wire: Wire::Bitvavo, ..Self::new(client, key, secret) } }
    /// Bybit V5 signs the exact outgoing query or JSON bytes at send time.
    pub fn bybit(client: reqwest::Client, key: String, secret: String) -> Self { Self { wire: Wire::Bybit, ..Self::new(client, key, secret) } }

    /// Bitget signs with the secret and sends the passphrase as it is.
    pub fn bitget(client: reqwest::Client, key: String, secret: String, passphrase: String) -> Self {
        let mut t = Self { wire: Wire::Bitget, ..Self::new(client, key, secret) };
        if !passphrase.is_empty() { t.sensitive.push(passphrase.clone()); }
        t.passphrase = passphrase;
        t
    }
    /// OKX v5's wire (`sign::Wire::Okx`): the passphrase is sent as it is, so it is redacted like the key and secret.
    pub fn okx(client: reqwest::Client, key: String, secret: String, passphrase: String) -> Self {
        let mut t = Self { wire: Wire::Okx, ..Self::new(client, key, secret) };
        if !passphrase.is_empty() { t.sensitive.push(passphrase.clone()); }
        t.passphrase = passphrase;
        t
    }
    /// Clients::Gemini's wire: the secret only signs the payload and is never sent.
    pub fn gemini(client: reqwest::Client, key: String, secret: String) -> Self { Self { wire: Wire::Gemini, ..Self::new(client, key, secret) } }
    /// Clients::Mexc's wire: the key in X-MEXC-APIKEY; the secret only signs (`sign::MEXC_QUERY`).
    pub fn mexc(client: reqwest::Client, key: String, secret: String) -> Self { Self { wire: Wire::Mexc, ..Self::new(client, key, secret) } }
    /// Clients::Coinbase: normalize a pasted PEM before signing each request.
    pub fn coinbase(client: reqwest::Client, key: String, secret: String) -> Self { Self { wire: Wire::Coinbase, ..Self::new(client, key, secret.replace("\\n", "\n")) } }

    /// Clients::Hyperliquid's wire: the agent secret only signs /exchange actions.
    /// The key is a public wallet address that also appears in valid role and ledger answers.
    pub fn hyperliquid(client: reqwest::Client, key: String, secret: String) -> Self { Self { wire: Wire::Hyperliquid, sensitive: vec![secret.clone()], ..Self::new(client, key, secret) } }
    pub fn with_sensitive_values(mut self,values:Vec<String>)->Self{
        // Credential edits include the previous key here, which may be this same public wallet address.
        self.sensitive.extend(values.into_iter().filter(|value| self.wire != Wire::Hyperliquid || value != &self.key));
        self
    }
    pub fn bingx(client: reqwest::Client, key: String, secret: String) -> Self { Self { wire: Wire::Bingx, ..Self::new(client, key, secret) } }
    /// Clients::Ibkr::Session's wire: every request signed at send time from `login`'s session (venue::ibkr).
    pub fn ibkr(client: reqwest::Client, login: std::sync::Arc<super::ibkr::Login>) -> Self {
        let t = Self::new(client, login.consumer_key().into(), login.access_token_secret().into());
        Self { wire: Wire::Ibkr, sensitive: login.sensitive(), ibkr: Some(login), ..t }
    }
    pub fn bitrue(client: reqwest::Client, key: String, secret: String) -> Self { Self { wire: Wire::Bitrue, ..Self::new(client, key, secret) } }
    /// Speak Kraken's wire: Clients::Kraken's headers, form bodies and signature.
    pub fn kraken(mut self)->Self{self.wire=Wire::Kraken;self}
    /// The stderr line for a failed or unreadable answer (the "http-log" sink of script/rust/settings_r2_sinks.json).
    /// The venue's label goes in BEFORE redaction, so the whole printed line is what gets scrubbed (a relabel after the scrub
    /// could rebuild a credential). `diagnostic` is shadowed by the labelling closure so the pinned sink line stays verbatim.
    pub fn failure_line(&self, response: &HttpResponse) -> String {
        let diagnostic = |status: Option<u16>, body: &str| format!("[{}] {}", self.wire.label(), diagnostic(status, body));
        logged(self.redact_diagnostic(&diagnostic(Some(response.status),&response.body)),
               ||self.redact_diagnostic(&format!("[{}] {}",self.wire.label(),summary(Some(response.status),&response.body))))
    }
    /// Answers every request with NotSent and sends nothing (a venue this build must not reach).
    pub fn refused(reason: &str) -> Self { Self { client: client(), key: String::new(), secret: String::new(), passphrase: String::new(), refused: Some(reason.into()),sensitive:Vec::new(), clock: std::sync::Arc::new(crate::engine::SystemClock), wire: Wire::Alpaca, ibkr: None } }
}

impl Transport for ReqwestTransport {
    fn redact_diagnostic(&self,text:&str)->String{crate::crypto::scrub_known(text,&self.sensitive.iter().map(String::as_str).collect::<Vec<_>>())}
    fn now(&self) -> DateTime<Utc> { self.clock.now() }
    fn gate(&self, base: &str) -> Option<std::sync::Arc<super::gate::Gate>> { (self.wire == Wire::Binance).then(|| super::gate::of(base)) }
    async fn send(&self, r: &HttpRequest) -> Result<HttpResponse, TransportError> { self.send_limited(r, MAX_BODY).await }

    async fn send_limited(&self, r: &HttpRequest, limit: usize) -> Result<HttpResponse, TransportError> {
        Ok(self.settle(self.send_unsettled(r, limit).await?))
    }
    async fn send_typed(&self, r: &HttpRequest) -> Result<(HttpResponse, Option<String>), TransportError> {
        let (raw, content_type) = self.send_unsettled_typed(r, MAX_BODY).await?;
        Ok((self.settle(raw), Some(content_type)))
    }
    async fn send_observed<O>(&self, r: &HttpRequest, observe: &(dyn Fn(u16, &str) -> O + Sync)) -> Result<(HttpResponse, O), TransportError> {
        let raw = self.send_unsettled(r, MAX_BODY).await?;
        let observed = observe(raw.status, &raw.body);
        Ok((self.settle(raw), observed))
    }
}

impl ReqwestTransport {
    /// What an answer costs to settle, off the network: its failure line when it is one, and its body scrubbed of every
    /// known credential (`send_limited` settles each answer at once; the figures' fill settles them off the runtime's thread).
    pub fn settle(&self, mut response: HttpResponse) -> HttpResponse {
        if !(200..300).contains(&response.status) || decode_json(&response.body).is_err() {
            crate::eline!("{}", self.failure_line(&response));
        }
        response.body=self.redact_diagnostic(&response.body);
        response
    }

    /// `send_limited` without `settle`: the answer as it was read.
    pub async fn send_unsettled(&self, r: &HttpRequest, limit: usize) -> Result<HttpResponse, TransportError> {
        Ok(self.send_unsettled_typed(r, limit).await?.0)
    }

    /// `send_unsettled` with the answer's Content-Type ("" when it had none).
    async fn send_unsettled_typed(&self, r: &HttpRequest, limit: usize) -> Result<(HttpResponse, String), TransportError> {
        if let Some(reason) = &self.refused { return Err(TransportError::NotSent(reason.clone())); }
        // hyperliquid-rb's Signer cannot be built from a secret that is no private key: nothing is signed or sent.
        if self.wire == Wire::Hyperliquid && r.path == super::hyperliquid::EXCHANGE && super::signers::hyperliquid::signing_key(&self.secret).is_none() {
            return Err(TransportError::NotSent("Hyperliquid: the API secret is not an agent private key; not sent".into()));
        }
        // An IBKR request with nothing to sign it (no mint in flight, no LST) is not sent.
        if self.ibkr.as_ref().is_some_and(|login| !login.can_sign(r)) {
            return Err(TransportError::NotSent("IBKR: no live session token to sign with; not sent".into()));
        }
        // After a 429 or a 418 nothing goes to Binance until its Retry-After, whoever asks (`venue::gate`). Refused, never
        // held: a signed request carries its timestamp, so the waiting is its venue's (`BinanceVenue::admitted`).
        let gate = self.gate(&r.base);
        if let Some(refusal) = gate.as_ref().and_then(|g| g.refusal(self.clock.now())) { return Err(refusal); }
        let keys = super::sign::Keys { key: &self.key, secret: &self.secret, passphrase: &self.passphrase, ibkr: self.ibkr.as_deref() };
        let mut b = super::sign::request(self.wire, &self.client, r, keys, &*self.clock);
        if let Some(not_after) = r.not_after {
            // Use the deadline producer's clock immediately before the send: what is left of the absolute bound becomes this request's whole timeout.
            // LISTED RESIDUAL: this bounds when a send may start and how long reqwest keeps it alive, not when the bytes leave.
            // A process frozen mid-write of the order request (SIGSTOP, a VM pause) and resumed later can deliver it after
            // the absence window (placement::recover_since) has already declared it never placed. Escape hatch: the operator
            // checks the Alpaca dashboard and settles the intent with `deltabadger resolve-placement`.
            // LISTED RESIDUAL: bytes delivered later than the 20-minute absence margin (VenueRules::absence_margin_secs): a
            // kernel configured with a longer retransmission window than Linux's defaults, or a path (proxy, middlebox) that
            // buffers longer than TCP does. Escape hatch: `deltabadger resolve-placement`; before resolving "not placed" the
            // operator checks Alpaca's order list for the intent's client_order_id.
            match (not_after - self.clock.now()).to_std() {
                Ok(left) if !left.is_zero() => b = b.timeout(left.min(TOTAL_TIMEOUT)),
                _ => return Err(TransportError::NotSent(format!("past the send bound {}; not sent", not_after.to_rfc3339()))),
            }
        }
        let resp = b.send().await.map_err(classify)?;
        if let Some(gate) = gate { gate.observe_response(&r.path, &resp, self.clock.now()); }
        let content_type = resp.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
        Ok((read_limited(resp, limit).await?, content_type))
    }
}

/// 2.x's #with_rescue over a transport failure, as Exchanges::Binance and Exchanges::Kucoin read it (plan VB §1.4:
/// the one split their `call`s share; Kraken's and Alpaca's are their own). 2.x returns a transport failure as a
/// Failure, it never raises: on a placement that provably sent nothing it is a definitive refusal, a failed row as 2.x
/// writes one (Exchange#ambiguous_placement_error?: pre-transmission); one that may have sent is Ambiguous on a placement
/// and Transient on a read. `redact` scrubs the message of the transport's credentials.
pub(crate) fn transport_failure(e: TransportError, placement: bool, redact: impl Fn(String) -> String) -> super::VenueError {
    use super::VenueError;
    match e {
        TransportError::Permanent(m) => VenueError::Rejected(vec![redact(m)]),
        TransportError::NotSent(m) if placement => VenueError::Rejected(vec![redact(m)]),
        TransportError::MaybeSent(m) if placement => VenueError::Ambiguous(redact(m)),
        TransportError::NotSent(m) | TransportError::MaybeSent(m) => VenueError::Transient(redact(m)),
    }
}

/// Shared bounded chunk reader for venue and reference-data responses.
pub(crate) async fn read_limited(mut resp: reqwest::Response, limit: usize) -> Result<HttpResponse, TransportError> {
    let status = resp.status().as_u16();
    // The status line has arrived: the request was sent, so losing the body leaves the outcome open. The body is
    // read chunk by chunk and never past `limit`: a response of any size holds at most that much memory.
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| TransportError::MaybeSent(describe(&e)))? {
        if body.len() + chunk.len() > limit { return Err(over_limit(limit)); }
        body.extend_from_slice(&chunk);
    }
    Ok(HttpResponse { status, body: String::from_utf8_lossy(&body).into_owned() })
}

/// Client.network_failure's split, then Client.pre_transmission?:
/// - Permanent: only while connecting (`is_connect`, so provably before any request byte), a TLS failure other than the
///   peer closing the connection (rustls reports certificate and protocol errors as io::ErrorKind::InvalidData) or a
///   permission refusal (EACCES/EPERM → PermissionDenied). 2.x returns these as a Failure: not retried, and for a
///   placement a failed row. Outside connect they stay MaybeSent: on Linux sendmsg returns EPERM when netfilter drops a
///   packet on an established connection, possibly after request bytes went out, and a failed row would read as "absent".
/// - NotSent: `is_connect` (DNS, refusal, a connect timeout): no request byte was written.
/// - MaybeSent: anything else, as 2.x rules for unknown provenance.
pub(crate) fn classify(e: reqwest::Error) -> TransportError {
    let m = describe(&e);
    let lower = m.to_ascii_lowercase();
    let eof = lower.contains("unexpected eof") || lower.contains("end of file");
    let mut io_kind = None;
    let mut source = std::error::Error::source(&e);
    while let Some(s) = source {
        // reqwest 0.13 wraps the rustls InvalidData io::Error inside another io::Error whose own source() skips it.
        if let Some(io) = s.downcast_ref::<std::io::Error>() {
            let io = io.get_ref().and_then(|i| i.downcast_ref::<std::io::Error>()).unwrap_or(io);
            if matches!(io.kind(), std::io::ErrorKind::InvalidData | std::io::ErrorKind::PermissionDenied) { io_kind = Some(io.kind()); break; }
        }
        source = std::error::Error::source(s);
    }
    match transport_kind(io_kind, eof, e.is_connect()) {
        Kind::Permanent => TransportError::Permanent(m),
        Kind::NotSent => TransportError::NotSent(m),
        Kind::MaybeSent => TransportError::MaybeSent(m),
    }
}

#[doc(hidden)]
#[derive(Debug, PartialEq)]
pub enum Kind { Permanent, NotSent, MaybeSent }

/// The pure decision behind `classify` (reqwest::Error cannot be built in a test). `io_kind` is the innermost io error
/// kind in the source chain, `eof` whether the message says the peer closed the stream.
#[doc(hidden)]
pub fn transport_kind(io_kind: Option<std::io::ErrorKind>, eof: bool, is_connect: bool) -> Kind {
    use std::io::ErrorKind::{InvalidData, PermissionDenied};
    let permanent = match io_kind { Some(InvalidData) => !eof, Some(PermissionDenied) => true, _ => false };
    if is_connect { if permanent { Kind::Permanent } else { Kind::NotSent } } else { Kind::MaybeSent }
}

fn describe(e: &reqwest::Error) -> String {
    let mut m = e.to_string();
    let mut source = std::error::Error::source(e);
    while let Some(s) = source { m.push_str(": "); m.push_str(&s.to_string()); source = std::error::Error::source(s); }
    m
}

/// Recorded answers per "METHOD path", the same script the recording harness serves beneath Clients::Alpaca. A reply is
/// {"status", "body"} (a JSON string body is sent as raw text) or {"network": "pre_send"|"post_send"|"permanent", "message"}.
/// The last reply for a key repeats; an unscripted call panics, as the recording harness raises.
#[derive(Clone, Default)]
pub struct ScriptedTransport { s: Rc<RefCell<Scripted>> }

#[derive(Default)]
struct Scripted { now: Option<DateTime<Utc>>, replies: HashMap<String, VecDeque<Value>>, requests: Vec<HttpRequest>, last_reply: Option<Value> }

impl ScriptedTransport {
    /// Freeze the recorded venue clock alongside the replayed engine job.
    pub fn set_now(&self, now: DateTime<Utc>) { self.s.borrow_mut().now = Some(now); }
    pub fn from_script(script: &Value) -> Self {
        let t = Self::default();
        for (key, replies) in script.as_object().into_iter().flatten() {
            t.s.borrow_mut().replies.insert(key.clone(), replies.as_array().cloned().unwrap_or_default().into());
        }
        t
    }
    pub fn reply(&self, key: &str, status: u16, body: Value) -> &Self { self.push(key, serde_json::json!({ "status": status, "body": body })) }
    /// A raw body answered with `content_type`.
    pub fn reply_typed(&self, key: &str, status: u16, content_type: &str, body: &str) -> &Self { self.push(key, serde_json::json!({ "status": status, "body": body, "content_type": content_type })) }
    pub fn network(&self, key: &str, kind: &str, message: &str) -> &Self { self.push(key, serde_json::json!({ "network": kind, "message": message })) }
    fn push(&self, key: &str, reply: Value) -> &Self { self.s.borrow_mut().replies.entry(key.into()).or_default().push_back(reply); self }
    pub fn requests(&self) -> Vec<HttpRequest> { self.s.borrow().requests.clone() }
    /// The order bodies POSTed, without Rust's client_order_id: what parity compares with 2.x's wire.
    pub fn posted_orders(&self) -> Vec<Value> {
        self.s.borrow().requests.iter().filter(|r| r.method == "POST" && r.path == "/v2/orders").filter_map(|r| r.body.clone())
            .map(|mut b| { if let Value::Object(m) = &mut b { m.remove("client_order_id"); } b }).collect()
    }
}

impl Transport for ScriptedTransport {
    fn now(&self) -> DateTime<Utc> { self.s.borrow().now.unwrap_or_else(Utc::now) }
    fn deadline_clock(&self) -> Option<DateTime<Utc>> { self.s.borrow().now }
    /// A reply's "content_type" when scripted; else a JSON body answers as application/json and a string body with none.
    async fn send_typed(&self, r: &HttpRequest) -> Result<(HttpResponse, Option<String>), TransportError> {
        let resp = self.send(r).await?;
        let s = self.s.borrow();
        let last = s.last_reply.as_ref();
        let content_type = match last.and_then(|reply| reply["content_type"].as_str()) {
            Some(ct) => ct.to_string(),
            None if last.is_some_and(|reply| reply["body"].is_string()) => String::new(),
            None => "application/json".to_string(),
        };
        Ok((resp, Some(content_type)))
    }
    async fn send(&self, r: &HttpRequest) -> Result<HttpResponse, TransportError> {
        // A key with its query is answered first, then the bare path: two data-api GETs of one path differ by query.
        let full = request_key(r);
        let mut reply = {
            let mut s = self.s.borrow_mut();
            s.requests.push(r.clone());
            // Hyperliquid names reads by type and optionally coin: "POST /info l2Book @142" before "POST /info l2Book".
            let typed = r.body.as_ref().and_then(|b| b["type"].as_str().or_else(|| b["action"]["type"].as_str())).map(|t| format!("{} {} {t}", r.method, r.path));
            let coin = typed.as_ref().and_then(|t| r.body.as_ref()?.get("coin")?.as_str().map(|c| format!("{t} {c}")));
            // A form body's fields (Kraken's private calls) name a reply as a query would: "POST /0/private/Ledgers?ofs=0".
            let form = r.body.as_ref().and_then(Value::as_object).filter(|m| !m.is_empty()).map(|m| {
                let mut pairs: Vec<String> = m.iter().map(|(k, v)| format!("{k}={}", v.as_str().map_or_else(|| v.to_string(), str::to_string))).collect();
                pairs.sort();
                format!("{} {}?{}", r.method, r.path, pairs.join("&"))
            });
            // A query's coin names a reply as the recording harness names it: "GET /api/v1/historical_prices coin_id=bitcoin".
            let coin_id = r.query.iter().find(|(k, _)| *k == "coin_id").map(|(_, v)| format!("{} {} coin_id={v}", r.method, r.path));
            let key = if let Some(f) = form.filter(|f| s.replies.contains_key(f)) { f }
                else if let Some(c) = coin.filter(|c| s.replies.contains_key(c)) { c }
                else if let Some(c) = coin_id.filter(|c| s.replies.contains_key(c)) { c }
                else if s.replies.contains_key(&full) { full.clone() } else if let Some(t) = typed.filter(|t| s.replies.contains_key(t)) { t } else { format!("{} {}", r.method, r.path) };
            let q = s.replies.get_mut(&key).filter(|q| !q.is_empty()).unwrap_or_else(|| panic!("unscripted Alpaca call {key}"));
            let reply = if q.len() > 1 { q.pop_front().expect("non-empty") } else { q[0].clone() };
            s.last_reply = Some(reply.clone());
            reply
        };
        let key = full;
        // A body naming its client order id "$client_order_id" answers for the one the request asked for: a recorded answer
        // cannot know the UUID the engine generated (the grids' landed-recovery scenarios).
        if reply["body"]["client_order_id"] == "$client_order_id" {
            // In the query (Alpaca), or in the signed params a body carries (Gemini's payload).
            let asked = r.query.iter().find(|(k, _)| *k == "client_order_id").map(|(_, cl)| cl.clone())
                .or_else(|| r.body.as_ref().and_then(|b| b["client_order_id"].as_str()).map(str::to_string));
            if let Some(cl) = asked { reply["body"]["client_order_id"] = Value::String(cl); }
        }
        if reply["body"]["data"]["clientOrderID"] == "$client_order_id" {
            if let Some((_, cl)) = r.query.iter().find(|(k, _)| *k == "clientOrderID") { reply["body"]["data"]["clientOrderID"] = Value::String(cl.clone()); }
        }
        if reply["body"]["clientOrderId"] == "$client_order_id" {
            // Binance's family asks by origClientOrderId, Bitvavo by clientOrderId.
            if let Some((_, cl)) = r.query.iter().find(|(k, _)| *k == "origClientOrderId" || *k == "clientOrderId") { reply["body"]["clientOrderId"] = Value::String(cl.clone()); }
        }
        // Coinbase lists orders; the client id of a landed order is the one the preceding placement sent.
        if r.path == super::coinbase::ORDERS {
            let client = self.s.borrow().requests.iter().rev().find(|r| r.method == "POST" && r.path == super::coinbase::PLACE)
                .and_then(|r| r.body.as_ref()).and_then(|b| b["client_order_id"].as_str()).map(str::to_string);
            if let Some(client) = client {
                for order in reply["body"]["orders"].as_array_mut().into_iter().flatten() {
                    if order["client_order_id"] == "$client_order_id" { order["client_order_id"] = Value::String(client.clone()); }
                }
            }
        }
        // Bitget's orderInfo: the first order of `data`, asked for by `clientOid` in the query.
        if reply["body"]["data"][0]["clientOid"] == "$client_order_id" {
            if let Some((_, cl)) = r.query.iter().find(|(k, _)| *k == "clientOid") { reply["body"]["data"][0]["clientOid"] = Value::String(cl.clone()); }
        }
        // Hyperliquid's orderStatus by cloid: "$cloid" answers for the one asked (`oid`).
        if reply["body"]["order"]["order"]["cloid"] == "$cloid" {
            if let Some(cloid) = r.body.as_ref().and_then(|b| b["oid"].as_str()) { reply["body"]["order"]["order"]["cloid"] = Value::String(cloid.into()); }
        }
        // Bybit's realtime/history lookup returns the requested orderLinkId in result.list.
        if reply["body"]["result"]["list"][0]["orderLinkId"] == "$client_order_id" {
            if let Some((_, cl)) = r.query.iter().find(|(k, _)| *k == "orderLinkId") { reply["body"]["result"]["list"][0]["orderLinkId"] = Value::String(cl.clone()); }
        }
        let message = reply["message"].as_str().unwrap_or_default().to_string();
        match reply["network"].as_str() {
            Some("pre_send" | "pre_send_data" | "binance_pre_send" | "kucoin_pre_send" | "bitvavo_pre_send" | "gemini_pre_send" | "bitget_pre_send" | "hyperliquid_pre_send" | "kraken_pre_send") => Err(TransportError::NotSent(message)),
            // The parity harness's per-venue kind: one spelling for every venue's host.
            Some(kind) if kind.starts_with("pre_send:") => Err(TransportError::NotSent(message)),
            Some("permanent") => Err(TransportError::Permanent(message)),
            Some("post_send") => Err(TransportError::MaybeSent(message)),
            Some(other) => panic!("unknown network kind {other:?} scripted for {key}"),
            None => Ok(HttpResponse {
                status: reply["status"].as_u64().unwrap_or_else(|| panic!("scripted reply for {key} has no status: {reply}")) as u16,
                body: match &reply["body"] { Value::String(s) => s.clone(), other => other.to_string() },
            }),
        }
    }
}


/// A log line's account of a venue answer: the status and the whole reply as it came (Jan, 2026-12-23: log files carry the
/// raw information; the user reads plain language elsewhere). Every sink scrubs the finished line of known credentials,
/// then passes it through `log_line`. No venue label: the caller's line names the venue.
pub fn diagnostic(status: Option<u16>, body: &str) -> String {
    let status=match status{Some(v)=>v.to_string(),None=>"unavailable".into()};
    if body.trim().is_empty() { format!("HTTP {status}; empty body") } else { format!("HTTP {status}; {body}") }
}

/// The short account of an answer that is stored (a key's or a job's last error) and so can reach a page: its status and
/// a numeric code (1-8 ASCII digits sent as a string count: OKX, KuCoin), never the venue's text.
pub fn summary(status: Option<u16>, body: &str) -> String {
    let digits=|c:&str|(1..=8).contains(&c.len())&&c.bytes().all(|b|b.is_ascii_digit());
    let code=match serde_json::from_str::<Value>(body){
        Ok(v)=>v.get("code").and_then(|c|c.as_u64().or_else(||c.as_str().filter(|c|digits(c)).and_then(|c|c.parse().ok()))),Err(_)=>None};
    let status=match status{Some(v)=>v.to_string(),None=>"unavailable".into()};
    match code { Some(code)=>format!("HTTP {status}; code {code}; venue response diagnostic omitted"), None=>format!("HTTP {status}; venue response diagnostic omitted") }
}

/// A log line of `full` (already scrubbed): when the scrub found a credential in it and replaced it whole, the line is the
/// scrubbed `summary` instead (the status and code still say something); then `log_line`.
pub fn logged(full: String, summary: impl FnOnce() -> String) -> String {
    log_line(&if full == crate::crypto::VENUE_TEXT_REDACTED { summary() } else { full })
}

/// The longest venue account one log line carries, in bytes.
pub const LOG_LINE_LIMIT: usize = 4096;

/// A scrubbed line made fit for a log, after the scrub (a cut before it could leave a credential's prefix the scrub cannot
/// match): request signatures a reply echoes (`signature=`, `sign=`, `signed=` values, `Bearer` tokens) blanked, control
/// characters escaped so one answer stays one line, and the line cut at `LOG_LINE_LIMIT` bytes.
pub fn log_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(LOG_LINE_LIMIT + 32));
    let mut rest = text;
    'scan: while !rest.is_empty() {
        for marker in ["signature=", "sign=", "signed=", "bearer "] {
            let word = marker != "bearer ";
            if rest.get(..marker.len()).is_some_and(|head| head.eq_ignore_ascii_case(marker))
                && !(word && out.ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')) {
                out.push_str(&rest[..marker.len()]);
                out.push_str("[omitted]");
                let value = rest[marker.len()..].trim_start_matches(' ');
                // A quoted value runs to its closing quote; a bare one to the first delimiter.
                let end = match value.chars().next() {
                    // Quoted inside JSON text: `\"…\"`.
                    Some('\\') if value[1..].starts_with('"') => value[2..].find("\\\"").map_or(value.len(), |i| i + 4),
                    Some(q @ ('"' | '\'')) => value[1..].find(q).map_or(value.len(), |i| i + 2),
                    _ => value.find(|c: char| matches!(c, '&' | '"' | '\'' | ',' | ')' | '}' | ';') || c.is_whitespace()).unwrap_or(value.len()),
                };
                rest = &value[end..];
                continue 'scan;
            }
        }
        let c = rest.chars().next().expect("not empty");
        match c { '\n' => out.push_str("\\n"), '\r' => out.push_str("\\r"), '\t' => out.push_str("\\t"),
                  c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)), c => out.push(c) }
        rest = &rest[c.len_utf8()..];
    }
    if out.len() <= LOG_LINE_LIMIT { return out; }
    // The suffix counts towards the limit: at most 20 bytes ("… (" + a usize + " bytes more)" ≤ 4 + 20 + 12).
    let mut cut = LOG_LINE_LIMIT - 36;
    while !out.is_char_boundary(cut) { cut -= 1; }
    let more = out.len() - cut;
    out.truncate(cut);
    out.push_str(&format!("… ({more} bytes more)"));
    out
}
