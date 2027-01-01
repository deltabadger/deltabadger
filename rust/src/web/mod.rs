//! The web UI: server-rendered pages that match the 2.x app's, for the compiled
//! JavaScript and CSS the 2.x app ships. 2.x is the oracle: tests/pages.rs holds every page to
//! 2.x's.
//!
//! A request passes through `entry` (static files, form parsing, method override, locale prefix),
//! then the routes, wrapped by `pipeline` (session, rate limits, who is signed in, CSRF, response headers).
pub mod admin_jobs;
pub mod assets;
pub mod auth;
pub mod bearer;
pub mod bot;
pub mod bot_api;
pub mod bots;
pub mod broadcasts;
pub mod below_minimum;
pub mod cable;
pub mod desktop;
pub mod consent;
pub mod colors;
pub mod csrf;
pub mod flash;
pub mod figure;
pub mod format;
pub mod headers;
pub mod hook;
pub mod i18n;
pub mod import_api;
pub mod launchpad;
pub mod layout;
pub mod legacy;
pub mod locale;
pub mod mcp;
pub mod multipart;
pub mod oauth;
pub mod rate_limit;
pub mod refused;
pub mod rest;
pub(crate) mod rest_idempotency;
pub mod ring;
pub mod rules;
pub mod server;
pub mod session;
pub mod settings;
pub mod setup;
pub mod password;
pub mod registration;
pub mod shell;
pub mod sync_status;
pub mod timezone;
pub mod tooltip;
pub mod tracker;
pub mod string_column;
pub mod turbo;
mod user;
pub mod wizard;

use crate::crypto::{hash_password, verify_password, Cipher, EncryptionKeys};
use crate::engine::{Clock, EngineError};
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{patch, any, delete, get, post, MethodRouter};
use axum::Router;
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use rusqlite::Connection;
use sha2::Sha256;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::Semaphore;
use tower::ServiceExt;

#[derive(Debug)]
pub enum WebError {
    /// ActiveRecord::RecordInvalid: production public 422, no stored values in diagnostics.
    RecordInvalid,
    Engine(EngineError),
    /// The environment this process was started with cannot serve this install.
    Config(String),
    Template(askama::Error),
    /// A blocking task (database, bcrypt) did not finish.
    Task(String),
}
impl From<EngineError> for WebError { fn from(e: EngineError) -> Self { Self::Engine(e) } }
impl From<rusqlite::Error> for WebError { fn from(e: rusqlite::Error) -> Self { Self::Engine(EngineError::Sqlite(e)) } }
impl From<askama::Error> for WebError { fn from(e: askama::Error) -> Self { Self::Template(e) } }

/// The body of a 500 response: public/500.html, as 2.x answers an exception in production.
fn error_page() -> &'static [u8] {
    assets::find("/500.html").map_or(&b"Internal Server Error"[..], |file| file.body)
}

impl IntoResponse for WebError {
    /// A request that fails is answered and logged; it never takes the process down.
    fn into_response(self) -> Response {
        if matches!(self,Self::RecordInvalid){
            let body=assets::find("/422.html").map_or(&b"Unprocessable Content"[..],|file|file.body);
            let mut response=(StatusCode::UNPROCESSABLE_ENTITY,[(header::CONTENT_TYPE,"text/html; charset=utf-8")],body).into_response();
            response.extensions_mut().insert(headers::BelowControllers);
            return response;
        }
        crate::eline!("deltabadger: request failed: {self:?}");
        (StatusCode::INTERNAL_SERVER_ERROR, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], error_page()).into_response()
    }
}

/// 2.x's `env_boolean`: the spellings an operator may have written; anything else is no answer.
pub(crate) fn env_boolean(value: Option<String>) -> Option<bool> {
    match value?.trim().to_ascii_lowercase().as_str() {
        "1" | "t" | "true" | "y" | "yes" | "on" => Some(true),
        "0" | "f" | "false" | "n" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// An origin as a browser writes one in an `Origin` header: scheme and host in lower case, and no
/// port when it is the scheme's default. `https://Bot.Example:443` is `https://bot.example`.
pub(crate) fn canonical_origin(scheme: &str, authority: &str) -> String {
    let (scheme, authority) = (scheme.to_ascii_lowercase(), authority.to_ascii_lowercase());
    let default_port = if matches!(scheme.as_str(), "https" | "wss") { ":443" } else { ":80" };
    format!("{scheme}://{}", authority.strip_suffix(default_port).unwrap_or(&authority))
}

/// A request header as Rack's env holds it: repeated lines are one value, joined by Puma.
pub(crate) fn joined(headers: &HeaderMap, name: &str) -> Option<String> {
    let lines: Vec<&str> = headers.get_all(name).iter().filter_map(|v| v.to_str().ok()).collect();
    (!lines.is_empty()).then(|| lines.join(", "))
}

/// Rack::Request::ALLOWED_SCHEMES: what a forwarded header may name. Anything else is not read.
fn allowed_scheme(scheme: &str) -> Option<&'static str> {
    ["https", "http", "wss", "ws"].into_iter().find(|allowed| *allowed == scheme)
}

/// Rack::Utils.forwarded_values for `proto`: every `proto` of a `Forwarded` header, in order. `None`
/// when Rack reads nothing from the header: a parameter that is not by, for, host or proto.
fn forwarded_protos(header: &str) -> Option<Vec<String>> {
    let skip = |text: &str| text.trim_start_matches([' ', '\t', ';', ',']).to_string();
    let (mut rest, mut protos, mut parameters, mut escapes) = (skip(header), Vec::new(), 0, 0);
    while let Some((name, after)) = rest.split_once('=') {
        let name = name.trim().to_ascii_lowercase();
        parameters += 1;
        if parameters > 1024 || !["by", "for", "host", "proto"].contains(&name.as_str()) {
            return None;
        }
        let (value, after) = match after.strip_prefix('"') {
            // Quoted: up to the closing quote, a backslash taking the character after it as it is.
            Some(mut quoted) => {
                let mut value = String::new();
                while let Some((before, tail)) = quoted.split_once(['"', '\\']) {
                    value.push_str(before);
                    let closing = quoted.as_bytes().get(before.len()) == Some(&b'"');
                    quoted = tail;
                    if closing {
                        break;
                    }
                    escapes += 1;
                    if escapes > 1024 {
                        return None;
                    }
                    let mut characters = quoted.chars();
                    value.extend(characters.next());
                    quoted = characters.as_str();
                }
                (value, quoted)
            }
            // Unquoted: up to the next `;` or `,`, the separator left for `skip`.
            None => match after.find([';', ',']).and_then(|at| after.split_at_checked(at)) {
                Some((value, after)) => (value.trim().to_string(), after),
                None => (after.trim().to_string(), ""),
            },
        };
        if name == "proto" {
            protos.push(value);
        }
        rest = skip(after);
    }
    Some(protos)
}

pub struct Config {
    pub secret_key_base: String,
    /// `force_ssl_from_env`: FORCE_SSL, else whether APP_ROOT_URL is https. Decides `Secure` and HSTS.
    pub force_ssl: bool,
    /// `behind_proxy_from_env`: BEHIND_PROXY, else the same signal as `force_ssl`.
    pub behind_proxy: bool,
    /// CLOUDFLARE_EDGE_SECRET: the value of X-Edge-Secret that marks a request as having come through the
    /// deployment's own Cloudflare zone, so its CF-Connecting-IP names the client (rate_limit::client_key).
    pub edge_secret: Option<String>,
    /// The origin (`scheme://host[:port]`) of APP_ROOT_URL, when that is set.
    pub own_origin: Option<String>,
    /// MarketDataSettings.deltabadger_available?: a hosted install, where stock trading is always on.
    pub market_data_url: bool,
    /// MARKET_DATA_URL, MARKET_DATA_TOKEN and COINGECKO_API_KEY as the process started with them (market_data::decide).
    pub market_data_env: crate::market_data::Env,
    /// 2.x's `config.hosts`: the hosts a request may name, from ALLOWED_HOSTS. Empty when
    /// that is not set, and then every host is served, as in 2.x (`config.hosts.clear`).
    pub allowed_hosts: Vec<String>,
    /// SETUP_TOKEN as the environment has it: `None` when the variable is absent (setup is open), the value,
    /// blank included, when it is present (setup opens only for that value, and never for a blank one).
    pub setup_token: Option<String>,
    /// CLAIM_TOKEN: a platform claim code /setup redeems on its own while the install is not connected.
    pub claim_token: Option<String>,
    /// LAUNCHPAD_URL, else https://deltabadger.com: where claims are redeemed.
    pub launchpad_url: String,
    /// `AppPaths.tmp`: APP_TMP_DIR, else the install's `tmp` (2.x's app root's `tmp`; this process runs from that root).
    pub tmp_dir: std::path::PathBuf,
}

/// `config.hosts` as 2.x builds it: nothing when ALLOWED_HOSTS is
/// blank; else its comma-separated entries, each stripped (String#split drops empty entries at the
/// end, and keeps one in the middle), and then `localhost` and `127.0.0.1`.
pub fn allowed_hosts(value: Option<&str>) -> Vec<String> {
    let Some(value) = value.filter(|value| !value.trim().is_empty()) else { return Vec::new() };
    let mut entries: Vec<&str> = value.split(',').collect();
    while entries.last().is_some_and(|entry| entry.is_empty()) {
        entries.pop();
    }
    entries.into_iter().map(|entry| entry.trim_matches([' ', '\t', '\n', '\x0B', '\x0C', '\r', '\0']).to_string())
        .chain(["localhost".to_string(), "127.0.0.1".to_string()]).collect()
}

/// ActionDispatch::HostAuthorization::Permissions#allows? for one entry that is a string, which is
/// all ALLOWED_HOSTS can give: the host is the entry, in any case, and may add a port unless the
/// entry names its own; an entry that starts with a dot also takes one label in front of it.
/// (2.x builds `/\A<entry>(?::\d+)?\z/i`. The same is decided here without a pattern.)
pub fn host_allowed(entry: &str, host: &str) -> bool {
    let port = |text: &str| text.rsplit_once(':').filter(|(_, digits)| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).map(|(before, _)| before.len());
    let host = if port(entry).is_some() { host } else { port(host).map_or(host, |length| &host[..length]) };
    let Some(domain) = entry.strip_prefix('.') else { return host.eq_ignore_ascii_case(entry) };
    if host.eq_ignore_ascii_case(domain) {
        return true;
    }
    // One label of letters, digits and hyphens, and its dot.
    let label = host.len().checked_sub(domain.len() + 1).filter(|&length| length > 0);
    // The dot is looked at first: a byte that is a dot has a character boundary on either side.
    label.is_some_and(|length| host.as_bytes()[length] == b'.' && host[length + 1..].eq_ignore_ascii_case(domain)
        && host[..length].bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

/// The last entry of `X-Forwarded-Host`, as 2.x takes it (`split(/,\s?/).last`: one space after a
/// comma belongs to the comma, and empty entries at the end are dropped). `None` without the header
/// or with a blank one; `Some(None)` when it names nothing.
fn last_forwarded_host(headers: &HeaderMap) -> Option<Option<String>> {
    let hosts = joined(headers, "x-forwarded-host").filter(|hosts| !hosts.trim().is_empty())?;
    Some(hosts.split(',').map(|host| host.strip_prefix([' ', '\t']).unwrap_or(host)).rfind(|host| !host.is_empty()).map(str::to_string))
}

impl Config {
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>) -> Result<Self, WebError> {
        let present = |name: &str| env(name).filter(|v| !v.trim().is_empty());
        let secret_key_base = present("SECRET_KEY_BASE").ok_or_else(|| WebError::Config("SECRET_KEY_BASE is not set".into()))?;
        let app_root_url = present("APP_ROOT_URL");
        let force_ssl = env_boolean(env("FORCE_SSL")).unwrap_or_else(|| app_root_url.as_deref().is_some_and(|url| url.trim().to_ascii_lowercase().starts_with("https://")));
        // "https://bot.example.com/", "https://bot.example.com/path" and "https://Bot.Example.com:443" all name the origin "https://bot.example.com".
        let own_origin = app_root_url.as_deref().and_then(|url| {
            let (scheme, rest) = url.trim().split_once("://")?;
            Some(canonical_origin(scheme, rest.split(['/', '?', '#']).next().unwrap_or(rest)))
        });
        Ok(Self {
            secret_key_base,
            force_ssl,
            behind_proxy: env_boolean(env("BEHIND_PROXY")).unwrap_or(force_ssl),
            edge_secret: present("CLOUDFLARE_EDGE_SECRET"),
            own_origin,
            market_data_url: present("MARKET_DATA_URL").is_some(),
            market_data_env: crate::market_data::Env::read(env),
            allowed_hosts: allowed_hosts(env("ALLOWED_HOSTS").as_deref()),
            setup_token: env("SETUP_TOKEN"),
            claim_token: present("CLAIM_TOKEN"),
            launchpad_url: env("LAUNCHPAD_URL").unwrap_or_else(|| launchpad::DEFAULT_URL.into()),
            tmp_dir: present("APP_TMP_DIR").map_or_else(|| std::path::PathBuf::from("tmp"), std::path::PathBuf::from), // = tax::job::tmp_dir
        })
    }

    /// The scheme of a request as the 2.x app sees it in production (pinned by the `base_url`
    /// vectors of tests/web.rs), from first to last:
    /// - https when SSL is forced: ActionDispatch::AssumeSSL, which 2.x turns on with force_ssl;
    /// - Rack::Request#scheme: `X-Forwarded-Ssl: on`, then the last `proto` of `Forwarded`, then the
    ///   last entry of `X-Forwarded-Proto`, then of `X-Forwarded-Scheme`, that names an allowed scheme;
    /// - Puma's `rack.url_scheme`: https when `X-Forwarded-Proto` begins with it or
    ///   `X-Forwarded-Scheme` is it, else http.
    ///
    /// 2.x believes these headers from any peer, and so does this: they decide which `Origin` a
    /// form may come from, and a page on another site can set neither them nor its own `Origin`.
    pub fn request_scheme(&self, headers: &HeaderMap) -> &'static str {
        if self.force_ssl || joined(headers, "x-forwarded-ssl").as_deref() == Some("on") {
            return "https";
        }
        let last_allowed = |name: &str| joined(headers, name).and_then(|value| value.split([',', ' ', '\t']).rev().find_map(allowed_scheme));
        let (proto, scheme) = (joined(headers, "x-forwarded-proto"), joined(headers, "x-forwarded-scheme"));
        joined(headers, "forwarded").and_then(|header| forwarded_protos(&header)).and_then(|protos| allowed_scheme(protos.last()?))
            .or_else(|| last_allowed("x-forwarded-proto"))
            .or_else(|| last_allowed("x-forwarded-scheme"))
            .unwrap_or(if proto.is_some_and(|value| value.starts_with("https")) || scheme.as_deref() == Some("https") { "https" } else { "http" })
    }

    /// The origin a request was made to: 2.x's `request.base_url`. The scheme is `request_scheme`;
    /// the host is the last entry of `X-Forwarded-Host` when a proxy sent one, else the `Host` header
    /// (ActionDispatch::Http::URL#raw_host_with_port).
    pub fn request_origin(&self, headers: &HeaderMap) -> Option<String> {
        let forwarded = last_forwarded_host(headers);
        let host = match &forwarded {
            Some(host) => host.as_deref()?,
            None => header_text(headers, "host")?,
        };
        Some(canonical_origin(self.request_scheme(headers), host))
    }

    /// ActionDispatch::HostAuthorization, the first middleware of the 2.x app when ALLOWED_HOSTS is
    /// set: the hosts of this request that are not allowed, which are its `Host` and the last entry
    /// of its `X-Forwarded-Host`. Both are checked because 2.x builds URLs from the second when it
    /// is there. A request with any is answered by `blocked_host` and reaches nothing else.
    pub fn blocked_hosts(&self, headers: &HeaderMap) -> Vec<String> {
        if self.allowed_hosts.is_empty() {
            return Vec::new();
        }
        let allowed = |host: &str| self.allowed_hosts.iter().any(|entry| host_allowed(entry, host));
        let mut blocked = Vec::new();
        // Rack's HTTP_HOST: no header is no host, and two lines are one value that matches nothing.
        let host = joined(headers, "host");
        if !host.as_deref().is_some_and(allowed) {
            blocked.push(host.unwrap_or_default());
        }
        match last_forwarded_host(headers) {
            Some(Some(forwarded)) if !forwarded.trim().is_empty() && !allowed(&forwarded) => blocked.push(forwarded),
            // A header that names no host at all (`,`): refused, as 2.x's EmptyForwardedHost refuses it.
            Some(None) => blocked.push(String::new()),
            _ => {}
        }
        blocked
    }

    /// The origin this deployment's pages have: APP_ROOT_URL's when it is set, else the request's.
    pub fn origin(&self, headers: &HeaderMap) -> Option<String> {
        self.own_origin.clone().or_else(|| self.request_origin(headers))
    }

    /// The origins a form may be posted from: APP_ROOT_URL's, and the request's own (2.x's `request.base_url`, all
    /// 2.x compares with). D-B5-ORIGIN-HOST: APP_ROOT_URL's alone refused a browser that reached the app by another
    /// name than the configured one (Umbrel's proxy keeps the browser's Host, and users open the app at the device's
    /// address as well as at umbrel.local), where 2.x accepted it. A page on another site can set neither its Origin
    /// nor the Host it is sent to, so the request's own origin is no weaker than the configured one.
    pub fn form_origins(&self, headers: &HeaderMap) -> [Option<String>; 2] {
        [self.own_origin.clone(), self.request_origin(headers)]
    }
}

/// Keys for this crate's own cookie and signatures: HMAC-SHA256(secret_key_base, label). The labels
/// are Rust-specific, so nothing 2.x signed or encrypted is accepted here, and the reverse.
pub struct Keys {
    pub session: [u8; 32],
    pub streams: [u8; 32],
}

fn derive(secret: &str, label: &str) -> Result<[u8; 32], WebError> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(secret.as_bytes()).map_err(|e| WebError::Config(e.to_string()))?;
    mac.update(label.as_bytes());
    Ok(mac.finalize().into_bytes().into())
}

