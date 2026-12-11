//! 2.x's rack-attack rules for the pages this crate serves: per-address limits in fixed
//! 60-second windows aligned to the clock, kept in memory, and rack-attack's plain-text 429.
use super::Config;
use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, Method, Response, StatusCode};
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Mutex, PoisonError};
use subtle::ConstantTimeEq;

const PERIOD: i64 = 60;

/// (rule name, route path, requests allowed per window). POST only, as in 2.x.
pub const RULES: [(&str, &str, u32); 2] = [("users/login", "/login", 10), ("users/verify_two_factor", "/verify_two_factor", 5)];

/// 2.x's three rack-attack OAuth rules: (rule name, method, route path, requests allowed per window).
/// Each is pinned by a `throttle_` scenario of tests/oauth.rs.
pub const OAUTH_RULES: [(&str, &str, &str, u32); 3] =
    [("oauth/register", "POST", "/oauth/register", 5), ("oauth/token", "POST", "/oauth/token", 20), ("oauth/authorize", "GET", "/oauth/authorize", 10)];

/// The addresses counted at once. An address costs about a hundred bytes, so this is some ten
/// megabytes at most. When it is reached, an address not yet counted is refused until the minute
/// ends, instead of being let through uncounted: a flood of addresses buys no free attempts.
pub const MAX_TRACKED: usize = 100_000;

/// The clock minute being counted, and (rule, address) -> requests seen in it.
#[derive(Default)]
struct Windows {
    window: i64,
    seen: HashMap<(&'static str, String), u32>,
}

#[derive(Default)]
pub struct Limiter {
    windows: Mutex<Windows>,
}

impl Limiter {
    /// Counts this request. `Some(seconds)` when it is over its rule's limit: the `retry-after` value.
    /// `method` is the one in effect after `_method` (Rack::MethodOverride runs before rack-attack).
    pub fn hit(&self, method: &Method, route_path: &str, address: &str, now: DateTime<Utc>) -> Option<i64> {
        let route_path=route_path.split('.').next().unwrap_or(route_path);
        let (rule, _, limit) = RULES.iter().filter(|_| method == Method::POST).copied()
            .chain([("users/confirmation","/confirmation",5),("users/registration","/signup",5),("setup","/setup",5),("csp-report","/csp-report",30),("jobs","/jobs",10)].into_iter().filter(|_|method==Method::POST))
            .chain([("users/password","/password",5)].into_iter().filter(|_|matches!(*method,Method::POST|Method::PATCH|Method::PUT)))
            .chain(OAUTH_RULES.iter().filter(|(_, limited, _, _)| method.as_str() == *limited).map(|&(rule, _, path, limit)| (rule, path, limit)))
            .find(|(_, path, _)| *path == route_path)?;
        self.count(rule,limit,address,now)
    }

    /// Rack::Attack setup/token: any input on GET/HEAD counts, a bare form read stays free.
    pub fn setup_token(&self,method:&Method,route_path:&str,address:&str,now:DateTime<Utc>,carries_input:bool)->Option<i64>{
        if matches!(*method,Method::GET|Method::HEAD) && route_path.split('.').next()==Some("/setup") && carries_input {
            self.count("setup/token",5,address,now)
        }else{None}
    }
    /// The desktop's `GET /desktop/sign_in` (PLAN-B6-3 §2.2): desktop only, so no other platform's answers change.
    pub fn desktop_sign_in(&self, address: &str, now: DateTime<Utc>) -> Option<i64> {
        self.count("desktop/sign_in", super::desktop::SIGN_IN_LIMIT, address, now)
    }
    fn count(&self,rule:&'static str,limit:u32,address:&str,now:DateTime<Utc>)->Option<i64>{
        let epoch = now.timestamp();
        let window = epoch.div_euclid(PERIOD);
        let retry_after = PERIOD - epoch.rem_euclid(PERIOD);
        let mut windows = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
        if windows.window != window {
            // Once a minute, not on every request: an earlier minute's counts can never count again.
            windows.seen.clear();
            windows.window = window;
        }
        let key = (rule, address.to_string());
        if windows.seen.len() >= MAX_TRACKED && !windows.seen.contains_key(&key) {
            return Some(retry_after);
        }
        let seen = windows.seen.entry(key).or_insert(0);
        *seen = seen.saturating_add(1);
        (*seen > limit).then_some(retry_after)
    }

    /// How many (rule, address) pairs are being counted.
    pub fn tracked(&self) -> usize {
        self.windows.lock().unwrap_or_else(PoisonError::into_inner).seen.len()
    }
}

/// Rack::Attack.throttled_responder: the same sentence whatever tripped, in the default locale.
pub fn throttled(retry_after: i64) -> Response<Body> {
    let mut response = Response::new(Body::from(format!("{}\n", super::i18n::text(super::i18n::DEFAULT, "errors.throttled", &[]))));
    *response.status_mut() = StatusCode::TOO_MANY_REQUESTS;
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(retry_after));
    response.extensions_mut().insert(super::headers::BelowControllers);
    response
}