type ValidationObserver=Box<dyn FnMut(Option<crate::engine::model::CredentialVersion>)+Send>;

pub struct Inner {
    pub fx_cache: tracker::fx::Cache,
    pub figure_service: figure::service::Service,
    pub figure_source: figure::loading::Source,
    pub mcp_instructions: String,
    settings_jobs:std::sync::OnceLock<crate::jobs::Wakers>,
    pub settings_smtp:crate::mail::smtp::Env,
    settings_smtp_provider_name:String,
    /// Installation.platform, as the process started (settings/widgets/_app_update).
    pub(crate) update_platform: crate::jobs::app_update::Platform,
    /// The desktop's account, tickets and browser code (web::desktop); `None` on every other platform.
    pub(crate) desktop: Option<desktop::Desktop>,
    /// One `METHOD path status ms` line per request (`access_log`): on the desktop, and under LOG_REQUESTS=1 elsewhere.
    pub(crate) log_requests: bool,
    settings_market_provider_name:String,
    pub settings_key_hosts:crate::venue::alpaca::Hosts,
    /// Where a venue's own key check goes (the wizard's key step), by exchange type: a test server; else the registry's host.
    venue_key_urls:Vec<(&'static str,String)>,
    pub settings_key_logger:Arc<dyn settings::keys::Logger>,
    settings_validation_observer:Mutex<Option<ValidationObserver>>,
    pub settings_mailer:Arc<dyn settings::mail::Mailer>,
    /// settings::mail::ACCOUNT_MAILS_AT_ONCE deliveries in flight.
    pub account_mail_slots: Arc<Semaphore>,
    /// PLAN-710-importmem B1′: IMPORT_SLOTS imports at once (a body read, its parse and its write), one permit each.
    pub import_slots: Arc<Semaphore>,
    /// Devise's reset_password_token digests (crypto::ResetTokens), derived at startup.
    pub reset_tokens: crate::crypto::ResetTokens,
    pub config: Config,
    pub keys: Keys,
    pub cipher: Cipher,
    pub clock: Arc<dyn Clock + Send + Sync>,
    pub limiter: rate_limit::Limiter,
    pub hub: cable::Hub,
    /// Action Cable's BEAT_INTERVAL: 3 seconds. Shorter in tests.
    pub cable_ping: Duration,
    /// How often an open /cable connection is asked whether its session would still open one: 60
    /// seconds. Shorter in tests.
    pub cable_recheck: Duration,
    /// The bcrypt computations of sign-in attempts in progress: `PASSWORD_CHECKS_AT_ONCE` at a time.
    password_slots: Arc<Semaphore>,
    /// Attempts waiting for one of those slots: at most `PASSWORD_CHECKS_WAITING`.
    password_waiting: AtomicUsize,
    /// For tests: called on the blocking thread before each bcrypt computation, so a test can count
    /// them and hold one.
    password_hook: Option<PasswordHook>,
    /// Tests only: whether mail can be sent, in place of the SMTP configuration (settings::mail::set_up).
    pub(crate) mail_set_up: Option<bool>,
    /// The web side's own connection (the engine owns another).
    /// ponytail: one connection behind a mutex; a small pool if one user's requests ever queue.
    pub(crate) db: Mutex<Connection>,
    /// The Solid Queue database 2.x's jobs wait in, as startup resolved it (`with_queue_path`), read only to see a job 2.x
    /// still holds for a bot. None: not given, so a question about it is refused.
    pub queue_path: Option<std::path::PathBuf>,
    /// The wake handle of the engine in this process, once `supervisor::serve` attaches it. Empty when the app runs
    /// alone (every router test).
    engine: std::sync::OnceLock<Arc<tokio::sync::Notify>>,
    /// D-LIQUIDATION-ONE-LINE: the queue of the bot pages' one publisher (bot::live::follow), once `serve` starts it.
    live: std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<crate::engine::events::EngineEvent>>,
}

pub type PasswordHook = Arc<dyn Fn() + Send + Sync>;

/// bcrypt at cost 11 keeps a core busy for a good part of a second. Two at a time leaves the rest of
/// the blocking pool to the database work of every other request; eight more may wait (a few
/// seconds at worst), and an attempt beyond that is refused at once instead of queueing without bound.
pub const PASSWORD_CHECKS_AT_ONCE: usize = 2;
pub const PASSWORD_CHECKS_WAITING: usize = 8;

#[derive(Clone)]
pub struct App(Arc<Inner>);

impl std::ops::Deref for App {
    type Target = Inner;
    fn deref(&self) -> &Inner { &self.0 }
}

impl App {
    /// The queue bot::live::follow reads beside the engine's events: what the web asks the bot page to redraw. Once.
    pub fn attach_live(&self) -> Option<tokio::sync::mpsc::UnboundedReceiver<crate::engine::events::EngineEvent>> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.live.set(tx).ok().map(|()| rx)
    }

    /// D-LIQUIDATION-ONE-LINE: the bot page hears `event` from its one publisher, in order with the engine's. With no
    /// publisher running (an app alone, every router test) it is rendered and broadcast here, from `c` as committed.
    pub fn announce(&self, c: &Connection, event: crate::engine::events::EngineEvent) {
        if self.live.get().is_some_and(|tx| tx.send(event.clone()).is_ok()) { return; }
        match bot::live::render(c, self, &event) {
            Ok(messages) => for (stream, html) in messages { self.hub.broadcast(&stream, &html); },
            Err(e) => crate::engine::log(&format!("[web] {event:?}: the bot page broadcast could not be rendered: {e:?}")),
        }
    }

    pub fn job_notifications(&self) -> crate::jobs::notifications::Notifications {
        let app = self.clone();
        let balances = self.clone();
        crate::jobs::notifications::Notifications::new(move |stream, payload| { app.hub.broadcast(stream, payload); Ok(()) })
            .with_balances(move |key| bot::live::balances_changed(&balances, key))
    }

    /// `primary` is a connection `store::open` returned, so the install has passed `store::check`.
    pub fn new(config: Config, env: &dyn Fn(&str) -> Option<String>, primary: Connection, clock: Arc<dyn Clock + Send + Sync>) -> Result<Self, WebError> {
        assets::require()?;
        let encryption = EncryptionKeys::resolve(env, &config.secret_key_base).map_err(|e| WebError::Config(format!("{e:?}")))?;
        let keys = Keys { session: derive(&config.secret_key_base, "deltabadger rust session v1")?, streams: derive(&config.secret_key_base, "deltabadger rust turbo streams v1")? };
        let cipher = Cipher::new(&encryption);
        crate::engine::provider::bind(&primary,&cipher,env).map_err(|_| WebError::Config("index configuration reader unavailable".into()))?;
        crate::sync::balance_store::fallback(&primary)?;
        let app = Self(Arc::new(Inner {
            fx_cache: tracker::fx::Cache::default(),
            figure_service: figure::service::Service::default(), figure_source: figure::loading::Source::Live,
            mcp_instructions: mcp::instructions(&primary)?,
            settings_key_hosts:crate::venue::alpaca::Hosts::alpaca(),venue_key_urls:Vec::new(),settings_key_logger:settings::keys::logger(),settings_validation_observer:Mutex::new(None),
            settings_market_provider_name:env("MARKET_DATA_PROVIDER_NAME").or_else(||env("MARKET_DATA_URL")).unwrap_or_default(),settings_jobs:std::sync::OnceLock::new(),settings_smtp:crate::mail::smtp::Env::read(env),settings_smtp_provider_name:env("SMTP_PROVIDER_NAME").or_else(||env("SMTP_ADDRESS")).unwrap_or_default(),update_platform:crate::jobs::app_update::platform(env),desktop:desktop::Desktop::from_env(crate::jobs::app_update::platform(env),env),log_requests:log_requests(env),settings_mailer:settings::mail::live(),account_mail_slots:Arc::new(Semaphore::new(settings::mail::ACCOUNT_MAILS_AT_ONCE)),import_slots:Arc::new(Semaphore::new(IMPORT_SLOTS)),reset_tokens:crate::crypto::ResetTokens::new(&config.secret_key_base),
            config, keys, cipher, clock, limiter: rate_limit::Limiter::default(), hub: cable::Hub::default(),
            cable_ping: Duration::from_secs(3), cable_recheck: Duration::from_secs(60),
            password_slots: Arc::new(Semaphore::new(PASSWORD_CHECKS_AT_ONCE)), password_waiting: AtomicUsize::new(0), password_hook: None, mail_set_up: None,
            db: Mutex::new(primary), queue_path: None,
            engine: std::sync::OnceLock::new(), live: std::sync::OnceLock::new(),
        }));
        // Branch review r1 #10: a restart sweeps the parked uploads, so what a process killed after its outcome committed
        // left (its bytes and handles) goes without waiting for the next upload.
        { let c = app.0.db.lock().unwrap_or_else(PoisonError::into_inner); crate::tracker::import::service::sweep_now(&app, &c); }
        Ok(app)
    }

    /// For tests: the same app with other /cable intervals. Only before the app is shared.
    pub fn with_cable_timing(self, ping: Duration, recheck: Duration) -> Result<Self, WebError> {
        let mut inner = Arc::try_unwrap(self.0).map_err(|_| WebError::Config("the app is already shared".into()))?;
        (inner.cable_ping, inner.cable_recheck) = (ping, recheck);
        Ok(Self(Arc::new(inner)))
    }

    /// The queue database `store::Paths` resolved for the install this app serves.
    pub fn with_queue_path(self, path: std::path::PathBuf) -> Result<Self, WebError> {
        let mut inner = Arc::try_unwrap(self.0).map_err(|_| WebError::Config("the app is already shared".into()))?;
        inner.queue_path = Some(path);
        Ok(Self(Arc::new(inner)))
    }

    pub fn with_figure_source(self, source: figure::loading::Source) -> Result<Self, WebError> {
        let mut inner = Arc::try_unwrap(self.0).map_err(|_| WebError::Config("the app is already shared".into()))?;
        inner.figure_source = source;
        Ok(Self(Arc::new(inner)))
    }

    /// Test SMTP boundary; the account controller, transaction and message renderer remain real.
    pub fn with_settings_mailer(self,mailer:Arc<dyn settings::mail::Mailer>)->Result<Self,WebError>{
        let mut inner=Arc::try_unwrap(self.0).map_err(|_|WebError::Config("the app is already shared".into()))?;
        inner.settings_mailer=mailer;Ok(Self(Arc::new(inner)))
    }

    /// Scripted account HTTP and application logger, only before sharing the App.
    pub fn with_settings_key_boundary(self,hosts:crate::venue::alpaca::Hosts,logger:Arc<dyn settings::keys::Logger>)->Result<Self,WebError>{
        let mut inner=Arc::try_unwrap(self.0).map_err(|_|WebError::Config("the app is already shared".into()))?;
        inner.settings_key_hosts=hosts;inner.settings_key_logger=logger;Ok(Self(Arc::new(inner)))
    }

    /// For tests: the Kraken, Binance and KuCoin key checks sent to `kraken`, `binance` and `kucoin` instead. Only before sharing the App.
    pub fn with_venue_key_urls(self,kraken:&str,binance:&str,kucoin:&str)->Result<Self,WebError>{
        let mut inner=Arc::try_unwrap(self.0).map_err(|_|WebError::Config("the app is already shared".into()))?;
        inner.venue_key_urls=vec![("Exchanges::Kraken",kraken.into()),(crate::venue::binance::BINANCE,binance.into()),(crate::venue::kucoin::KUCOIN,kucoin.into())];Ok(Self(Arc::new(inner)))
    }

    /// For tests: `venue`'s key check and account reads sent to `url` instead. Only before sharing the App.
    pub fn with_venue_key_url(self,venue:&'static str,url:&str)->Result<Self,WebError>{
        let mut inner=Arc::try_unwrap(self.0).map_err(|_|WebError::Config("the app is already shared".into()))?;
        inner.venue_key_urls.push((venue,url.into()));Ok(Self(Arc::new(inner)))
    }

    /// `venue`'s URL only where a test set one (`with_venue_key_urls`).
    pub(crate) fn venue_key_url_set(&self,venue:&str)->Option<String>{
        self.venue_key_urls.iter().find(|(t,_)|*t==venue).map(|(_,u)|u.clone())
    }
    /// Where `venue`'s own key check is sent: a test's server (`with_venue_key_urls`), else the venue's host (`registry::Row::base`).
    pub(crate) fn venue_key_url(&self,venue:&str)->String{
        self.venue_key_url_set(venue)
            .unwrap_or_else(||crate::venue::registry::row(venue).map(|r|r.base).unwrap_or_default().to_string())
    }

    /// The trading host a key is validated on: its own mode's (`Urls::pick`), from the credentials that will sign the request.
    pub(crate) fn alpaca_trading_url(&self,credentials:&crate::crypto::Credentials)->String{
        crate::venue::alpaca::Urls::pick(credentials.passphrase.as_deref(),&self.settings_key_hosts).trading
    }

    #[doc(hidden)]
    pub fn set_validation_observer(&self,observer:impl FnMut(Option<crate::engine::model::CredentialVersion>)+Send+'static)->Result<(),WebError>{
        *self.settings_validation_observer.lock().map_err(|_|WebError::Config("validation observer unavailable".into()))?=Some(Box::new(observer));Ok(())
    }
    pub(crate) fn observe_validation(&self,producer:Option<crate::engine::model::CredentialVersion>)->Result<(),WebError>{
        let mut observer=self.settings_validation_observer.lock().map_err(|_|WebError::Config("validation observer unavailable".into()))?;
        if let Some(observer)=observer.as_mut(){observer(producer);}Ok(())
    }

    pub fn attach_jobs(&self,wakers:crate::jobs::Wakers)->Result<(),WebError>{if let Some(wake)=self.engine.get(){wakers.attach_engine(wake.clone());}
        self.settings_jobs.set(wakers).map_err(|_|WebError::Config("job scheduler already attached".into()))}
    pub fn job_wakers(&self)->Result<crate::jobs::Wakers,WebError>{self.settings_jobs.get().cloned().ok_or_else(||WebError::Config("job scheduler unavailable".into()))}
    pub fn now(&self) -> DateTime<Utc> { self.clock.now() }

    /// Called once, by `supervisor::serve`, before the first request is served. A second call is ignored.
    pub fn attach_engine(&self, wake: Arc<tokio::sync::Notify>) {
        if self.engine.set(wake.clone()).is_ok(){if let Some(jobs)=self.settings_jobs.get(){jobs.attach_engine(wake);}}
    }

    /// Delivery stays in the blocking writer immediately after its successful commit.
    /// What the job runner was doing now (`jobs::Snapshot`); with no runner attached, nothing.
    pub fn job_snapshot(&self) -> crate::jobs::Snapshot { self.settings_jobs.get().map(|w| w.snapshot()).unwrap_or_default() }
    pub fn claim_holds(&self, claim: &crate::jobs::Claim) -> bool { self.settings_jobs.get().is_none_or(|w| w.holds(claim)) }
    pub fn wake_claimed(&self, claim: crate::jobs::Claim) { if let Some(w) = self.settings_jobs.get() { w.wake_claimed(claim); } }

    pub fn wake_job(&self, name: &'static str, scope: &str) {
        if let Some(wake) = self.settings_jobs.get() { wake.wake(name,Some(scope),None); }
    }

    /// After a committed write the engine must act on (a bot started, stopped, deleted or archived, or its settings
    /// saved): the engine re-reads its bots now instead of within a minute. Call immediately after a successful
    /// commit inside the `db` job, so dropping the HTTP future cannot lose the wake. One permit is stored,
    /// so a call while the engine is mid-pass makes it pass again right after;
    /// wakes coalesce. With no engine attached it does nothing.
    /// Whether an engine runs beside this web (an API order waits for one; without it, it is withdrawn at once).
    pub fn engine_attached(&self) -> bool { self.engine.get().is_some() }

    pub fn wake_engine(&self) {
        if let Some(wake) = self.engine.get() {
            wake.notify_one();
        }
    }

    /// For tests: the same app with a hook before each bcrypt computation. Only before the app is shared.
    pub fn with_password_hook(self, hook: PasswordHook) -> Result<Self, WebError> {
        let mut inner = Arc::try_unwrap(self.0).map_err(|_| WebError::Config("the app is already shared".into()))?;
        inner.password_hook = Some(hook);
        Ok(Self(Arc::new(inner)))
    }

    /// Tests only, before sharing the App: mail can (or cannot) be sent, whatever SMTP says. The page grid replays 2.x
    /// recorded with mail delivered by the test adapter.
    pub fn with_mail_set_up(self, set_up: bool) -> Result<Self, WebError> {
        let mut inner = Arc::try_unwrap(self.0).map_err(|_| WebError::Config("the app is already shared".into()))?;
        inner.mail_set_up = Some(set_up);
        Ok(Self(Arc::new(inner)))
    }

    /// How many sign-in attempts are waiting for a bcrypt slot.
    pub fn password_checks_waiting(&self) -> usize {
        self.password_waiting.load(Ordering::SeqCst)
    }

    /// The one bcrypt computation of a sign-in attempt, off the runtime's thread and outside the
    /// database lock: `password` against `stored_hash`, or, with no hash (an unknown email), a hash
    /// computed and thrown away, so that both cost the same. `None` when `PASSWORD_CHECKS_WAITING`
    /// attempts are already waiting: the caller refuses the request.
    pub(crate) async fn password_check(&self, password: String, stored_hash: Option<String>) -> Result<Option<bool>, WebError> {
        self.bcrypt(move || match stored_hash {
            Some(hash) => verify_password(&password, &hash),
            // Only the work counts. Without a salt from the system there is no hash: the same failed sign-in.
            None => { let _ = hash_password(&password); false }
        }).await
    }