/// ActionDispatch::RemoteIp::TRUSTED_PROXIES: loopback, private and link-local ranges.
fn trusted(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 127 || o[0] == 10 || (o[0] == 172 && (16..=31).contains(&o[1])) || (o[0] == 192 && o[1] == 168) || (o[0] == 169 && o[1] == 254)
        }
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            v6.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
    }
}

/// The entries of a forwarding header, as Rack splits it: on commas, spaces and tabs.
fn entries(header: Option<&str>) -> impl DoubleEndedIterator<Item = &str> {
    header.unwrap_or("").split([',', ' ', '\t']).filter(|entry| !entry.is_empty())
}

/// The address in one entry. In X-Forwarded-For (`authority`) Rack accepts what a proxy may write
/// for its peer: `ip`, `ip:port`, `[v6]`, `[v6]:port`, and a bare IPv6 address
/// (Rack::Request::Helpers#forwarded_for: wrap_ipv6, then split_authority). In Client-Ip 2.x
/// accepts an address only. An IPv4-mapped IPv6 address is the IPv4 address it carries.
fn address(entry: &str, authority: bool) -> Option<IpAddr> {
    let port = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let host = match entry.strip_prefix('[') {
        Some(bracketed) if authority => {
            let (host, after) = bracketed.split_once(']')?;
            (after.is_empty() || after.strip_prefix(':').is_some_and(port)).then_some(host)?
        }
        None if authority && entry.matches(':').count() == 1 => entry.split_once(':').filter(|(_, after)| port(after))?.0,
        _ => entry,
    };
    host.parse::<IpAddr>().ok().map(|ip| ip.to_canonical())
}

/// The client's address behind a proxy. The walk starts at the peer and goes through
/// X-Forwarded-For right to left, then Client-Ip right to left, for as long as each hop is a trusted
/// proxy; the first address that is not one is the client. When every hop is a trusted proxy the
/// furthest one is taken. This is ActionDispatch::RemoteIp#calculate_ip (spoofing check off, as
/// 2.x sets it) with two changes, both where 2.x can be told an address:
/// - 2.x's rack-attack now also ignores headers from an untrusted peer (#499); such a peer is the client;
/// - 2.x drops an entry it cannot read and goes on to the one before it, which only the caller
///   wrote. Here the walk ends at an entry it cannot read, and the answer is the last trusted hop.
///
/// Rack's `Forwarded` header is not read.
pub fn remote_ip(peer: Option<IpAddr>, forwarded_for: Option<&str>, client_ip: Option<&str>) -> Option<IpAddr> {
    if let Some(peer) = peer.filter(|ip| !trusted(ip)) {
        return Some(peer);
    }
    let mut last_trusted = peer;
    let hops = entries(forwarded_for).rev().map(|entry| address(entry, true)).chain(entries(client_ip).rev().map(|entry| address(entry, false)));
    for hop in hops {
        match hop {
            Some(ip) if trusted(&ip) => last_trusted = Some(ip),
            Some(ip) => return Some(ip),
            None => break,
        }
    }
    last_trusted
}

/// Rack::Attack.client_ip: the peer address, unless the deployment says a proxy in front writes the
/// forwarded-for header (BEHIND_PROXY, else the same signal as FORCE_SSL), and then `remote_ip`. Never empty: a throttle
/// with no key would not count at all.
pub fn client_key(config: &Config, headers: &HeaderMap, peer: Option<IpAddr>) -> String {
    // Every line of a header, in the order sent, as one list (what Puma hands Rack). A proxy that
    // appends a line of its own leaves the caller's first: the first line alone is the caller's word.
    let (forwarded_for, client_ip) = (super::joined(headers, "x-forwarded-for"), super::joined(headers, "client-ip"));
    let peer = peer.map(|ip| ip.to_canonical()); // an IPv4 peer on a dual-stack socket arrives as ::ffff:a.b.c.d
    let ip = if config.behind_proxy { remote_ip(peer, forwarded_for.as_deref(), client_ip.as_deref()) } else { peer };
    let ip = edge_client(config, headers).or(ip);
    ip.map_or_else(|| "unattributed".to_string(), |ip| ip.to_string())
}

/// D-CLOUDFLARE-CLIENT-IP: behind Cloudflare the hop that reaches the proxy in front is an edge, so
/// without this every visitor counts as the edge that carried the request: one edge's visitors share
/// a limit, and a client spread over several edges gets the limit once per edge. The client is the
/// one address in CF-Connecting-IP, believed only when the request also carries CLOUDFLARE_EDGE_SECRET
/// in X-Edge-Secret, which a rule on the deployment's own zone writes over whatever the caller sent.
/// A Cloudflare source address alone proves nothing: another zone's Worker or Spectrum app reaches the
/// origin from the same ranges and can send any CF-Connecting-IP it likes.
fn edge_client(config: &Config, headers: &HeaderMap) -> Option<IpAddr> {
    let secret = config.edge_secret.as_deref()?;
    let single = |name: &str| { let mut lines = headers.get_all(name).iter(); lines.next().filter(|_| lines.next().is_none()) };
    if !bool::from(single("x-edge-secret")?.as_bytes().ct_eq(secret.as_bytes())) { return None }
    single("cf-connecting-ip")?.to_str().ok()?.trim().parse::<IpAddr>().ok().map(|ip| ip.to_canonical())
}