    /// The bcrypt hash of a new password (setup's admin account), under the same slots as `password_check`.
    /// `None` when too many are waiting; `Some(None)` when the system had no salt to give.
    pub(crate) async fn password_hash(&self, password: String) -> Result<Option<Option<String>>, WebError> {
        self.bcrypt(move || hash_password(&password).ok()).await
    }

    /// One bcrypt computation, off the runtime's thread and outside the database lock, in one of
    /// `PASSWORD_CHECKS_AT_ONCE` slots. `None` when `PASSWORD_CHECKS_WAITING` attempts are already waiting.
    async fn bcrypt<T: Send + 'static>(&self, compute: impl FnOnce() -> T + Send + 'static) -> Result<Option<T>, WebError> {
        struct Waiting<'a>(&'a AtomicUsize);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) { self.0.fetch_sub(1, Ordering::SeqCst); }
        }
        let permit = match self.password_slots.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                let ahead = self.password_waiting.fetch_add(1, Ordering::SeqCst);
                let _waiting = Waiting(&self.password_waiting); // also when this request is dropped while it waits
                if ahead >= PASSWORD_CHECKS_WAITING {
                    return Ok(None);
                }
                self.password_slots.clone().acquire_owned().await.map_err(|e| WebError::Task(e.to_string()))?
            }
        };
        let hook = self.password_hook.clone();
        // The slot goes with the computation, not with this request: a client that hangs up does not free it early.
        let work = move || {
            let _permit = permit;
            if let Some(hook) = hook { hook() }
            compute()
        };
        tokio::task::spawn_blocking(work).await.map(Some).map_err(|e| WebError::Task(e.to_string()))
    }

    /// Runs database work (and bcrypt) off the runtime's thread: rusqlite is synchronous, and a
    /// handler must not hold up the other tasks of this process, the engine loop among them.
    pub async fn db<T: Send + 'static>(&self, work: impl FnOnce(&Connection) -> Result<T, WebError> + Send + 'static) -> Result<T, WebError> {
        let app = self.clone();
        tokio::task::spawn_blocking(move || {
            let c=app.0.db.lock().unwrap_or_else(PoisonError::into_inner);let out=work(&c);
            if !c.is_autocommit(){
                c.execute_batch("ROLLBACK").map_err(|_|WebError::Config("web transaction rollback failed".into()))?;
                if out.is_ok(){return Err(WebError::Config("web left an uncommitted transaction".into()))}
            }
            out
        })
            .await
            .map_err(|e| WebError::Task(e.to_string()))?
    }
}

/// A request header as text.
pub fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// 2.x's health check, with the headers the middleware around it adds.
async fn up(State(app): State<App>) -> Response {
    let mut response = (StatusCode::OK, [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                        "<!DOCTYPE html><html><body style=\"background-color: green\"></body></html>").into_response();
    headers::policy(response.headers_mut(), &headers::new_nonce(), app.config.force_ssl);
    headers::controller_defaults(response.headers_mut(), StatusCode::OK, false);
    response
}

/// HealthCheckController#index: the liveness probe launchpad and kamal-proxy use. No session, no database.
async fn health_check() -> Response {
    (StatusCode::OK, [(header::CONTENT_TYPE, "application/json; charset=utf-8")], r#"{"health":"check"}"#).into_response()
}

/// CspReportsController: a browser posts policy violations here on its own, with no CSRF token.
/// Accepted and dropped.
/// ponytail: 2.x logs nine sanitised fields of each report; port that when the policy is enforced.
async fn csp_report(State(app): State<App>, request: Request) -> Response {
    let peer = request.extensions().get::<ConnectInfo<SocketAddr>>().map(|info| info.0.ip());
    let address = rate_limit::client_key(&app.config, request.headers(), peer);
    match app.limiter.hit(request.method(), "/csp-report", &address, app.now()) {
        Some(retry_after) => rate_limit::throttled(retry_after),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

/// A route that exists for these methods only; any other method is a page this build does not serve.
fn only(route: MethodRouter<App>) -> MethodRouter<App> {
    route.fallback(layout::not_ported)
}

/// What an OAuth client calls on its own (web::oauth). These routes are outside the pipeline: they
/// never read the session and take no CSRF token, because nothing in them acts for a signed-in
/// browser. That holds for exactly these paths and methods; any other method on them is the 501
/// (which names no query here: `layout::not_ported`).
fn oauth_api(app: App) -> Router<App> {
    Router::new()
        .route("/.well-known/oauth-authorization-server", only(get(oauth::authorization_server)))
        .route("/.well-known/oauth-protected-resource", only(get(oauth::protected_resource)))
        .route("/.well-known/{*document}", any(oauth::absent))
        .route("/oauth/register", only(post(oauth::register)))
        .route("/oauth/token", only(post(oauth::token)))
        .route("/oauth/revoke", only(post(oauth::revoke)))
        .route("/oauth/introspect", only(post(oauth::introspect)))
        .route("/oauth/token/info", only(get(oauth::token_info)))
        // D-OAUTH-NATIVE-UNSERVED: Doorkeeper's page for an out-of-band redirect URI, which no client here can be given.
        .route("/oauth/authorize/native", only(get(oauth::absent)))
        .layer(middleware::from_fn_with_state(app, oauth::api))
}

fn routes(app: App) -> Router {
    Router::new()
        .route("/", only(get(bots::home)))
        .route("/login", only(get(auth::new).post(auth::create)))
        .route("/logout", only(delete(auth::destroy)))
        .route("/verify_two_factor", only(get(auth::two_factor).post(auth::two_factor)))
        .route("/signup", only(get(registration::new).post(registration::create)))
        .route("/password/new", only(get(password::new)))
        .route("/password/edit", only(get(password::edit)))
        .route("/password", only(post(password::create).patch(password::update).put(password::update)))
        .route("/setup", only(get(setup::new).post(setup::create)))
        .route("/language", only(get(setup::language)))
        // `/setup.<format>` reaches the setup action in 2.x; any other single segment is this build's refusal.
        .route("/{page}", any(setup::formatted))
        // A26: the legacy routes 2.x still draws (web::legacy, wizard::stale).
        .route("/dashboard", only(get(legacy::dashboard)))
        .route("/cryptocurrency-dollar-cost-averaging", only(get(legacy::dca_page)))
        .route("/404", any(legacy::not_found))
        .route("/422", any(legacy::unprocessable))
        .route("/500", any(legacy::server_error))
        .route("/api/remove_invalid_keys", only(post(legacy::absent)))
        .route("/bots/{id}/show", only(post(legacy::absent)))
        .route("/bots/dca_multi_assets", only(post(wizard::stale)))
        .route("/bots/dca_indexes", only(post(wizard::stale)))
        .route("/bots/dca_indexes/confirm_settings", only(post(wizard::stale)))
        .route("/bots/dca_indexes/confirm_settings/new", only(get(wizard::stale)))
        // A26: `resources :bots` draws a create 2.x's controller never had (D-LEGACY-BOTS-CREATE-DESTROY-ABSENT).
        .route("/bots", only(get(bots::index).post(legacy::absent)))
        .route("/rules", only(get(rules::index)))
        .route("/rules/withdrawals", only(post(rules::missing)))
        .route("/rules/withdrawals/{id}", only(patch(rules::tile).delete(rules::tile)))
        .route("/rules/withdrawals/{id}/confirm_destroy", only(get(rules::confirm_destroy)))
        .route("/rules/withdrawals/pick_exchange/new", only(get(rules::step)))
        .route("/rules/withdrawals/pick_exchange", only(post(rules::step)))
        .route("/rules/withdrawals/pick_asset/new", only(get(rules::step)))
        .route("/rules/withdrawals/pick_asset", only(post(rules::step)))
        .route("/rules/withdrawals/add_api_key/new", only(get(rules::step)))
        .route("/rules/withdrawals/add_api_key", only(post(rules::step)))
        .route("/rules/withdrawals/add_address/new", only(get(rules::step)))
        .route("/rules/withdrawals/add_address", only(post(rules::step)))
        .route("/rules/withdrawals/confirm_settings/new", only(get(rules::step)))
        .route("/rules/withdrawals/confirm_settings", only(post(rules::step)))
        .route("/rules/withdrawals/confirm_settings/preview", only(post(rules::step)))

        .route("/api/api_keys",only(post(settings::keys::legacy)))
        .route("/bots/{id}/add_api_key",only(post(settings::keys::save)))
        .route("/bots/{id}/add_api_key/new",only(get(settings::keys::bot_form)))
        .route("/tracker/add_api_key",only(post(settings::keys::save)))
        .route("/tracker/add_api_key/new",only(get(settings::keys::form)))
        .route("/tracker/pick_exchange",only(post(settings::keys::pick_save)))
        .route("/tracker/pick_exchange/new",only(get(settings::keys::pick_form)))
        .route("/confirmation", only(get(settings::confirmation::show).post(settings::confirmation::create)))
        .route("/confirmation/new", only(get(settings::confirmation::new)))
        .route("/settings", only(get(settings::root)))
        .route("/settings/{*action}", only(get(settings::show).patch(settings::write).post(settings::write).delete(settings::write)))
        .route("/tracker", only(get(tracker::index::index)))
        .route("/tracker/save_export_settings", only(patch(tracker::save_export_settings)))
        .route("/tracker/fund_classifications", only(patch(tracker::fund_classifications)))
        .route("/tracker/sync", only(post(tracker::sync)))
        .route("/tracker/import", only(post(tracker::import::create)))
        .route("/tracker/import/new", only(get(tracker::import::new)))
        .route("/tracker/history_gap", only(get(tracker::gap::show)))
        .route("/tracker/tax_report", only(get(tracker::report::tax_report).post(tracker::report::tax_report_pl)))
        .route("/tracker/download_tax_report", only(get(tracker::report::download_tax_report)))
        .route("/tracker/export", only(get(tracker::export)))
        .route("/tracker/export_modal", only(get(tracker::modal::export_modal)))
        .route("/tracker/connect_market_data", only(get(tracker::modal::connect_market_data)))
        .route("/tracker/setup_coingecko", only(post(tracker::modal::setup_coingecko)))
        .route("/tracker/transactions/{id}/price", only(patch(tracker::transaction::update_price)))
        .route("/tracker/transactions/{id}/toggle_transfer", only(patch(tracker::transaction::toggle_transfer)))
        .route("/oauth/authorize", only(get(consent::new).post(consent::create).delete(consent::destroy)))
        .route("/bots/new", only(get(wizard::new)))
        .route("/bots/dca_single_assets/order", only(post(wizard::order)))
        .route("/bots/dca_single_assets/pick_buyable_asset/new", only(get(wizard::assets::new)))
        .route("/bots/dca_single_assets/pick_buyable_asset", only(post(wizard::assets::create)))
        .route("/bots/dca_single_assets/pick_buyable_asset/remove", only(post(wizard::assets::remove)))
        .route("/bots/dca_single_assets/pick_buyable_asset/advance", only(post(wizard::assets::advance)))
        .route("/bots/dca_single_assets/pick_exchange/new", only(get(wizard::exchanges::single_new)))
        .route("/bots/dca_single_assets/pick_exchange", only(post(wizard::exchanges::single_create)))
        .route("/bots/dca_multi_assets/pick_exchange/new", only(get(wizard::exchanges::multi_new)))
        .route("/bots/dca_multi_assets/pick_exchange", only(post(wizard::exchanges::multi_create)))
        .route("/bots/dca_single_assets/add_api_key/new", only(get(wizard::keys::single_new)))
        .route("/bots/dca_single_assets/add_api_key", only(post(wizard::keys::single_create)))
        .route("/bots/dca_multi_assets/add_api_key/new", only(get(wizard::keys::multi_new)))
        .route("/bots/dca_multi_assets/add_api_key", only(post(wizard::keys::multi_create)))
        .route("/bots/dca_multi_assets/pick_stock_broker/new", only(get(wizard::brokers::new)))
        .route("/bots/dca_multi_assets/pick_stock_broker", only(post(wizard::brokers::create)))
        .route("/bots/dca_multi_assets/pick_spendable_asset/new", only(get(wizard::spendable::new)))
        .route("/bots/dca_multi_assets/pick_spendable_asset", only(post(wizard::spendable::create)))
        .route("/bots/dca_indexes/setup_coingecko/new", only(get(wizard::index::setup_new)))
        .route("/bots/dca_indexes/pick_index/new", only(get(wizard::index::setup_new)))
        .route("/bots/dca_indexes/pick_index", only(post(wizard::index::pick_create)))
        .route("/bots/dca_indexes/pick_exchange/new", only(get(wizard::index::exchange_new)))
        .route("/bots/dca_indexes/pick_exchange", only(post(wizard::index::exchange_create)))
        .route("/bots/dca_indexes/add_api_key/new", only(get(wizard::keys::index_new)))
        .route("/bots/dca_indexes/add_api_key", only(post(wizard::keys::index_create)))
        .route("/bots/dca_indexes/pick_spendable_asset/new", only(get(wizard::index::quote_new)))
        .route("/bots/dca_indexes/pick_spendable_asset", only(post(wizard::index::quote_create)))
        .route("/bots/signals", only(post(wizard::signals::create)))
        .route("/bots/signals/pick_buyable_asset/new", only(get(wizard::signals::assets_new)))
        .route("/bots/signals/pick_buyable_asset", only(post(wizard::signals::assets_create)))
        .route("/bots/signals/pick_exchange/new", only(get(wizard::signals::exchange_new)))
        .route("/bots/signals/pick_exchange", only(post(wizard::signals::exchange_create)))
        .route("/bots/signals/add_api_key/new", only(get(wizard::keys::signal_new)))
        .route("/bots/signals/add_api_key", only(post(wizard::keys::signal_create)))
        .route("/bots/signals/pick_spendable_asset/new", only(get(wizard::signals::quote_new)))
        .route("/bots/signals/pick_spendable_asset", only(post(wizard::signals::quote_create)))
        .route("/bots/signals/confirm_settings/new", only(get(wizard::signals::confirm_new)))
        .route("/bots/signals/confirm_settings", only(post(wizard::signals::confirm_create)))
        .route("/bots/signals/confirm_settings/add_signal", only(post(wizard::signals::add_signal)))
        .route("/bots/signals/confirm_settings/remove_signal", only(delete(wizard::signals::remove_signal)))
        .route("/bots/signals/confirm_settings/update_signal", only(patch(wizard::signals::update_signal)))
        // The CoinGecko step's key (A17-1).
        .route("/bots/dca_indexes/setup_coingecko", only(post(wizard::index::setup_create)))
        .route("/bots/reorder", only(patch(bots::reorder)))
        .route("/bots/merge/new", only(get(bot::actions::merge_new)))
        .route("/bots/merge", only(post(bot::actions::merge_create)))
        .route("/bots/split/new", only(get(bot::actions::split_new)))
        .route("/bots/split", only(post(bot::actions::split_create)))
        // PUT is 2.x's update as much as PATCH; DELETE draws a destroy 2.x's controller never had (A26).
        .route("/bots/{id}", only(get(bot::page::show).patch(bot::actions::update).put(bot::actions::update).delete(legacy::absent)))
        .route("/bots/{id}/start", only(patch(bot::actions::start)))
        .route("/bots/{id}/start/edit", only(get(bot::actions::start_edit)))
        .route("/bots/{id}/stop", only(patch(bot::actions::stop)))
        .route("/bots/{id}/liquidation/new", only(get(bot::liquidation::new)))
        .route("/bots/{id}/liquidation", only(post(bot::liquidation::create)))
        .route("/bots/{id}/liquidation_resolutions", only(post(bot::liquidation::clear)))
        .route("/bots/{id}/redeploy", only(post(bot::redeploy::create).delete(bot::redeploy::destroy)))
        .route("/bots/{id}/rebalance_resolutions", only(post(bot::rebalance::resolve)))
        // A28-2a: the owner's answer to an order 2.x sent but never recorded.
        .route("/bots/{id}/v2_orders", only(post(bot::v2_orders::create)))
        // The owner's answer about an order whose reply was lost.
        .route("/bots/{id}/unknown_order", only(post(bot::unknown_order::answer)))
        .route("/bots/{id}/transactions/{tx}", only(delete(bot::cancel::destroy)))
        .route("/bots/{id}/export", only(post(bot::csv::export)))
        .route("/bots/{id}/import", only(post(bot::csv::import)))
        .route("/bots/{id}/redeploy_resolutions", only(post(bot::redeploy::clear)))
        .route("/bots/{id}/reverse", only(post(bot::actions::reverse)))
        .route("/bots/{id}/wash_sale_prompt/new", only(get(bot::wash::new)))
        .route("/bots/{id}/wash_sale_selling_warning", only(post(bot::wash::acknowledge)))
        .route("/bots/{id}/wash_sale_prompt", only(post(bot::wash::answer)))
        .route("/bots/{id}/custom_allocation", only(post(bot::actions::custom_allocation)))
        .route("/bots/{id}/index/new", only(get(bot::actions::index_new)))
        .route("/bots/{id}/index", only(post(bot::actions::index_create)))
        .route("/bots/{id}/index_groups/{external_id}/edit", only(get(bot::index_groups::edit)))
        .route("/bots/{id}/index_groups/{external_id}", only(patch(bot::index_groups::update)))
        .route("/bots/{id}/delete", only(delete(bot::actions::delete)))
        .route("/bots/{id}/archive", only(post(bot::actions::archive).delete(bot::actions::unarchive)))
        .route("/bots/{id}/edit", only(get(bot::actions::edit)))
        .route("/bots/{id}/delete/edit", only(get(bot::actions::delete_edit)))
        .route("/bots/{id}/archive/edit", only(get(bot::actions::archive_edit)))
        .route("/bots/{id}/start.turbo_stream", only(patch(bot::actions::start)))
        .route("/bots/{id}/stop.turbo_stream", only(patch(bot::actions::stop)))
        .route("/bots/{id}/delete.turbo_stream", only(delete(bot::actions::delete)))
        .route("/bots/{id}/archive.turbo_stream", only(post(bot::actions::archive).delete(bot::actions::unarchive)))
        .route("/bots/{id}/chart", only(get(bot::page::chart_frame)))
        .route("/bots/{id}/chart/data", only(get(bot::page::chart_data)))
        .route("/bots/{id}/bot_signals", only(post(bot::signal_write::create_rule)))
        .route("/bots/{id}/bot_signals/{rule}", only(patch(bot::signal_write::update_rule).delete(bot::signal_write::destroy_rule)))
        .route("/bots/{id}/signal_resolution", only(post(bot::signal_write::resolve)))
        .route("/bots/{id}/asset_search/edit", only(get(bot::search::edit)))
        .route("/bots/{id}/ingredients/new", only(get(bot::ingredients::new)))
        .route("/bots/{id}/ingredients", only(post(bot::ingredients::create)))
        .route("/broadcasts/metrics_update", only(post(broadcasts::metrics_update)))
        .route("/broadcasts/pnl_update", only(post(broadcasts::pnl_update)))
        .route("/broadcasts/global_pnl_update", only(post(broadcasts::global_pnl_update)))
        .route("/broadcasts/wake_dispatcher", only(post(broadcasts::wake_dispatcher)))
        .route("/broadcasts/price_limit_info_update", only(post(broadcasts::price_limit_info_update)))
        .route("/broadcasts/price_drop_limit_info_update", only(post(broadcasts::price_drop_limit_info_update)))
        .route("/broadcasts/moving_average_limit_info_update", only(post(broadcasts::moving_average_limit_info_update)))
        .route("/broadcasts/indicator_limit_info_update", only(post(broadcasts::indicator_limit_info_update)))
        .route("/broadcasts/tax_report_state", only(post(tracker::report::tax_report_state)))
        .route("/broadcasts/fetch_open_orders", only(post(broadcasts::fetch_open_orders)))
        .route("/asset_tooltip", only(get(tooltip::show)))
        // A25 (D-JOBS-RUST-VIEW): the admin's jobs page; nothing under it (D-JOBS-SUBPATHS-ABSENT).
        .route("/jobs", only(get(admin_jobs::show).post(admin_jobs::run)))
        .route("/jobs/{*rest}", any(admin_jobs::absent))
        .fallback(layout::not_ported)
        .layer(middleware::from_fn_with_state(app.clone(), pipeline))
        .merge(oauth_api(app.clone()))
        // ActionController::API: outside the session/CSRF pipeline, as in 2.x.
        .merge(rest::router())
        // HooksController (ActionController::API): outside the pipeline, as in 2.x.
        .merge(hook::router())
        // Outside the session/CSRF pipeline, as in 2.x.
        .route("/up", only(get(up)))
        .route("/health-check", only(get(health_check)))
        .route("/ui-ready", only(get(|| refused::ui_ready("app"))))
        .route("/csp-report", only(post(csp_report)))
        .route("/cable", only(get(cable::connect)))
        .with_state(app)
}

/// What `entry` learned about the request before routing.
pub struct Params {
    /// The path as requested, slashes squeezed, locale prefix included: 2.x's `request.path`.
    pub full_path: String,
    /// `full_path` with the query string: 2.x's `request.fullpath`.
    pub fullpath: String,
    /// The path the routes match: `full_path` without its locale prefix.
    pub route_path: String,
    pub path_locale: Option<&'static str>,
    pub query: Vec<(String, String)>,
    /// The fields of an `application/x-www-form-urlencoded` write body, by their literal names (`user[email]`).
    pub form: Vec<(String, String)>,
    /// A parsed JSON body; on setup routes, the 2.x-merged query/body parameter object.
    pub json: Option<serde_json::Value>,
    /// POST /tracker/import's `file` part: its raw bytes and its filename (web::multipart).
    pub upload: Option<(Vec<u8>, String)>,
    /// The multipart body's other file-valued parts, by name, with their contents (web::multipart::Parsed::file_parts).
    pub file_parts: Vec<(String, String)>,
}

impl Params {
    /// The last value of a repeated key, as Rack reads a query string.
    pub fn query(&self, name: &str) -> Option<&str> {
        self.query.iter().rfind(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    pub fn form(&self, name: &str) -> Option<&str> {
        // The last value of a repeated name, as Rack: `check_box` sends a hidden "0" and then the box's "1".
        self.form.iter().rfind(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    /// Only a scalar token is considered. Structured JSON never becomes a string token.
    pub fn authenticity_token(&self) -> Option<&str> {
        match self.json.as_ref().and_then(|v| v.get("authenticity_token")) {
            Some(value) => value.as_str(),
            None => self.form("authenticity_token"),
        }
    }

    /// `params[:locale].presence`: the path prefix, else the body field, else the query parameter.
    pub fn locale(&self) -> Option<&str> {
        self.path_locale.or_else(|| self.json.as_ref().and_then(|v| v.get("locale")).and_then(serde_json::Value::as_str))
            .or_else(|| self.form("locale")).or_else(|| self.query("locale")).filter(|v| !v.trim().is_empty())
    }
}

/// RackAttackPaths.normalize, which is also how 2.x's router reads a path: repeated slashes are one,
/// and a trailing slash is dropped.
pub fn normalize_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        if !(c == '/' && out.ends_with('/')) {
            out.push(c);
        }
    }
    if out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    out
}

fn pairs(encoded: &[u8]) -> Vec<(String, String)> {
    form_urlencoded::parse(encoded).map(|(k, v)| (k.into_owned(), v.into_owned())).collect()
}

/// Rack::MethodOverride, for an original POST: the form's `_method` field (the last of a repeated one, as Rack reads it)
/// or, with no such field, the X-HTTP-Method-Override header, upper-cased, when it is one of Rack's HTTP_METHODS. A field
/// that names no such method (empty included) leaves the request a POST and the header unread. `form` is None when Rack
/// read no form, or could not parse it (it then logs and reads the header).
pub fn method_override(form: Option<&[(String, String)]>, header: Option<&str>) -> Option<Method> {
    let field = form.and_then(|form| form.iter().rfind(|(name, _)| name == "_method")).map(|(_, value)| value.as_str());
    let method = field.or(header)?.to_ascii_uppercase();
    ["GET", "HEAD", "PUT", "POST", "DELETE", "OPTIONS", "PATCH", "LINK", "UNLINK"].contains(&method.as_str())
        .then(|| Method::from_bytes(method.as_bytes()).ok()).flatten()
}

#[derive(Clone)]
struct Entry {
    app: App,
    routes: Router,
    body_read_timeout: Duration,
}

/// HostAuthorization's DefaultResponseApp as production runs it: 403 with no body, `text/plain` to
/// an XMLHttpRequest and `text/html` to anything else, and one line in the log. Nothing else of the
/// app has seen the request: there are no other headers and no cookie.
pub fn blocked_host(headers: &HeaderMap, hosts: &[String]) -> Response {
    // The hosts are the request's own text: shortened, and escaped, before they are printed.
    let named: Vec<String> = hosts.iter().map(|host| host.chars().take(100).flat_map(char::escape_default).collect()).collect();
    crate::eline!("deltabadger: blocked hosts: {}", named.join(", "));
    let xhr = header_text(headers, "x-requested-with").is_some_and(|with| with.to_ascii_lowercase().contains("xmlhttprequest"));
    (StatusCode::FORBIDDEN, [(header::CONTENT_TYPE, if xhr { "text/plain; charset=UTF-8" } else { "text/html; charset=UTF-8" })], "").into_response()
}

/// The largest form body `entry` reads, and the most fields it may hold. A form is read before any
/// route, session or rate limit sees the request, so the bound comes first. The largest form of the
/// pages served so far is the login form: a token of 86 characters, an email, a password of at
/// most 128 and three short fields, under 1 KiB. (`/csp-report` is not a form and its body is never read.)
pub const FORM_LIMIT: usize = 64 * 1024;
pub const FORM_FIELDS: usize = 1000;
/// The same bound for the query string, which is parsed for every request: 8 KiB (the longest path
/// kept as `return_to` is 2 KiB) and as many fields as a form.
pub const QUERY_LIMIT: usize = 8 * 1024;
pub const QUERY_FIELDS: usize = FORM_FIELDS;
/// The paths whose POST may carry `application/json` instead of a form: what an OAuth client sends
/// on its own (web::oauth). The body is read under the form's limit and deadline.
pub const JSON_PATHS: [&str; 4] = ["/oauth/register", "/oauth/token", "/oauth/revoke", "/oauth/introspect"];
/// How long the whole of a form's body may take to arrive.
pub const BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// The multipart body read (POST /tracker/import, web::multipart; and POST /bots/:id/import): a file of transactions. 2.x
/// sets no bound; these follow FORM_LIMIT's. A five-year exchange export is a few MB.
pub const IMPORT_PATH: &str = "/tracker/import";
/// POST /bots/:id/import (web::bot::csv) reads its file under the same bounds (D-IMPORT-SIZE).
pub fn is_bot_import(route_path: &str) -> bool {
    route_path.strip_prefix("/bots/").and_then(|rest| rest.strip_suffix("/import")).is_some_and(|id| !id.is_empty() && !id.contains('/'))
}
pub const IMPORT_LIMIT: usize = 32 * 1024 * 1024;
pub const IMPORT_READ_TIMEOUT: Duration = Duration::from_secs(120);
/// PLAN-710-importmem B1′/E5 (D-IMPORT-BUSY): an admitted import waits this long for one of IMPORT_SLOTS before any body
/// poll; then it is answered busy. Only this wait times out: a held slot is kept until the import's worker finishes.
pub const IMPORT_SLOTS: usize = 2;
pub const IMPORT_SLOT_WAIT: Duration = Duration::from_secs(5);

/// D-IMPORT-AUTH-FIRST: the import routes read their body only for a signed-in user. For a POST, PATCH, PUT or DELETE to
/// `/tracker/import` or `/bots/:id/import`, `entry` decides from the headers alone, before any body poll, whether the
/// session cookie opens an active, signed-in user (signature, expiry, salt, the user present and active, as the pipeline
/// resolves it, and the expiry checked again once the lookup is done). An expired or salt-stale cookie never makes the
/// server read a body; a copied cookie that is still valid authenticates by design, as everywhere else in the app.
/// Anyone else's request goes on with no form fields and no file, its body unpolled: main's answer to the same request
/// with an empty form. The pipeline keeps the decision; it never selects another cookie.
#[derive(Clone)]
enum Admission {
    /// The selected cookie (its value, its expiry) and its session. The pipeline checks the account again after the read,
    /// and last of all, with a fresh clock, that this cookie is still the one selected; the handler's write checks again
    /// inside its transaction (`auth::still_signed_in`), and `finish` before it seals the session.
    /// `locale`: the user's saved locale (a busy answer's language).
    Admitted { token: String, expires_at: i64, data: Box<session::SessionData>, locale: Option<String> },
    /// The selected session as it arrived, as the account check left it (no user, CSRF secret kept), and who that makes
    /// the request: `SignedOut` or `Inactive`. A cookie that expired meanwhile (or another one now selected) opens no
    /// session at all, as on main: both are the default.
    Denied { before: Box<session::SessionData>, cleared: Box<session::SessionData>, current: auth::Current },
}

/// Whether `token` is still the cookie the request selects, by the clock as it is now.
fn still_selected(app: &App, headers: &HeaderMap, token: &str) -> bool {
    session::selected(&app.keys.session, headers, app.now()).is_some_and(|(value, _)| value == token)
}

async fn admit(app: &App, headers: &HeaderMap) -> Result<Admission, WebError> {
    let now = app.now();
    let Some((token, opened)) = session::selected(&app.keys.session, headers, now) else {
        return Ok(Admission::Denied { before: Box::default(), cleared: Box::default(), current: auth::Current::SignedOut });
    };
    let token = token.to_string();
    let session = session::Session::new(opened.data.clone());
    let current = auth::current_user(app, &session, now).await?;
    if !still_selected(app, headers, &token) {
        return Ok(Admission::Denied { before: Box::default(), cleared: Box::default(), current: auth::Current::SignedOut });
    }
    if let auth::Current::SignedIn(user) = &current {
        return Ok(Admission::Admitted { token, expires_at: opened.expires_at, data: Box::new(opened.data), locale: user.locale.clone() });
    }
    session.lock().user = None;
    let current = if let auth::Current::Inactive(reason) = current { auth::Current::Inactive(reason) } else { auth::Current::SignedOut };
    Ok(Admission::Denied { before: Box::new(opened.data), cleared: Box::new(session.snapshot()), current })
}

/// D-IMPORT-BUSY (PLAN-710-importmem E1): every import slot stayed taken through IMPORT_SLOT_WAIT. A 503 with
/// `Retry-After`, written below the session: no cookie, no flash, no redirect, so it never restores or extends a sign-in.
/// The tracker's Turbo form gets its line in the open form and its drop zone back (a fresh, empty file input, so choosing
/// the same file again fires `change`); any other request a small page in the user's language, back to where it came from.
fn busy(app: &App, headers: &HeaderMap, locale: &'static str, route_path: &str) -> Response {
    let tracker = route_path == IMPORT_PATH;
    let (content_type, body) = if tracker && turbo::accepts_stream(headers) {
        (turbo::CONTENT_TYPE, tracker::import::busy_stream(locale))
    } else {
        let back = locale::path(locale, if tracker { "/tracker" } else { route_path.strip_suffix("/import").unwrap_or("/") });
        let text = i18n::escape(&i18n::text(locale, if tracker { "tracker.import.import_busy" } else { "bot.details.stats.import_busy" }, &[]));
        ("text/html; charset=utf-8", format!("<!DOCTYPE html>\n<html lang=\"{locale}\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
            <title>{text}</title></head><body><p>{text}</p><p><a href=\"{}\">{}</a></p></body></html>\n", i18n::escape(&back), i18n::escape(&i18n::text(locale, "button.back", &[]))))
    };
    let mut response = (StatusCode::SERVICE_UNAVAILABLE, [(header::CONTENT_TYPE, content_type), (header::RETRY_AFTER, "5"), (header::CACHE_CONTROL, "no-store")], body).into_response();
    headers::policy(response.headers_mut(), &headers::new_nonce(), app.config.force_ssl);
    response
}

/// The setup gate's lookup (ApplicationController#redirect_to_setup_if_needed): whether this request goes to setup.
async fn needs_setup(app: &App, params: &Params) -> Result<bool, WebError> {
    Ok(setup::gated(params) && !app.db(setup::admin_exists).await?)
}

/// Everything that has to happen before a route is chosen:
/// - a request for a host this deployment does not allow is refused, before anything reads it;
/// - a static file is answered at once, as 2.x's static file server sits in front of the app;
/// - form bodies on POST/PATCH/PUT/DELETE are parsed under one byte/field/deadline bound;
/// - POST /tracker/import's multipart body is parsed under IMPORT_LIMIT and IMPORT_READ_TIMEOUT;
/// - only an original POST applies `_method` or X-HTTP-Method-Override, as Rack::MethodOverride does;
/// - the path is normalised and its locale prefix taken off, so one set of routes serves `/login`
///   and `/de/login`.
async fn entry(State(entry): State<Entry>, request: Request) -> Response {
    let (mut parts, body) = request.into_parts();
    let blocked = entry.app.config.blocked_hosts(&parts.headers);
    if !blocked.is_empty() {
        return blocked_host(&parts.headers, &blocked);
    }
    let raw_query = parts.uri.query().unwrap_or("");
    if raw_query.len() > QUERY_LIMIT {
        return (StatusCode::URI_TOO_LONG, "Query string too long\n").into_response();
    }
    if form_urlencoded::parse(raw_query.as_bytes()).nth(QUERY_FIELDS).is_some() {
        return (StatusCode::BAD_REQUEST, "Too many query fields\n").into_response();
    }
    let override_header = header_text(&parts.headers, "x-http-method-override").map(str::to_string);
    if parts.uri.path().starts_with("/mcp") {
        // Rack::MethodOverride sits above every route; an MCP body is JSON, so only the header can ask.
        if parts.method == Method::POST {
            if let Some(method) = method_override(None, override_header.as_deref()) { parts.method = method; }
        }
        let force_ssl = entry.app.config.force_ssl;
        let mut response = mcp::entry(entry.app, Request::from_parts(parts, body), entry.body_read_timeout).await;
        headers::policy(response.headers_mut(), &headers::new_nonce(), force_ssl);
        return response;
    }
    let full_path = normalize_path(parts.uri.path());
    if matches!(parts.method, Method::GET | Method::HEAD) {
        if full_path == "/service-worker.js" {
            return assets::retiring_worker(parts.method == Method::HEAD);
        }
        if let Some(response) = assets::dev(&full_path, parts.method == Method::HEAD) {
            return response;
        }
        if let Some(file) = assets::find(&full_path) {
            return assets::respond(file, parts.method == Method::HEAD);
        }
    }
    let query = parts.uri.query().map(|q| pairs(q.as_bytes())).unwrap_or_default();
    let original_method = parts.method.clone();
    let (path_locale, route_path) = locale::split(&full_path);
    let route_path = oauth::unformatted(route_path).to_string();
    let content_type = header_text(&parts.headers, "content-type").unwrap_or("");
    let json_type = content_type.split(';').next().is_some_and(|media_type| media_type.trim().eq_ignore_ascii_case("application/json"));
    // The method a JSON body's route is chosen by: Rack::MethodOverride reads no JSON body, so only the header can turn
    // its POST into another method, before any route (and its body parser) sees it.
    let json_method = match (&original_method, json_type) {
        (&Method::POST, true) => method_override(None, override_header.as_deref()).unwrap_or(Method::POST),
        _ => original_method.clone(),
    };
    let bot_json = bot::action_params::action(&route_path, &json_method).is_some()
        || (json_method == Method::PATCH && matches!(route_path.as_str(), "/tracker/save_export_settings" | "/tracker/fund_classifications"))
        || (json_method == Method::PATCH && route_path.starts_with("/tracker/transactions/"))
        || bot::signal_write::reads_json(&route_path, &json_method);
    // PLAN-710-mcpadapter F1: the REST import route reads its own body, once its bearer, owner, grant and account passed.
    let form_post = matches!(original_method, Method::POST | Method::PATCH | Method::PUT | Method::DELETE)
        && content_type.split(';').next().is_some_and(|v| v.trim().eq_ignore_ascii_case("application/x-www-form-urlencoded"))
        && !import_api::rest_path(&route_path);
    // What broadcast--on-connect posts (web::broadcasts), under any locale.
    let broadcast_json = json_method == Method::POST && route_path.starts_with("/broadcasts/");
    let setup_json = json_method == Method::POST && path_locale.is_none()
        && matches!(route_path.as_str(), "/setup" | "/setup.html");
    // POST /hook/*: its body is read whatever its type (bounded, so a stalled body spends no claim) and parsed only as
    // Rack parses it (web::hook::body).
    let hook_post = original_method == Method::POST && (route_path == "/hook" || route_path.starts_with("/hook/"));
    let json_post = (setup_json || bot_json || broadcast_json || (json_method == Method::POST && route_path=="/api/api_keys") || (json_method == Method::PATCH && route_path == "/bots/reorder") || (json_method == Method::POST && JSON_PATHS.contains(&oauth::unformatted(&full_path)))
        // D-DESKTOP-NOTIFY: the launcher's ack, on the desktop only (elsewhere the path is unknown, its body unread).
        || (original_method == Method::POST && route_path == "/desktop/notices/ack" && entry.app.desktop.is_some()))
        && json_type;
    let mut json = None;
    // A JSON body of whitespace alone: no parameters here, a parse error to 2.x.
    let mut blank_json = false;
    let mut upload = None;
    let mut file_parts = vec![];
    // What Rack read as the form, for the override: None when it read none, or could not parse it.
    let mut rack_form = true;
    let mut unparseable = hook_post && !(hook::rack_form_ok(raw_query.as_bytes()) && bot::action_params::form(&query).is_ok());
    let import_path = route_path == IMPORT_PATH || is_bot_import(&route_path);
    let admission = if import_path && matches!(original_method, Method::POST | Method::PATCH | Method::PUT | Method::DELETE) {
        match admit(&entry.app, &parts.headers).await {
            Ok(admission) => Some(admission),
            Err(error) => return error.into_response(),
        }
    } else {
        None
    };
    // PLAN-710-importmem B1′/C2/E1: an admitted import takes one of the import slots before its body is polled. Only the
    // wait for it times out; then the same cookie and account are checked again with a fresh clock: still signed in, the
    // answer is busy (no body read, no cookie written); not, the request goes on as a signed-out one. A slot that had to
    // be waited for is followed by the same check, so a session that ended while queued never starts a read.
    let mut slot = None;
    let mut admission = admission;
    if let Some(Admission::Admitted { token, .. }) = &admission {
        let slots = entry.app.import_slots.clone();
        let (permit, waited) = match slots.clone().try_acquire_owned() {
            Ok(permit) => (Some(permit), false),
            Err(_) => (tokio::time::timeout(IMPORT_SLOT_WAIT, slots.acquire_owned()).await.ok().and_then(Result::ok), true),
        };
        if waited {
            let fresh = match admit(&entry.app, &parts.headers).await {
                Ok(Admission::Admitted { token: again, locale, .. }) if again == *token => Ok(locale),
                Ok(Admission::Admitted { .. }) => Err(Admission::Denied { before: Box::default(), cleared: Box::default(), current: auth::Current::SignedOut }),
                Ok(denied) => Err(denied),
                Err(error) => return error.into_response(),
            };
            match (fresh, &permit) {
                (Ok(locale), None) => {
                    // As `Params::locale` reads it (the body unread): the path's prefix, else the last `?locale`.
                    let param = path_locale.or_else(|| query.iter().rfind(|(k, _)| k == "locale").map(|(_, v)| v.as_str()).filter(|v| !v.trim().is_empty()));
                    return busy(&entry.app, &parts.headers, locale::switch(param, locale.as_deref()), &route_path);
                }
                (Ok(_), Some(_)) => {}
                (Err(denied), _) => admission = Some(denied),
            }
        }
        if matches!(admission, Some(Admission::Admitted { .. })) { slot = permit; }
    }
    let denied = matches!(admission, Some(Admission::Denied { .. }));
    let multipart_boundary = (!denied && original_method == Method::POST && import_path).then(|| multipart::boundary(content_type)).flatten();
    let (form, body) = if denied {
        // Neither reader: no fields, no file, the body never polled (and its type never parsed).
        (Vec::new(), Body::empty())
    } else if let Some(boundary) = multipart_boundary {
        let read = match tokio::time::timeout(IMPORT_READ_TIMEOUT, axum::body::to_bytes(body, IMPORT_LIMIT)).await {
            Ok(read) => read,
            Err(_) => return (StatusCode::REQUEST_TIMEOUT, [(header::CONNECTION, "close")], "The form did not arrive in time\n").into_response(),
        };
        let Ok(bytes) = read else { return (StatusCode::PAYLOAD_TOO_LARGE, "Form too large\n").into_response() };
        match multipart::parse(&bytes, &boundary) {
            // PLAN-710-mcpadapter I3/J7: a part read two ways is refused here, as an unreadable upload is.
            Ok(parsed) if parsed.ambiguous => return (StatusCode::BAD_REQUEST, "Bad Request\n").into_response(),
            Ok(parsed) => { upload = parsed.file; file_parts = parsed.file_parts; (parsed.fields, Body::empty()) }
            Err(multipart::Error::TooManyParts) => return (StatusCode::BAD_REQUEST, "Too many form fields\n").into_response(),
            Err(multipart::Error::Malformed) => return (StatusCode::BAD_REQUEST, "Bad Request\n").into_response(),
        }
    } else if form_post || json_post || hook_post {
        // The one place a request body is read. It has a deadline for the whole of it: a client that
        // declares a body and stops sending gets a 408, and `connection: close` makes hyper drop the
        // connection, so it does not keep its place. (A body no handler reads is not waited for: hyper
        // closes the connection after the response.)
        let read = match tokio::time::timeout(entry.body_read_timeout, axum::body::to_bytes(body, FORM_LIMIT)).await {
            Ok(read) => read,
            Err(_) => return (StatusCode::REQUEST_TIMEOUT, [(header::CONNECTION, "close")], "The form did not arrive in time\n").into_response(),
        };
        match read {
            Ok(bytes) if hook_post => {
                let (fields, ok) = hook::body(&bytes, content_type);
                if !ok { unparseable = true; rack_form = false; }
                (fields, Body::empty())
            }
            // A JSON body that is not JSON is 2.x's 400, answered before any controller. One that is not
            // an object names no parameter, and neither does an empty one.
            Ok(bytes) if json_post && bot_json => match bot::action_params::json(&bytes) {
                Ok(value) => { json = Some(value); (Vec::new(), Body::empty()) }
                Err(_) => return (StatusCode::BAD_REQUEST, "Bad Request\n").into_response(),
            },
            Ok(bytes) if json_post => match serde_json::from_slice::<serde_json::Value>(&bytes) {
                Ok(value) => { json = value.is_object().then_some(value); (Vec::new(), Body::empty()) }
                Err(_) if bytes.iter().all(u8::is_ascii_whitespace) => { blank_json = !bytes.is_empty(); (Vec::new(), Body::empty()) }
                Err(_) => return (StatusCode::BAD_REQUEST, "Bad Request\n").into_response(),
            },
            Ok(bytes) if form_urlencoded::parse(&bytes).nth(FORM_FIELDS).is_some() => return (StatusCode::BAD_REQUEST, "Too many form fields\n").into_response(),
            Ok(bytes) => {
                let fields = pairs(&bytes);
                rack_form = hook::rack_form_ok(&bytes) && bot::action_params::form(&fields).is_ok();
                (fields, Body::empty())
            }
            Err(_) => return (StatusCode::PAYLOAD_TOO_LARGE, "Form too large\n").into_response(),
        }
    } else {
        (Vec::new(), body)
    };
    if original_method == Method::POST {
        if let Some(method) = method_override(rack_form.then_some(form.as_slice()), override_header.as_deref()) { parts.method = method; }
    }
    // On the routes that count how a token was sent, a body is read only where 2.x and this crate read it alike:
    // a POST's form, or a POST's JSON object. Any other body (a GET's, a multipart one, one with no content type,
    // which Rack reads as a form; JSON of whitespace alone) could hold a token nothing here counted: refused whole.
    let sent_body = header_text(&parts.headers, "content-length").is_some_and(|length| length.trim() != "0") || parts.headers.contains_key(header::TRANSFER_ENCODING);
    let body_read_alike = original_method == Method::POST && (form_post || json_post) && !blank_json;
    let rack_refused = oauth::RACK_READ.contains(&route_path.as_str())
        && ((sent_body && !body_read_alike) || !(rack_form && hook::rack_form_ok(raw_query.as_bytes())));
    if unparseable || rack_refused { parts.extensions.insert(hook::Unparseable); }
    let with_query = |path: &str| parts.uri.query().map_or_else(|| path.to_string(), |q| format!("{path}?{q}"));
    let fullpath = with_query(&full_path);
    let Ok(uri) = with_query(&route_path).parse::<Uri>() else { return (StatusCode::BAD_REQUEST, "Bad Request\n").into_response() };
    parts.uri = uri;
    let mut params = Params { full_path, fullpath, route_path, path_locale, query, form, json, upload, file_parts };
    if params.path_locale.is_none() && (params.route_path == "/setup"
        || params.route_path.strip_prefix("/setup.").is_some_and(|format| !format.contains('/'))) {
        // 2.x shallow-merges query keys over body keys. Normalize once before the
        // pipeline so locale, CSRF, the setup-token gate and permitted user fields agree.
        match bot::action_params::ActionParams::parse_v2(&params) {
            Ok(parsed) => {
                params.json = Some(parsed.value().clone());
                params.form.clear(); // Do not fall back to a body field replaced by a structured query value.
            }
            Err(_) => return (StatusCode::BAD_REQUEST, "Bad Request\n").into_response(),
        }
    }
    if bot::action_params::action(&params.route_path, &parts.method).is_some()
        && bot::action_params::ActionParams::parse(&params).is_err() {
        return (StatusCode::BAD_REQUEST, "Bad Request\n").into_response();
    }
    // D-DESKTOP-NO-ACCOUNT-PAGES and the launcher's /desktop routes: before the session, CSRF, the setup gate and sign-in.
    if let Some(answer) = desktop::guard(&entry.app, &parts.method, &params, &parts.headers) { return answer; }
    parts.extensions.insert(Arc::new(params));
    if let Some(admission) = admission { parts.extensions.insert(admission); }
    if let Some(permit) = slot { parts.extensions.insert(crate::tracker::import::service::Slot::held(permit)); }
    match entry.routes.oneshot(Request::from_parts(parts, body)).await {
        Ok(response) => response,
        Err(never) => match never {},
    }
}

/// The whole web application as one service. `serve` binds it; tests call it with `oneshot`.
pub fn router(app: App) -> Router {
    router_with(app, BODY_READ_TIMEOUT)
}

/// `router`, with another deadline for a form's body (`server::Limits`).
pub(crate) fn router_with(app: App, body_read_timeout: Duration) -> Router {
    router_with_routes(app.clone(), routes(app), body_read_timeout)
}

/// Compose the bounded transport with a router (also permits transport probes without enabling actions).
pub fn router_with_routes(app: App, routes: Router, body_read_timeout: Duration) -> Router {
    let log = app.log_requests;
    let router = Router::new().fallback(entry).with_state(Entry { app, routes, body_read_timeout });
    if log { router.layer(middleware::from_fn(access_log)) } else { router }
}

/// The desktop always; anywhere else only under LOG_REQUESTS=1, so Docker and Umbrel logs don't grow by default.
fn log_requests(env: &dyn Fn(&str) -> Option<String>) -> bool {
    crate::jobs::app_update::platform(env) == crate::jobs::app_update::Platform::Desktop
        || env("LOG_REQUESTS").is_some_and(|v| v.trim() == "1")
}

/// The line `access_log` writes for a request's path: never its query (the desktop's sign-in `ticket`, the `launch`
/// token, OAuth codes and reset tokens ride there), and a signal hook's token masked (HookTokenFilter). Headers, bodies
/// and cookies are never read.
fn logged_path(path: &str) -> String {
    // Judged on the path decoded and lowercased, so `/%68ook/…` and `/hook%2F…` are masked too; the token is never logged.
    // A path that is no UTF-8 once unescaped can't be judged: none of it is logged.
    let Some(decoded) = rest::unescape(path) else { return "/[FILTERED]".to_string() };
    if decoded.to_ascii_lowercase().contains("/hook/") { return "/hook/[FILTERED]".to_string(); }
    // ponytail: a cap so a junk request can't write a huge line; raise it if real paths get cut.
    path.chars().take(256).collect()
}

/// One line per request into the engine's log (the desktop's deltabadger.log, rotated by `logger`). The launcher's own
/// calls (its `/ui-ready` poll, the notices, the ticket: the ones with its header) write none, or a desktop log would be
/// mostly `/ui-ready` and rotate the lines support needs away within a day. Only the header's presence is read.
async fn access_log(request: Request, next: Next) -> Response {
    if request.headers().contains_key(desktop::LAUNCHER_HEADER) { return next.run(request).await; }
    let (method, path, started) = (request.method().clone(), logged_path(request.uri().path()), std::time::Instant::now());
    let response = next.run(request).await;
    crate::engine::log(&format!("{method} {path} {} {}ms", response.status().as_u16(), started.elapsed().as_millis()));
    response
}

#[cfg(test)]
mod access_log_tests {
    use super::*;

    #[test]
    fn a_path_is_logged_without_its_query_or_a_hook_token() {
        assert_eq!(logged_path("/bots/7"), "/bots/7");
        for hook in ["/hook/s3cret", "/de/hook/s3cret.json", "/%68ook/s3cret", "/de/%68ook/s3cret", "/hook%2Fs3cret", "/HOOK/s3cret"] {
            assert_eq!(logged_path(hook), "/hook/[FILTERED]", "{hook}");
        }
        assert_eq!(logged_path("/%68ook/%FF"), "/[FILTERED]");
        assert_eq!(logged_path(&"/a".repeat(500)).len(), 256);
    }

    #[test]
    fn requests_are_logged_on_the_desktop_or_when_asked() {
        let env = |pairs: &'static [(&'static str, &'static str)]| move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string());
        assert!(log_requests(&env(&[("DELTABADGER_PLATFORM", "desktop")])));
        assert!(log_requests(&env(&[("DELTABADGER_PLATFORM", "docker"), ("LOG_REQUESTS", "1")])));
        assert!(!log_requests(&env(&[("DELTABADGER_PLATFORM", "docker")])));
        assert!(!log_requests(&env(&[("LOG_REQUESTS", "0")])));
    }
}

/// D-DESKTOP-DOWNLOADS-INLINE (PLAN-B6 §7, r5.1): the desktop's WebView shows any type it can display, attachment or not,
/// so a download of text (the tracker export, the tax report, the API manual) would replace the app in its window, and
/// the tax report is gone once served. On the desktop an attachment is sent as a type no WebView displays: the app saves
/// it to the Downloads folder. Every other platform keeps its type.
fn desktop_download(headers: &mut axum::http::HeaderMap, platform: crate::jobs::app_update::Platform) {
    let attachment = headers.get(header::CONTENT_DISPOSITION).and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim_start().to_ascii_lowercase().starts_with("attachment"));
    if platform == crate::jobs::app_update::Platform::Desktop && attachment {
        headers.insert(header::CONTENT_TYPE, axum::http::HeaderValue::from_static("application/octet-stream"));
    }
}

/// What goes onto every response of the app: the session cookie when it has to be written, the
/// policy headers, and the controller's default headers unless the response was produced below the
/// controllers. The cookie is written when the request changed the session (`before` is what the
/// request arrived with), and at no other time. 2.x writes it on every response; see web::session
/// for why this crate does not.
fn finish(app: &App, session: &session::Session, before: &session::SessionData, nonce: &str, now: DateTime<Utc>, signed_in: bool, mut response: Response) -> Response {
    let data = session.snapshot();
    if data != *before {
        let sealed = session::seal(&app.keys.session, &data, now);
        if session::overflows(&sealed) {
            // ActionDispatch::Cookies::CookieOverflow: the request fails and the browser keeps the session it sent.
            response = WebError::Config(format!("the session cookie would be {} bytes (CookieOverflow)", session::COOKIE.len() + sealed.len())).into_response();
            response.extensions_mut().insert(headers::BelowControllers);
        } else {
            response.headers_mut().append(header::SET_COOKIE, session::set_cookie(&sealed, now, app.config.force_ssl));
        }
    }
    headers::policy(response.headers_mut(), nonce, app.config.force_ssl);
    desktop_download(response.headers_mut(), app.update_platform);
    let status = response.status();
    if response.extensions().get::<headers::BelowControllers>().is_some() {
        headers::cache_control(response.headers_mut(), status, false);
    } else {
        headers::controller_defaults(response.headers_mut(), status, signed_in);
        // ApplicationController's `after_action :mark_web_activity, if: :user_signed_in?`: the figures' warm tick follows use.
        if let Some((user, _)) = data.user { app.figure_service.mark_active(user, now.timestamp()); }
    }
    response
}

/// What ApplicationController and the middleware below it do around every action, in 2.x's order.
async fn pipeline(State(app): State<App>, mut request: Request, next: Next) -> Response {
    let now = app.now();
    let nonce = headers::new_nonce();
    let Some(params) = request.extensions().get::<Arc<Params>>().cloned() else {
        return WebError::Config("a request reached the routes without passing web::router's entry".into()).into_response();
    };
    // An import request keeps what `entry` decided (Admission): the session it selected, and no other.
    let admission = request.extensions().get::<Admission>().cloned();
    let (mut before, session) = match &admission {
        Some(Admission::Admitted { data, .. }) => ((**data).clone(), session::Session::new((**data).clone())),
        Some(Admission::Denied { before, cleared, .. }) => ((**before).clone(), session::Session::new((**cleared).clone())),
        None => {
            let before = session::from_request(&app.keys.session, request.headers(), now).map(|opened| opened.data).unwrap_or_default();
            (before.clone(), session::Session::new(before))
        }
    };

    // rack-attack: after the session middleware, before everything else.
    let peer = request.extensions().get::<ConnectInfo<SocketAddr>>().map(|info| info.0.ip());
    let address = rate_limit::client_key(&app.config, request.headers(), peer);
    // D-LANGUAGE-STEP: a query that only names the page's language (the language step's own `/setup?locale=<code>`,
    // followed every time the picker is left) is not input to the token check; anything else in it still is.
    let carries_input=request.uri().query().is_some_and(|q|q.split('&').any(|pair|!pair.is_empty() && pair.split('=').next()!=Some("locale")))
        || request.headers().get(header::CONTENT_LENGTH).is_some_and(|v|v.to_str().is_ok_and(|v|v.parse::<u64>().is_ok_and(|n|n>0)))
        || request.headers().contains_key(header::TRANSFER_ENCODING);
    let limited=app.limiter.hit(request.method(), &params.route_path, &address, now)
        .or_else(||app.limiter.setup_token(request.method(), &params.route_path, &address, now,carries_input));
    if let Some(retry_after) = limited {
        return finish(&app, &session, &before, &nonce, now, false, rate_limit::throttled(retry_after));
    }
    // D-DESKTOP-LAUNCHER-SIGN-IN: before the setup gate and the signed-in redirects; its own limit.
    if app.desktop.is_some() && params.path_locale.is_none() && params.route_path == "/desktop/sign_in" {
        if let Some(retry_after) = app.limiter.desktop_sign_in(&address, now) {
            return finish(&app, &session, &before, &nonce, now, false, rate_limit::throttled(retry_after));
        }
        let response = desktop::sign_in(&app, &session, &params).await;
        let mut response = finish(&app, &session, &before, &nonce, now, false, response);
        response.headers_mut().insert(header::CACHE_CONTROL, axum::http::HeaderValue::from_static("no-store"));
        return response;
    }

    // On an import route the setup lookup comes first, so the account check is the last read before any answer is chosen.
    let early_setup = match &admission {
        Some(admission) => match needs_setup(&app, &params).await {
            Ok(to_setup) => Some(to_setup),
            Err(error) => return finish(&app, &session, &before, &nonce, now, matches!(admission, Admission::Admitted { .. }), error.into_response()),
        },
        None => None,
    };
    let current = match &admission {
        Some(Admission::Denied { current, .. }) => current.clone(),
        _ => match auth::current_user(&app, &session, now).await {
            Ok(current) => current,
            Err(error) => return error.into_response(),
        },
    };
    // The admitted cookie, after the last lookup and with a fresh clock: still the one selected, still unexpired. If not,
    // it opens no session, as on main for that state: the request is signed out, and nothing of it is sealed again.
    let current = match &admission {
        Some(Admission::Admitted { token, .. }) if !still_selected(&app, request.headers(), token) => {
            before = Default::default();
            *session.lock() = Default::default();
            auth::Current::SignedOut
        }
        _ => current,
    };
    let signed_in = matches!(current, auth::Current::SignedIn(_));
    let admitted_until = match &admission { Some(Admission::Admitted { expires_at, .. }) if signed_in => Some(*expires_at), _ => None };
    if let Some(until) = admitted_until { session.bind_expiry(until); }
    let context = layout::Ctx::new(app.clone(), params, session.clone(), current, nonce.clone(), now, &request);

    // ApplicationController#redirect_to_setup_if_needed: after Devise's prepended filters and the CSRF check.
    let to_setup = match early_setup {
        Some(to_setup) => to_setup,
        None => match needs_setup(&app, &context.params).await {
            Ok(to_setup) => to_setup,
            Err(error) => return finish(&app, &session, &before, &nonce, now, signed_in, error.into_response()),
        },
    };
    let response = if let Some(early) = auth::prepended_filters(&context) {
        early
    } else if !matches!(*request.method(), Method::GET | Method::HEAD) && !context.csrf_verified(request.headers()) {
        layout::unverified_request(&context, request.headers())
    } else if to_setup {
        setup::to_setup(request.headers())
    } else if let Some(inactive) = auth::inactive(&context) {
        inactive
    } else if bot::action_params::action(&context.params.route_path, request.method())
        .is_some_and(|action| !bot::action_params::format_allowed(action, &context.params.route_path, request.headers())) {
        StatusCode::NOT_ACCEPTABLE.into_response()
    } else {
        request.extensions_mut().insert(context);
        next.run(request).await
    };
    // The admitted cookie may have expired while the handler ran: its sign-in is not sealed again (with a new expiry).
    if admitted_until.is_some_and(|until| until <= app.now().timestamp()) { session.lock().user = None; }
    finish(&app, &session, &before, &nonce, now, signed_in, response)
}

#[cfg(test)]
mod desktop_download_tests {
    use super::*;
    use crate::jobs::app_update::Platform;

    fn download(disposition: Option<&str>) -> axum::http::HeaderMap {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, "text/csv; charset=utf-8".parse().unwrap());
        if let Some(d) = disposition { headers.insert(header::CONTENT_DISPOSITION, d.parse().unwrap()); }
        headers
    }

    #[test]
    fn a_desktop_attachment_is_sent_as_a_type_no_webview_shows_and_every_other_response_keeps_its_type() {
        let mut desktop = download(Some("attachment; filename=\"a.csv\""));
        desktop_download(&mut desktop, Platform::Desktop);
        assert_eq!(desktop[header::CONTENT_TYPE], "application/octet-stream");
        for platform in [Platform::Docker, Platform::Umbrel, Platform::Unknown] {
            let mut other = download(Some("attachment; filename=\"a.csv\""));
            desktop_download(&mut other, platform);
            assert_eq!(other[header::CONTENT_TYPE], "text/csv; charset=utf-8");
        }
        for disposition in [None, Some("inline")] {
            let mut page = download(disposition);
            desktop_download(&mut page, Platform::Desktop);
            assert_eq!(page[header::CONTENT_TYPE], "text/csv; charset=utf-8");
        }
    }
}
