//! The syncs as jobs of the engine's scheduler (`crate::jobs`, Plan 2f): one ledger job and one balance
//! job per API key, `ledger_sync` and `balance_sync` with the key's id as 2f's scope, so each has its own record
//! (`app_configs` row `rust_job.ledger_sync:<api_key_id>`). The runner, not the job, writes that record and enforces
//! the deadline: a job only returns its `Outcome`. A run with nothing to import is `Done`, so a first success differs
//! from "never ran".
use super::balances;
use crate::engine::events::EngineEvent;
use crate::jobs::data_api::PriceSource;
use crate::jobs::schedule::{Jitter, Schedule};
use crate::jobs::{Cx, Db, Job, JobFuture, AttributedJobFuture, Outcome, Retry, Spec, Wake, DEADLINE};
use super::{balance_reading_keys, credentials_with_version, ledger, ledger_reading_keys, Failure, SyncError, ALPACA};
use crate::crypto::Credentials;
use crate::venue::alpaca::{AlpacaVenue, LiveFactory};
use crate::venue::http::{ReqwestTransport, Transport};
use rusqlite::Connection;
use std::rc::Rc;
use std::time::Duration;

pub const API_KEY_VALIDATOR: &str = "api_key_validator";
pub const LEDGER_SYNC: &str = "ledger_sync";
/// The state row of a key's last wide ledger sync (every run, but on Binance only one that read every pair a trade may be
/// on: `binance_pairs::Scope::whole`): scope = key, only `last_success_at` is written. Merge's freshness and 2.x order recovery read it.
pub const LEDGER_SYNC_WIDE: &str = "ledger_sync_wide";
/// The state row of a key's last complete ledger read, any scope: scope = key, only `last_success_at` is written, the
/// moment the read began (what it covers). The history-gap step judges no balances read after it (D-GAP-LEDGER-FIRST).
pub const LEDGER_READ: &str = "ledger_read";
pub const BALANCE_SYNC: &str = "balance_sync";
/// A ledger sync's own deadline (2f R1 lets it declare one): a first sync reads an account's whole history, a page
/// of 100 per request. Past it the runner drops the run at an await; nothing is half written, and the next run
/// starts from the stored watermark.
pub const LEDGER_DEADLINE: Duration = Duration::from_secs(3600);
/// How often one run reads a Binance ledger that met Binance's rate limit (`BinanceVenue::rate_limited`): 2.x skipped
/// a throttled pair unseen; here the read stops, so the run reads again once Binance's Retry-After has passed.
const BINANCE_READS: u32 = 5;

/// How a job reaches Alpaca for one key. `LiveFactory` is the real one (the key's own host, paper or live, as 2.x).
pub trait Connect {
    type T: Transport;
    fn connect(&self, credentials: &Credentials) -> AlpacaVenue<Self::T>;
    /// How a balance sync reaches Binance or Binance.US for one key: through `proxy` when one is configured
    /// (ExchangeProxy.for), never around it. By default nothing is sent.
    fn binance_transport(&self, _credentials: &Credentials, _proxy: Option<&str>) -> ReqwestTransport {
        ReqwestTransport::refused("Binance is not connected here")
    }
    /// Where the tracker loads the ECB's rates from (Tax::EcbFxRates.ensure_loaded!, whatever the market-data provider):
    /// the network for the live factory; by default nowhere, so a test reaches no public host.
    fn ecb(&self) -> Option<crate::tracker::fx::Source> { None }
    /// The venues' own prices for a balance sync's holdings the provider left unpriced (D-VENUE-PRICE-FALLBACK): the
    /// live factory's read every venue's public market data; by default none, so a test reaches no public host.
    fn venue_quotes(&self) -> Option<Box<dyn crate::sync::venue_quotes::VenueQuotes>> { None }
    /// The host a Binance or Binance.US key's reads go to (`venue::binance::host`); a test points it at a local server.
    fn binance_base(&self, exchange_type: &str) -> Option<String> {
        crate::venue::binance::host(exchange_type).map(|(base, _)| base.to_string())
    }
    /// How far apart a Binance ledger read's calls go; a test against a local server waits for nothing.
    fn binance_pacing(&self) -> crate::sync::binance_ledger::Pacing { crate::sync::binance_ledger::Pacing::LIVE }
    /// How a KuCoin key's syncs reach KuCoin (2.x's client through ExchangeProxy.for('kucoin')).
    /// By default nothing is sent.
    fn kucoin_transport(&self, _credentials: &Credentials, _proxy: Option<&str>) -> ReqwestTransport {
        ReqwestTransport::refused("KuCoin is not connected here")
    }
    /// How a Bitvavo key's syncs reach Bitvavo (2.x's client through ExchangeProxy.for('bitvavo')). By default
    /// nothing is sent.
    fn bitvavo_transport(&self, _credentials: &Credentials, _proxy: Option<&str>) -> ReqwestTransport {
        ReqwestTransport::refused("Bitvavo is not connected here")
    }
    /// How a MEXC key's syncs reach MEXC (2.x's client through ExchangeProxy.for('mexc')). By default nothing is
    /// sent.
    fn mexc_transport(&self, _credentials: &Credentials, _proxy: Option<&str>) -> ReqwestTransport {
        ReqwestTransport::refused("MEXC is not connected here")
    }
    fn coinbase_transport(&self, _credentials: &Credentials, _proxy: Option<&str>) -> ReqwestTransport {
        ReqwestTransport::refused("Coinbase is not connected here")
    }
    /// How far apart a Bitvavo ledger read's calls go (Exchanges::Bitvavo::LEDGER_READ_PAUSE); a test waits for nothing.
    fn bitvavo_pause(&self) -> Duration { crate::sync::bitvavo_ledger::READ_PAUSE }
    /// How a Gemini key's syncs reach Gemini (2.x's client through ExchangeProxy.for('gemini')). By default
    /// nothing is sent.
    fn gemini_transport(&self, _credentials: &Credentials, _proxy: Option<&str>) -> ReqwestTransport {
        ReqwestTransport::refused("Gemini is not connected here")
    }
    /// How a Bitget key's syncs reach Bitget (2.x's client through ExchangeProxy.for('bitget')).
    /// By default nothing is sent.
    fn bitget_transport(&self, _credentials: &Credentials, _proxy: Option<&str>) -> ReqwestTransport {
        ReqwestTransport::refused("Bitget is not connected here")
    }
    /// How a Hyperliquid key's syncs reach Hyperliquid (2.x's client through ExchangeProxy.for('hyperliquid')).
    /// By default nothing is sent.
    fn hyperliquid_transport(&self, _credentials: &Credentials, _proxy: Option<&str>) -> ReqwestTransport {
        ReqwestTransport::refused("Hyperliquid is not connected here")
    }
    fn bybit_transport(&self, _credentials: &Credentials, _proxy: Option<&str>) -> ReqwestTransport {
        ReqwestTransport::refused("Bybit is not connected here")
    }
    fn bitrue_transport(&self, _credentials: &Credentials, _proxy: Option<&str>) -> ReqwestTransport {
        ReqwestTransport::refused("Bitrue is not connected here")
    }
    fn bingx_transport(&self, _credentials: &Credentials, _proxy: Option<&str>) -> ReqwestTransport {
        ReqwestTransport::refused("BingX is not connected here")
    }
    /// How an OKX key's syncs reach OKX (its passphrase sent as it is). By default nothing is sent.
    fn okx_transport(&self, _credentials: &Credentials, _proxy: Option<&str>) -> ReqwestTransport {
        ReqwestTransport::refused("OKX is not connected here")
    }
    /// How a Kraken key's syncs reach Kraken (2.x's client through ExchangeProxy.for('kraken')). By default
    /// nothing is sent.
    fn kraken_transport(&self, _credentials: &Credentials, _proxy: Option<&str>) -> ReqwestTransport {
        ReqwestTransport::refused("Kraken is not connected here")
    }
    /// How an IBKR key's syncs reach IBKR (through `login`'s session, signed at send time). By default nothing is sent.
    fn ibkr_transport(&self, _login: std::sync::Arc<crate::venue::ibkr::Login>, _proxy: Option<&str>) -> ReqwestTransport {
        ReqwestTransport::refused("IBKR is not connected here")
    }
    /// Where and how the validator sends a Kraken, Binance or KuCoin key's check (`key_check`): the venue's host and a client
    /// through its proxy, given the stored AppConfig `proxy_<name>` (decrypted). By default nowhere.
    fn key_check_egress(&self, exchange_type: &str, _stored_proxy: Option<String>) -> Result<(String, reqwest::Client), String> {
        Err(format!("{exchange_type} is not connected here"))
    }
}
impl Connect for LiveFactory {
    /// ExchangeProxy.for(name): the stored proxy, else ENV `PROXY_<NAME>`; never around a configured one.
    fn key_check_egress(&self, exchange_type: &str, stored_proxy: Option<String>) -> Result<(String, reqwest::Client), String> {
        let Some(name) = crate::venue::registry::key_check_proxy(exchange_type) else { return Err(format!("{exchange_type} is not connected here")) };
        let base = crate::venue::registry::row(exchange_type).expect("a checked venue has a row").base;
        let client = match crate::venue::http::proxy_for(name, stored_proxy, &|k| std::env::var(k).ok()) {
            None => crate::venue::http::client(),
            Some(proxy) => crate::venue::http::client_via(&proxy).map_err(|e| format!("{e} ({name})"))?,
        };
        Ok((base.into(), client))
    }
    fn ecb(&self) -> Option<crate::tracker::fx::Source> { Some(crate::tracker::fx::Source::Live(crate::tracker::fx::Plain::default())) }
    fn venue_quotes(&self) -> Option<Box<dyn crate::sync::venue_quotes::VenueQuotes>> { Some(Box::new(crate::sync::venue_quotes::Quotes::live())) }
    type T = ReqwestTransport;
    fn connect(&self, credentials: &Credentials) -> AlpacaVenue<ReqwestTransport> { self.alpaca(Some(credentials.clone()), Vec::new()) }
    fn binance_transport(&self, credentials: &Credentials, proxy: Option<&str>) -> ReqwestTransport {
        let client = match proxy {
            None => crate::venue::http::client(),
            Some(proxy) => match crate::venue::http::client_via(proxy) { Ok(client) => client, Err(why) => return ReqwestTransport::refused(&why) },
        };
        ReqwestTransport::binance(client, credentials.key.clone(), credentials.secret.clone()).with_sensitive_values(credentials.redaction_values.clone())
    }
    fn kucoin_transport(&self, credentials: &Credentials, proxy: Option<&str>) -> ReqwestTransport {
        let client = match proxy {
            None => crate::venue::http::client(),
            Some(proxy) => match crate::venue::http::client_via(proxy) { Ok(client) => client, Err(why) => return ReqwestTransport::refused(&why) },
        };
        ReqwestTransport::kucoin(client, credentials.key.clone(), credentials.secret.clone(), credentials.passphrase.clone().unwrap_or_default())
            .with_sensitive_values(credentials.redaction_values.clone())
    }
    fn bitvavo_transport(&self, credentials: &Credentials, proxy: Option<&str>) -> ReqwestTransport {
        let client = match proxy {
            None => crate::venue::http::client(),
            Some(proxy) => match crate::venue::http::client_via(proxy) { Ok(client) => client, Err(why) => return ReqwestTransport::refused(&why) },
        };
        ReqwestTransport::bitvavo(client, credentials.key.clone(), credentials.secret.clone()).with_sensitive_values(credentials.redaction_values.clone())
    }
    fn gemini_transport(&self, credentials: &Credentials, proxy: Option<&str>) -> ReqwestTransport {
        let client = match proxy {
            None => crate::venue::http::client(),
            Some(proxy) => match crate::venue::http::client_via(proxy) { Ok(client) => client, Err(why) => return ReqwestTransport::refused(&why) },
        };
        ReqwestTransport::gemini(client, credentials.key.clone(), credentials.secret.clone()).with_sensitive_values(credentials.redaction_values.clone())
    }
    fn bitget_transport(&self, credentials: &Credentials, proxy: Option<&str>) -> ReqwestTransport {
        let client = match proxy {
            None => crate::venue::http::client(),
            Some(proxy) => match crate::venue::http::client_via(proxy) { Ok(client) => client, Err(why) => return ReqwestTransport::refused(&why) },
        };
        ReqwestTransport::bitget(client, credentials.key.clone(), credentials.secret.clone(), credentials.passphrase.clone().unwrap_or_default())
            .with_sensitive_values(credentials.redaction_values.clone())
    }
    fn mexc_transport(&self, credentials: &Credentials, proxy: Option<&str>) -> ReqwestTransport {
        let client = match proxy {
            None => crate::venue::http::client(),
            Some(proxy) => match crate::venue::http::client_via(proxy) { Ok(client) => client, Err(why) => return ReqwestTransport::refused(&why) },
        };
        ReqwestTransport::mexc(client, credentials.key.clone(), credentials.secret.clone()).with_sensitive_values(credentials.redaction_values.clone())
    }
    fn coinbase_transport(&self, credentials: &Credentials, proxy: Option<&str>) -> ReqwestTransport {
        let client = match proxy {
            None => crate::venue::http::client(),
            Some(proxy) => match crate::venue::http::client_via(proxy) { Ok(client) => client, Err(why) => return ReqwestTransport::refused(&why) },
        };
        ReqwestTransport::coinbase(client, credentials.key.clone(), credentials.secret.clone()).with_sensitive_values(credentials.redaction_values.clone())
    }
    fn hyperliquid_transport(&self, credentials: &Credentials, proxy: Option<&str>) -> ReqwestTransport {
        let client = match proxy {
            None => crate::venue::http::client(),
            Some(proxy) => match crate::venue::http::client_via(proxy) { Ok(client) => client, Err(why) => return ReqwestTransport::refused(&why) },
        };
        ReqwestTransport::hyperliquid(client, credentials.key.clone(), credentials.secret.clone()).with_sensitive_values(credentials.redaction_values.clone())
    }
    fn bybit_transport(&self, credentials: &Credentials, proxy: Option<&str>) -> ReqwestTransport {
        let client = match proxy {
            None => crate::venue::http::client(),
            Some(proxy) => match crate::venue::http::client_via(proxy) { Ok(client) => client, Err(why) => return ReqwestTransport::refused(&why) },
        };
        ReqwestTransport::bybit(client, credentials.key.clone(), credentials.secret.clone())
            .with_sensitive_values(credentials.redaction_values.clone())
    }
    fn bitrue_transport(&self, credentials: &Credentials, proxy: Option<&str>) -> ReqwestTransport {
        let client = match proxy {
            None => crate::venue::http::client(),
            Some(proxy) => match crate::venue::http::client_via(proxy) { Ok(client) => client, Err(why) => return ReqwestTransport::refused(&why) },
        };
        ReqwestTransport::bitrue(client, credentials.key.clone(), credentials.secret.clone()).with_sensitive_values(credentials.redaction_values.clone())
    }
    fn bingx_transport(&self, credentials: &Credentials, proxy: Option<&str>) -> ReqwestTransport {
        let client = match proxy {
            None => crate::venue::http::client(),
            Some(proxy) => match crate::venue::http::client_via(proxy) { Ok(client) => client, Err(why) => return ReqwestTransport::refused(&why) },
        };
        ReqwestTransport::bingx(client, credentials.key.clone(), credentials.secret.clone()).with_sensitive_values(credentials.redaction_values.clone())
    }
    fn okx_transport(&self, credentials: &Credentials, proxy: Option<&str>) -> ReqwestTransport {
        let client = match proxy {
            None => crate::venue::http::client(),
            Some(proxy) => match crate::venue::http::client_via(proxy) { Ok(client) => client, Err(why) => return ReqwestTransport::refused(&why) },
        };
        ReqwestTransport::okx(client, credentials.key.clone(), credentials.secret.clone(), credentials.passphrase.clone().unwrap_or_default())
            .with_sensitive_values(credentials.redaction_values.clone())
    }
    fn kraken_transport(&self, credentials: &Credentials, proxy: Option<&str>) -> ReqwestTransport {
        let client = match proxy {
            None => crate::venue::http::client(),
            Some(proxy) => match crate::venue::http::client_via(proxy) { Ok(client) => client, Err(why) => return ReqwestTransport::refused(&why) },
        };
        ReqwestTransport::new(client, credentials.key.clone(), credentials.secret.clone()).kraken().with_sensitive_values(credentials.redaction_values.clone())
    }
    fn ibkr_transport(&self, login: std::sync::Arc<crate::venue::ibkr::Login>, proxy: Option<&str>) -> ReqwestTransport {
        let client = match proxy {
            None => crate::venue::http::client(),
            Some(proxy) => match crate::venue::http::client_via(proxy) { Ok(client) => client, Err(why) => return ReqwestTransport::refused(&why) },
        };
        ReqwestTransport::ibkr(client, login)
    }
}

/// The ExchangeProxy name of a venue whose syncs go through its proxy: every synced venue but Alpaca (2.x has no
/// PROXY_ALPACA).
fn proxied(venue: &str) -> Option<&'static str> {
    use crate::venue::registry::{self, BalanceSync, LedgerSync};
    registry::row(venue).filter(|r| r.balances.is_some_and(|b| b != BalanceSync::Alpaca) || r.ledger.is_some_and(|l| l != LedgerSync::Alpaca)).map(|r| r.name_id)
}

/// The venue type of a key and, for Binance, Binance.US, KuCoin, Bitvavo, Gemini, Bitget, MEXC, Hyperliquid, Bybit, Bitrue, Coinbase and BingX, the proxy its reads go through: AppConfig
/// `proxy_<name>` (decrypted) or ENV `PROXY_<NAME>`, as ExchangeProxy.for resolves it.
pub(crate) async fn venue_of(db: &Db, key: i64) -> Result<(String, Option<String>), SyncError> {
    let (venue, stored) = db.run(move |c, cipher| {
        let venue: String = c.query_row("SELECT e.type FROM api_keys k JOIN exchanges e ON e.id = k.exchange_id WHERE k.id = ?1", [key], |r| r.get(0)).map_err(|e| e.to_string())?;
        let Some(name) = proxied(&venue) else { return Ok((venue, None)) };
        let stored = crate::app_config::get(c, cipher, &format!("proxy_{name}"))?;
        Ok((venue, stored))
    }).await.map_err(SyncError)?;
    let proxy = proxied(&venue).and_then(|name| crate::venue::http::proxy_for(name, stored, &|k| std::env::var(k).ok()));
    Ok((venue, proxy))
}

async fn key_credentials(db: &Db, key: i64) -> Result<(Credentials, crate::engine::model::CredentialVersion), SyncError> {
    db.run(move |c, cipher| credentials_with_version(c, cipher, key).map_err(|e| e.0)).await.map_err(SyncError)
}

/// `Done` is a sync that reached the end of what the venue has, with or without anything to import: its
/// `last_success_at` is what tells a key's first successful sync from "never ran" (Plan 2d). `NothingNew` is an
/// import that stopped at its page cap with more to read: the run went well and the ledger is not yet whole, so the
/// runner records the run and no success, and the next run continues. Never `Transient`: 2.x's jobs declare no retry.
fn outcome<T>(done: Result<Result<T, Failure>, SyncError>, complete: impl Fn(&T) -> bool) -> Outcome {
    match done {
        Ok(Ok(done)) if !complete(&done) => Outcome::NothingNew,
        Ok(Ok(_)) => Outcome::Done,
        Ok(Err(failure)) => Outcome::Failed(failure.error),
        Err(SyncError(e)) if e == crate::engine::model::CREDENTIALS_CHANGED => Outcome::NothingNew,
        Err(SyncError(e)) => Outcome::Failed(e),
    }
}

/// One run of a job outside the scheduler (the hand-run command), held to the deadline the scheduler's runner would
/// hold it to: past `Spec::deadline` the run is dropped at its next await and reported in the runner's words.
pub async fn run_within_deadline(job:&dyn Job,cx:Cx<'_>,wakes:Vec<Wake>)->Outcome {
    run_within_deadline_attributed(job,cx,wakes).await.value
}
pub async fn run_within_deadline_attributed(job:&dyn Job,cx:Cx<'_>,wakes:Vec<Wake>)->crate::engine::model::Produced<Outcome> {
    let spec=job.spec();let deadline=spec.deadline;
    let db=cx.db.clone();
    let owner=db.completion_owner(spec.name,spec.scope.as_deref()).await;
    match tokio::time::timeout(deadline,job.run_attributed(cx,wakes)).await {
        Ok(result)=>result,
        Err(_)=>{
            db.deadline_completion(owner,spec.name,spec.scope.as_deref()).await;
            crate::engine::model::Produced::new(Outcome::Failed(format!("dropped past its {}s deadline",deadline.as_secs())),None)
        },
    }
}

/// `ledger_sync`, scoped by the key: 2.x's `AccountTransaction::SyncJob` for one key. It runs nightly at 02:00 UTC
/// (`AccountTransaction::SyncAllJob`'s fan-out, recurring key `sync_all_account_transactions_job`) and after every
/// order row the engine records (`Transaction`'s after_create_commit). No retry: 2.x's job declares none, and the
/// next order or the next night is the retry. An import longer than one run (Alpaca's page cap, a continuation venue's
/// budget) wakes itself and goes on at once.
///
/// A Binance key's wide read is one read of every pair of every coin the account held, all or nothing: on an IP many
/// installs share it can take hours, waiting on the IP's request weight. In the scheduler's job (`beside`) it runs beside
/// the runner, so the install's other jobs go on meanwhile: the run that begins it returns at once, a wake while it reads
/// waits for it (an order is not read narrow in between: the older wide result would then move the watermark back), and
/// when it is read (`READ_DONE`) the next run stores it as the inline run would, under the credential version and reader
/// it began with. A key that changed credential or reader meanwhile discards it and reads again.
pub struct LedgerSync<C: Connect> { venues: C, key_id: i64, limits: ledger::Limits, beside: bool, cap: Duration, read: std::cell::RefCell<Option<Beside>> }

/// The wake a Binance read beside the runner gives once its result is in hand (`Wake::Manual(Some(READ_DONE))`): never an
/// API key id. A run woken by it alone, with no read in hand (an earlier run took it), reads nothing.
pub const READ_DONE: i64 = -1;
/// The longest a Binance read beside the runner may take, its re-reads after a rate limit included: past it the read is the
/// key's sync error.
pub const BINANCE_READ_CAP: Duration = Duration::from_secs(12 * 3600);

/// A wide Binance read beside the runner, with the run state it began under: every write of its result is fenced by that
/// credential version and reader (#710 N7). `deferred`: the wakes of the runs it answered meanwhile, run again once it is
/// stored, each as it came. Dropped (the key's reader or credential changed, the scheduler stopped), the read is aborted.
struct Beside { task: tokio::task::JoinHandle<()>, done: std::sync::Arc<std::sync::Mutex<Option<Read>>>, version: crate::engine::model::CredentialVersion,
                entry: Option<crate::sync::Reader>, deferred: Vec<Wake>, _reading: crate::jobs::ImportBeside }
impl Drop for Beside { fn drop(&mut self) { self.task.abort(); } }
/// What a read beside the runner left: what it was prepared from, and the read or why it failed (`limited`: Binance's rate limit).
struct Read { prepared: crate::sync::binance_ledger::Prepared, fetched: Result<crate::sync::binance_ledger::Fetched, crate::sync::binance_ledger::Fail>, limited: bool }

/// Binance's quiet period at `base` runs longer than a read may wait at its first request (the gate keeps the transport's
/// clock, the system's; 240 s: with the import's spread the wait stays inside the 5 minutes a read may be held).
fn binance_banned(base: &str) -> bool {
    let now = chrono::Utc::now();
    crate::venue::gate::of(base).quiet(now).is_some_and(|until| (until - now).num_seconds() > 240)
}

impl<C: Connect> LedgerSync<C> {
    pub fn new(venues: C, key_id: i64) -> Self { Self { venues, key_id, limits: ledger::Limits::RUN, beside: false, cap: BINANCE_READ_CAP, read: Default::default() } }
    /// The same job with a run of fewer pages (tests: an import that takes several runs).
    pub fn within(self, limits: ledger::Limits) -> Self { Self { limits, ..self } }
    /// The scheduler's job: a Binance key's wide read runs beside the runner. Without it (a run by hand) it runs inline.
    pub fn beside(self) -> Self { Self { beside: true, ..self } }
    /// The same job with a shorter cap on a read beside the runner (tests).
    pub fn capped(self, cap: Duration) -> Self { Self { cap, ..self } }

    /// Begins the wide read beside the runner: up to BINANCE_READS reads while Binance's rate limit stops one, each with a
    /// venue of its own (its rate-limit flag is that read's), all inside one BINANCE_READ_CAP. Its result is put in hand
    /// before READ_DONE wakes the job.
    /// While it reads, it checks every READ_WATCH that its key still holds the credential and reader it began with: a key
    /// deleted, rotated or handed off ends it at once, with nothing in hand, and READ_DONE wakes the job to drop it.
    #[allow(clippy::too_many_arguments)]
    fn begin(&self, cx: &Cx<'_>, prepared: crate::sync::binance_ledger::Prepared, transport: ReqwestTransport, base: String, secret: String,
             version: crate::engine::model::CredentialVersion, entry: Option<crate::sync::Reader>)
             -> (tokio::task::JoinHandle<()>, std::sync::Arc<std::sync::Mutex<Option<Read>>>) {
        let done = std::sync::Arc::new(std::sync::Mutex::new(None));
        let (slot, wakers, scope, pacing, cap, db, key) = (done.clone(), cx.wakers.clone(), self.key_id.to_string(), self.venues.binance_pacing(), self.cap, cx.db.clone(), self.key_id);
        let task = tokio::spawn(async move {
            let watch = async {
                loop {
                    tokio::time::sleep(READ_WATCH).await;
                    let version = version.clone();
                    if let Ok(false) = db.run(move |c, _| still_reads(c, key, &version, entry)).await { break; }
                }
            };
            let deadline = tokio::time::Instant::now() + cap;
            let read = tokio::time::timeout_at(deadline, async {
                let mut read = 1;
                loop {
                    let venue = crate::venue::binance::BinanceVenue::new(transport.clone(), &base, &secret).background();
                    let fetched = crate::sync::binance_ledger::read(&venue, &crate::engine::SystemClock, pacing, &prepared).await;
                    let limited = fetched.is_err() && venue.rate_limited();
                    if limited && read < BINANCE_READS && !binance_banned(&base) { read += 1; continue; }
                    break (fetched, limited);
                }
            });
            let read = tokio::select! { read = read => read, () = watch => { wakers.wake(LEDGER_SYNC, Some(&scope), Some(READ_DONE)); return; } };
            let (fetched, limited) = read.unwrap_or_else(|_| (Err(("the Binance history read did not finish in time".to_string(), false)), false));
            *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Read { prepared, fetched, limited });
            wakers.wake(LEDGER_SYNC, Some(&scope), Some(READ_DONE));
        });
        (task, done)
    }

    /// Drops the read beside the runner, if any (its task is aborted); `forward`: the wakes it deferred run again on this
    /// key's job, each as it came (a key no longer its account's reader hands them on).
    fn drop_read(&self, cx: &Cx<'_>, forward: bool) {
        let taken = self.read.borrow_mut().take();
        if let Some(mut b) = taken.filter(|b| forward && !b.deferred.is_empty()) {
            cx.wakers.forward(LEDGER_SYNC, Some(&self.key_id.to_string()), &std::mem::take(&mut b.deferred));
        }
    }
}

/// How often a read beside the runner checks that its key still holds what it began with.
pub(super) const READ_WATCH: Duration = Duration::from_secs(5);

/// Whether key `key` still holds the credential version and reader a read began with (#710 N7; `entry` None: it read
/// unbound, and still does).
pub(super) fn still_reads(c: &rusqlite::Connection, key: i64, version: &crate::engine::model::CredentialVersion, entry: Option<crate::sync::Reader>) -> Result<bool, String> {
    Ok(crate::engine::model::key_is_current(c, version).map_err(|e| format!("{e:?}"))?
        && match entry { Some(r) => crate::sync::reader_holds(c, &r).map_err(|e| e.0)?, None => crate::sync::reader_entry(c, key).map_err(|e| e.0)?.is_none() })
}

impl<C: Connect> Job for LedgerSync<C> {
    fn spec(&self) -> Spec {
        Spec { name: LEDGER_SYNC, scope: Some(self.key_id.to_string()), schedule: Some(Schedule::Daily { hour: 2, minute: 0 }), jitter: Jitter::NONE, retry: Retry::None,
               deadline: LEDGER_DEADLINE }
    }
    /// Every order, whatever its status and whichever bot placed it, and every terminal sell fill: an event names a bot, and which key that is
    /// takes the database. On an install with several keys each key's job runs and the others find nothing new.
    fn wants(&self, event: &EngineEvent) -> bool { matches!(event, EngineEvent::OrderRecorded { .. } | EngineEvent::SaleSettled { .. }) }
    /// Whatever woke it (the schedule, a manual wake, any number of orders), a run is one sync of this key.
    fn run<'a>(&'a self,cx:Cx<'a>,wakes:Vec<Wake>)->JobFuture<'a>{ Box::pin(async move{self.run_attributed(cx,wakes).await.value}) }
    fn run_attributed<'a>(&'a self,cx:Cx<'a>,wakes:Vec<Wake>)->AttributedJobFuture<'a>{
        // A read beside the runner saying its result is in hand is no reason of the run's own.
        let woken = wakes.len();
        let wakes: Vec<Wake> = wakes.into_iter().filter(|w| *w != Wake::Manual(Some(READ_DONE))).collect();
        let only_done = woken > 0 && wakes.is_empty();
        // Item 3: a run only orders woke (no schedule, button, key save or Merge among its wakes).
        let events_only = !wakes.is_empty() && wakes.iter().all(|w| matches!(w, Wake::Event(EngineEvent::OrderRecorded { .. } | EngineEvent::SaleSettled { .. })));
        Box::pin(async move {
            // The run's start, for the Binance branch's re-reads.
            let started = std::time::Instant::now();
            let key_id = self.key_id;
            let _owner = match cx.db.run(move |c, _| c.query_row("SELECT user_id FROM api_keys WHERE id=?1", [key_id], |r| r.get::<_, i64>(0)).map_err(|e| e.to_string())).await {
                Ok(owner) => owner,
                // A deleted key: a read beside the runner is dropped with it.
                Err(e) => { self.drop_read(&cx, false); return crate::engine::model::Produced::new(Outcome::Failed(e),None) },
            };
            let completion=async {
            // #710 7a rule P7: only the account's reader syncs its ledger; it captures the reader generation here, and every
            // fenced commit of the run checks it (N7). Another key's job does nothing but wake the reader.
            let (credentials, version) = match key_credentials(&cx.db, self.key_id).await { Ok(c) => c,
                Err(SyncError(e)) => { self.drop_read(&cx, false); return crate::engine::model::Produced::new(Outcome::Failed(e),None) } };
            // Woken only by a read's READ_DONE whose result an earlier run took: nothing to do.
            if only_done && self.read.borrow().is_none() { return crate::engine::model::Produced::new(Outcome::NothingNew,Some(version)); }
            // A run that did nothing, under the key's current version: the scheduler records it (a run with no version is
            // refused as a changed credential, and would be run again at once).
            // A run READ_DONE alone woke hands nothing on: the reader that took over reads for itself.
            let entry = match reader_entry(&cx, key_id, LEDGER_SYNC, &wakes, !only_done).await { Ok(Some(entry)) => entry,
                // No longer its account's reader: a read beside the runner is the old reader's, and dropped.
                Ok(None) => { self.drop_read(&cx, true); return crate::engine::model::Produced::new(Outcome::NothingNew,Some(version)) },
                Err(e) => return crate::engine::model::Produced::new(Outcome::Failed(e),None) };
            // A read beside the runner: still reading, this run's wakes wait for it; read, it is stored under the version and
            // reader it began with, unless the key's credential, reader or watermark moved since (it is dropped, and read again).
            let in_hand = self.read.borrow().as_ref().map(|b| (b.version.clone(), b.entry, b.done.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some()));
            let (mut version, mut entry, mut taken) = (version, entry, None);
            if let Some((began, began_entry, finished)) = in_hand {
                let watermark = self.read.borrow().as_ref().and_then(|b| b.done.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref().map(|r| r.prepared.raw_watermark()));
                let current = entry;
                let holds = began == version && match cx.db.run(move |c, _| {
                    // A watermark moved since the read was prepared (a run by hand, a handback): its result is older.
                    let moved = match watermark {
                        Some(w) => c.query_row("SELECT last_synced_at FROM api_keys WHERE id = ?1", [key_id], |r| r.get::<_, Option<String>>(0)).map_err(|e| e.to_string())?
                            .map(|t| crate::codec::parse_time(&t).map(|t| t.timestamp_micros())).transpose().map_err(|e| format!("{e:?}"))? != w,
                        None => false,
                    };
                    // The reader it began as still reads (a number 1 that got its first row meanwhile included).
                    let reads = match began_entry { Some(r) => crate::sync::reader_holds(c, &r).map_err(|e| e.0)?, None => current.is_none() };
                    Ok(!moved && reads)
                }).await { Ok(holds) => holds, Err(e) => return crate::engine::model::Produced::new(Outcome::Failed(e),None) };
                if !holds { self.drop_read(&cx, true); }
                else if !finished {
                    if let Some(b) = self.read.borrow_mut().as_mut() { b.deferred.extend(wakes.iter().cloned()); }
                    return crate::engine::model::Produced::new(Outcome::NothingNew,Some(version));
                } else if let Some(mut b) = self.read.borrow_mut().take() {
                    let read = b.done.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
                    (version, entry) = (b.version.clone(), b.entry);
                    taken = read.map(|read| (read, std::mem::take(&mut b.deferred)));
                }
            }
            // The wakes a stored read answers after it: those it deferred, then this run's own, each as it came.
            // Queued now, before the store: a store the runner's deadline drops still leaves them their run.
            let follow: Vec<Wake> = taken.as_ref().map(|(_, deferred): &(Read, Vec<Wake>)| deferred.iter().chain(&wakes).cloned().collect()).unwrap_or_default();
            if !follow.is_empty() { cx.wakers.forward(LEDGER_SYNC, Some(&self.key_id.to_string()), &follow); }
            // What a stored read covers: from the moment it began, not the moment it is stored.
            let covered = taken.as_ref().map(|(read, _)| read.prepared.began());
            let mut taken = taken.map(|(read, _)| read);
            // A capture inside the job (each adapter re-reads its key) must be on the account captured here (#710 §6.4).
            let result=crate::sync::as_reader(entry, crate::sync::bound(version.account(), async {
            let key = self.key_id.to_string();
            let at = cx.clock.now();
            // Marked only under the captured version (#710 §6.4): a run whose key moved account is discarded before it marks.
            let captured = version.clone();
            let stored = taken.is_some();
            let narrow = match cx.db.run(move |c, _| {
                let tx = crate::engine::model::immediate(c).map_err(|e| format!("{e:?}"))?;
                if !crate::engine::model::key_is_current(&tx, &captured).map_err(|e| format!("{e:?}"))? { return Ok(None); }
                // The account's reader as stored is settled first: an account whose reader no handoff ever recorded gets its
                // generation row now, so the next handoff bumps it (rule N7).
                crate::sync::settle_readers_of_key(&tx, key_id).map_err(|e| e.0)?;
                if let Some(entry) = &entry { if !crate::sync::reader_holds(&tx, entry).map_err(|e| e.0)? { return Ok(None); } }
                // Item 3, decided before the mark: an order-woken incremental run of a healthy Binance key reads only the traded
                // pairs; a failed or unfinished import, a first one, a stored wide read, and every other venue's read wide.
                let state = crate::jobs::state::read(&tx, LEDGER_SYNC, Some(&key))?;
                let narrow = !stored && events_only && state.incomplete_since.is_none() && !state.failing() && {
                    let (venue, synced): (String, bool) = tx.query_row("SELECT e.type, k.last_synced_at IS NOT NULL FROM api_keys k JOIN exchanges e ON e.id = k.exchange_id WHERE k.id = ?1",
                                                                       [key_id], |r| Ok((r.get(0)?, r.get(1)?))).map_err(|e| e.to_string())?;
                    crate::venue::registry::row(&venue).and_then(|r| r.ledger) == Some(crate::venue::registry::LedgerSync::Binance) && synced
                        && crate::sync::cache::ledger_produced_by(&tx, key_id, &captured).map_err(|e| format!("{e:?}"))?
                };
                crate::jobs::state::mark_incomplete(&tx, LEDGER_SYNC, Some(&key), at)?;
                tx.commit().map_err(|e| e.to_string())?;
                Ok(Some(narrow))
            }).await { Ok(Some(narrow)) => narrow, Ok(None) => return Outcome::NothingNew, Err(e) => return Outcome::Failed(e) };
            // Said before anything is read: a press while this run is open is its own unless it reads narrow (jobs::Wakers::narrows).
            // A stored read began before this run: it answers no press made since (`Wakers::start`), which runs after it.
            cx.wakers.narrows(LEDGER_SYNC, Some(&self.key_id.to_string()), narrow || stored);
            use crate::venue::registry::{self, LedgerSync};
            let done = match venue_of(&cx.db, self.key_id).await {
                Err(e) => Err(e),
                Ok((venue, proxy)) => match registry::row(&venue).and_then(|r| r.ledger) {
                    // A wide read beside the runner, read: stored as the inline read below stores its own.
                    Some(LedgerSync::Binance) if taken.is_some() => {
                        let Read { prepared, fetched, limited } = taken.take().expect("a read in hand");
                        crate::sync::binance_ledger::store(&cx.db, self.key_id, &credentials, cx.clock, &version, prepared, fetched, limited, None).await
                    }
                    // A wide read of the scheduler's job: begun beside the runner, which this run leaves at once.
                    Some(LedgerSync::Binance) if self.beside && !narrow => {
                        let base = self.venues.binance_base(&venue).unwrap_or_default();
                        // One it cannot prepare (an unreadable stored row) fails as the inline read does: the tracker is woken.
                        match crate::sync::binance_ledger::prepare(&cx.db, self.key_id, &version, false, cx.clock.now()).await {
                            Err(e) => Err(e),
                            Ok(prepared) => {
                                let (task, done) = self.begin(&cx, prepared, self.venues.binance_transport(&credentials, proxy.as_deref()), base, credentials.secret.clone(), version.clone(), entry);
                                *self.read.borrow_mut() = Some(Beside { task, done, version: version.clone(), entry, deferred: vec![], _reading: cx.wakers.import_beside() });
                                return Outcome::NothingNew;
                            }
                        }
                    }
                    Some(LedgerSync::Binance) => {
                        // A read that met Binance's rate limit wrote nothing and recorded nothing: it is read again inside
                        // this run, each read waiting at its first request for the quiet period to end (`BinanceVenue::
                        // admitted`). The last read's, or a ban's, is the key's sync error as any failure is.
                        let base = self.venues.binance_base(&venue).unwrap_or_default();
                        // Nor past the run's first half: a read begun later may not end inside the deadline. One that still
                        // overruns it is the runner's timeout, as any ledger sync that overruns is.
                        let mut read = 1;
                        loop {
                            let held = std::cell::Cell::new(false);
                            let done = crate::sync::binance_ledger::sync_captured(&cx.db, self.venues.binance_transport(&credentials, proxy.as_deref()), &base, self.key_id, &credentials,
                                                                                 cx.clock, self.venues.binance_pacing(), &version, narrow, Some(&held)).await;
                            match done {
                                Ok(Err(failure)) if held.get() => {
                                    if read < BINANCE_READS && !binance_banned(&base) && started.elapsed() < LEDGER_DEADLINE / 2 { read += 1; continue; }
                                    break crate::sync::binance_ledger::throttled(&cx.db, self.key_id, &credentials, &version, failure).await;
                                }
                                done => break done,
                            }
                        }
                    }
                    Some(LedgerSync::Kucoin) =>
                        crate::sync::kucoin_ledger::sync(&cx.db, self.venues.kucoin_transport(&credentials, proxy.as_deref()), self.key_id, &credentials, cx.clock,
                                                         crate::sync::kucoin_ledger::THROTTLE_WAIT).await,
                    Some(LedgerSync::Bitvavo) =>
                        crate::sync::bitvavo_ledger::sync(&cx.db, self.venues.bitvavo_transport(&credentials, proxy.as_deref()), self.key_id, &credentials, cx.clock,
                                                          self.venues.bitvavo_pause()).await,
                    Some(LedgerSync::Gemini) =>
                        crate::sync::gemini_ledger::sync(&cx.db, self.venues.gemini_transport(&credentials, proxy.as_deref()), self.key_id, &credentials, cx.clock,
                                                         crate::sync::gemini_ledger::TRANSFERS_PAUSE).await,
                    Some(LedgerSync::Bitget) =>
                        crate::sync::bitget_ledger::sync(&cx.db, self.venues.bitget_transport(&credentials, proxy.as_deref()), self.key_id, &credentials, cx.clock).await,
                    Some(LedgerSync::Mexc) =>
                        crate::sync::mexc_ledger::sync(&cx.db, self.venues.mexc_transport(&credentials, proxy.as_deref()), self.key_id, &credentials, cx.clock).await,
                    Some(LedgerSync::Coinbase) =>
                        crate::sync::coinbase_ledger::sync(&cx.db, self.venues.coinbase_transport(&credentials, proxy.as_deref()), self.key_id, &credentials, cx.clock).await,
                    Some(LedgerSync::Hyperliquid) =>
                        crate::sync::hyperliquid_ledger::sync(&cx.db, self.venues.hyperliquid_transport(&credentials, proxy.as_deref()), self.key_id, &credentials, cx.clock).await,
                    Some(LedgerSync::Bybit) =>
                        crate::sync::bybit_ledger::sync(&cx.db, self.venues.bybit_transport(&credentials, proxy.as_deref()), self.key_id, &credentials, cx.clock).await,
                    Some(LedgerSync::Bitrue) =>
                        crate::sync::bitrue_ledger::sync(&cx.db, self.venues.bitrue_transport(&credentials, proxy.as_deref()), self.key_id, &credentials, cx.clock, crate::sync::bitrue_ledger::READ_PAUSE).await,
                    Some(LedgerSync::Kraken) =>
                        crate::sync::kraken_ledger::sync(&cx.db, self.venues.kraken_transport(&credentials, proxy.as_deref()), self.key_id, &credentials, cx.clock,
                                                         crate::sync::kraken_ledger::THROTTLE_WAIT).await,
                    Some(LedgerSync::Bingx) =>
                        crate::sync::bingx_ledger::sync(&cx.db, self.venues.bingx_transport(&credentials, proxy.as_deref()), self.key_id, &credentials, cx.clock).await,
                    Some(LedgerSync::Okx) =>
                        crate::sync::okx_ledger::sync(&cx.db, self.venues.okx_transport(&credentials, proxy.as_deref()), self.key_id, &credentials, cx.clock).await,
                    // Alpaca's, and a key on any other venue: ledger::load_key refuses it as it always did.
                    Some(LedgerSync::Alpaca) | None => ledger::sync_captured(&cx.db, &self.venues.connect(&credentials), self.key_id, &credentials, cx.clock, self.limits, &version).await,
                },
            };
            let wide_settled = matches!(&done, Ok(Ok(out)) if out.wide_settled);
            // What the history-gap step reads as covered (D-GAP-LEDGER-FIRST): an import over several runs, what happened up
            // to its first run, not its last.
            let began = covered.or(match &done { Ok(Ok(out)) => out.began, _ => None });
            let outcome = outcome(done, |out| out.complete);
            // #710: a complete import may enter or end its exchange's duplicate standing (identity::reconsider).
            if outcome == Outcome::Done {
                let (key, at) = (self.key_id, cx.clock.now());
                if let Err(e) = cx.db.run(move |c, _| crate::identity::reconsider_for_key(c, key, at).map_err(|e| e.to_string())).await {
                    crate::engine::log(&format!("[sync] standing of key {key} not reconsidered: {e}"));
                }
                // The rows just read may complete another account's copy of this one (copies::JOB joins it).
                cx.wakers.wake(crate::copies::JOB, None, None);
                // Item 3: a wide completion, recorded apart under the captured version, for Merge and 2.x order recovery
                // (Binance's own completion has recorded its, `binance_pairs::complete`).
                // Every complete read, any scope, records what it covers for the history-gap step (D-GAP-LEDGER-FIRST).
                {
                    let (scope, read_from, at) = (key.to_string(), began.unwrap_or(at), covered.unwrap_or(at));
                    // Not recorded (the key handed its account off since the ledger's commit), the run is no success either:
                    // the scheduler would record one, and end the import, for a key that no longer reads.
                    if let Err(SyncError(e)) = crate::sync::commit_for(&cx.db, &version, move |c| {
                        crate::jobs::state::record_success(c, LEDGER_READ, Some(&scope), read_from).map_err(SyncError)?;
                        if wide_settled { Ok(()) } else { crate::jobs::state::record_success(c, LEDGER_SYNC_WIDE, Some(&scope), at).map_err(SyncError) }
                    }).await {
                        crate::engine::log(&format!("[sync] wide ledger sync of key {key} not recorded: {e}"));
                        return if e == crate::engine::model::CREDENTIALS_CHANGED { Outcome::NothingNew } else { Outcome::Failed(e) };
                    }
                }
            }
            // S-7.7: an import that stopped at its page cap goes on as soon as the runner is free, as 2.x's one job reads the
            // whole history at once; other due jobs run in between.
            if outcome == Outcome::NothingNew { cx.wakers.wake(LEDGER_SYNC, Some(&self.key_id.to_string()), None); return outcome; }
            // 2.x's SyncJob ends in a Tracker::LedgerJob: the user's tracker walks again once the ledger is whole.
            if let Err(e)=crate::tracker::jobs::wake_for_key(&cx,self.key_id).await {return Outcome::Failed(e);}
            outcome

            })).await;
            crate::engine::model::Produced::new(result,Some(version))
            }.await;
            completion
        })
    }
}

/// Rule P7: the job's entry, in one read: whether `key` is its account's reader and in which generation (`Some(Some)`:
/// the run is bound to it). A key whose account another key reads wakes that reader's `job` with its own wakes (`Wakers::forward`; a permission fallback or a
/// fence moved it), and its own run does nothing (`None`). An account no key can read runs unbound (`Some(None)`), as
/// before: the venue sync refuses a key that is not a reading key itself, and a named hand run syncs it whatever it is.
/// Rule N1: a key that waits for its UID read (`sync::waits_for_read`) does nothing, its account no reader or not.
async fn reader_entry(cx: &Cx<'_>, key: i64, job: &'static str, wakes: &[Wake], forward: bool) -> Result<Option<Option<crate::sync::Reader>>, String> {
    let (entry, reader, waits) = cx.db.run(move |c, _| {
        let entry = crate::sync::reader_entry(c, key).map_err(|e| e.0)?;
        let reader = match (&entry, crate::identity::Account::of_key(c, key).map_err(|e| e.to_string())?) {
            (None, Some(account)) => crate::sync::reader_of(c, &account.keys("k")).map_err(|e| e.0)?,
            _ => None,
        };
        let waits = entry.is_none() && reader.is_none() && crate::sync::waits_for_read(c, key).map_err(|e| e.0)?;
        Ok((entry, reader, waits))
    }).await?;
    match (entry, reader) {
        (Some(entry), _) => Ok(Some(Some(entry))),
        // The run's wakes go on as they came (Codex r1 #2): an order stays an order, so an order-woken reader reads narrow.
        (None, Some(r)) => { if forward { cx.wakers.forward(job, Some(&r.to_string()), wakes); } Ok(None) }
        (None, None) if waits => Ok(None),
        (None, None) => Ok(Some(None)),
    }
}

/// A balance read whose key stopped being its account's reading key while it ran (`superseded`): nothing it read is
/// committed, and the run ends as NothingNew under its version.
pub const SUPERSEDED: &str = "superseded balance reader";
/// Whether key `key_id` no longer reads its account's balances: another key of the same account is its reading key
/// (sync::balance_reading_keys). An account none of whose keys reads keeps this key reading.
pub(crate) fn superseded(c: &rusqlite::Connection, key_id: i64) -> Result<Option<i64>, SyncError> {
    let keys = crate::sync::balance_reading_keys(c)?;
    if keys.contains(&key_id) { return Ok(None); }
    let Some(account) = crate::identity::Account::of_key(c, key_id)? else { return Ok(None) };
    for k in keys { if crate::identity::Account::of_key(c, k)? == Some(account) { return Ok(Some(k)); } }
    Ok(None)
}

/// `balance_sync`, scoped by the key: 2.x's `AccountBalance::SyncJob` for one key. It runs nightly at 02:30 UTC
/// (`AccountBalance::SyncAllJob`'s fan-out, recurring key `sync_all_account_balances_job`), after the ledger, or on a
/// manual wake. No retry. The price source is the scheduler's one data-api client, shared (2f S-10).
pub struct BalanceSync<C: Connect> { venues: C, prices: Rc<dyn PriceSource>, key_id: i64 }

impl<C: Connect> BalanceSync<C> {
    pub fn new(venues: C, prices: Rc<dyn PriceSource>, key_id: i64) -> Self { Self { venues, prices, key_id } }
}

impl<C: Connect> Job for BalanceSync<C> {
    fn spec(&self) -> Spec {
        Spec { name: BALANCE_SYNC, scope: Some(self.key_id.to_string()), schedule: Some(Schedule::Daily { hour: 2, minute: 30 }), jitter: Jitter::NONE, retry: Retry::None,
               deadline: DEADLINE }
    }
    fn run<'a>(&'a self,cx:Cx<'a>,wakes:Vec<Wake>)->JobFuture<'a>{ Box::pin(async move{self.run_attributed(cx,wakes).await.value}) }
    fn run_attributed<'a>(&'a self,cx:Cx<'a>,wakes:Vec<Wake>)->AttributedJobFuture<'a>{
        Box::pin(async move {
            // #710 Merge: a key moved beside its new account's reading key keeps its registered daily run; only the reading key
            // writes the account's balances and their provenance (the freshness check names it).
            let key_id = self.key_id;
            // A key whose account reads with another key gives way to it; one whose account has no reading key runs as before.
            let gives_way = cx.db.run(move |c, _| superseded(c, key_id).map_err(|e| e.0)).await;
            let (credentials, version) = match key_credentials(&cx.db, self.key_id).await { Ok(c) => c, Err(SyncError(e)) => return crate::engine::model::Produced::new(Outcome::Failed(e),None) };
            // #710 7a rule P7: the account's reader captures its generation (N7); a key another key reads for does nothing.
            let entry = match reader_entry(&cx, key_id, BALANCE_SYNC, &wakes, true).await { Ok(Some(entry)) => entry, Ok(None) if matches!(gives_way, Ok(None)) => return crate::engine::model::Produced::new(Outcome::NothingNew,Some(version)),
                Ok(None) => None, Err(e) => return crate::engine::model::Produced::new(Outcome::Failed(e),None) };
            match gives_way {
                Ok(None) => {}
                // A run that read nothing, under the key's current version: the scheduler records it, nothing wakes it again.
                // The reader's own job reads now (registered by the wake when the reader changed since the start).
                Ok(Some(reader)) => {
                    cx.wakers.wake(BALANCE_SYNC, Some(&reader.to_string()), None);
                    return crate::engine::model::Produced::new(Outcome::NothingNew, Some(version));
                }
                Err(e) => return crate::engine::model::Produced::new(Outcome::Failed(e), None),
            }
            let result=crate::sync::as_reader(entry, async {
            // As the ledger: from before the first write unit until a complete success, the key's balances may be half
            // written (a run dropped, or a hand run stopped, between two units); a start finding the mark runs the job at once.
            let (key, at) = (self.key_id.to_string(), cx.clock.now());
            // Marked only under the captured version (#710 §6.4): a run whose key moved account is discarded before it marks.
            let (captured, reader) = (version.clone(), crate::sync::current_reader());
            match cx.db.run(move |c, _| {
                let tx = crate::engine::model::immediate(c).map_err(|e| format!("{e:?}"))?;
                if !crate::engine::model::key_is_current(&tx, &captured).map_err(|e| format!("{e:?}"))? { return Ok(false); }
                crate::sync::settle_readers_of_key(&tx, key_id).map_err(|e| e.0)?;
                if let Some(r) = &reader { if !crate::sync::reader_holds(&tx, r).map_err(|e| e.0)? { return Ok(false); } }
                crate::jobs::state::mark_incomplete(&tx, BALANCE_SYNC, Some(&key), at)?;
                tx.commit().map_err(|e| e.to_string())?;
                Ok(true)
            }).await { Ok(true) => {}, Ok(false) => return Outcome::NothingNew, Err(e) => return Outcome::Failed(e) }
            // D-LOW-FUNDS-STATUS: the balances stop being evidence from here; the status bars that read them redraw.
            cx.db.notifications.balances_changed(self.key_id);
            use crate::venue::registry::{self, BalanceSync};
            let done = match venue_of(&cx.db, self.key_id).await {
                Err(e) => Err(e),
                Ok((venue, proxy)) => match registry::row(&venue).and_then(|r| r.balances) {
                    Some(BalanceSync::Binance) =>
                        balances::sync_binance_captured(&cx.db, self.venues.binance_transport(&credentials, proxy.as_deref()), &|t| self.venues.binance_base(t), self.prices.as_ref(), self.key_id, &credentials, cx.clock, &version).await,
                    Some(BalanceSync::Kucoin) =>
                        balances::sync_kucoin_captured(&cx.db, self.venues.kucoin_transport(&credentials, proxy.as_deref()), self.prices.as_ref(), self.key_id, &credentials, cx.clock, &version).await,
                    Some(BalanceSync::Bitvavo) =>
                        balances::sync_bitvavo_captured(&cx.db, self.venues.bitvavo_transport(&credentials, proxy.as_deref()), self.prices.as_ref(), self.key_id, &credentials, cx.clock, &version).await,
                    Some(BalanceSync::Gemini) =>
                        balances::sync_gemini_captured(&cx.db, self.venues.gemini_transport(&credentials, proxy.as_deref()), self.prices.as_ref(), self.key_id, &credentials, cx.clock, &version).await,
                    Some(BalanceSync::Bitget) =>
                        balances::sync_bitget_captured(&cx.db, self.venues.bitget_transport(&credentials, proxy.as_deref()), self.prices.as_ref(), self.key_id, &credentials, cx.clock, &version).await,
                    Some(BalanceSync::Mexc) =>
                        balances::sync_mexc_captured(&cx.db, self.venues.mexc_transport(&credentials, proxy.as_deref()), self.prices.as_ref(), self.key_id, &credentials, cx.clock, &version).await,
                    Some(BalanceSync::Coinbase) =>
                        balances::sync_coinbase_captured(&cx.db, self.venues.coinbase_transport(&credentials, proxy.as_deref()), self.prices.as_ref(), self.key_id, &credentials, cx.clock, &version).await,
                    Some(BalanceSync::Hyperliquid) =>
                        balances::sync_hyperliquid_captured(&cx.db, self.venues.hyperliquid_transport(&credentials, proxy.as_deref()), self.prices.as_ref(), self.key_id, &credentials, cx.clock, &version).await,
                    Some(BalanceSync::Bybit) =>
                        balances::sync_bybit_captured(&cx.db, self.venues.bybit_transport(&credentials, proxy.as_deref()), self.prices.as_ref(), self.key_id, &credentials, cx.clock, &version).await,
                    Some(BalanceSync::Bitrue) =>
                        balances::sync_bitrue_captured(&cx.db, self.venues.bitrue_transport(&credentials, proxy.as_deref()), self.prices.as_ref(), self.key_id, &credentials, cx.clock, &version).await,
                    Some(BalanceSync::Kraken) =>
                        balances::sync_kraken_captured(&cx.db, self.venues.kraken_transport(&credentials, proxy.as_deref()), self.prices.as_ref(), self.key_id, &credentials, cx.clock, &version).await,
                    Some(BalanceSync::Bingx) =>
                        balances::sync_bingx_captured(&cx.db, self.venues.bingx_transport(&credentials, proxy.as_deref()), self.prices.as_ref(), self.key_id, &credentials, cx.clock, &version).await,
                    Some(BalanceSync::Okx) =>
                        balances::sync_okx_captured(&cx.db, self.venues.okx_transport(&credentials, proxy.as_deref()), self.prices.as_ref(), self.key_id, &credentials, cx.clock, &version).await,
                    // The key's process-wide login (its LST and brokerage session kept across runs).
                    Some(BalanceSync::Ibkr) => match credentials.ibkr.as_deref().map(|m| crate::venue::ibkr::login(&version, m)) {
                        Some(Ok(login)) => balances::sync_ibkr_captured(&cx.db, self.venues.ibkr_transport(login.clone(), proxy.as_deref()), login, self.prices.as_ref(), self.key_id, &credentials, cx.clock, &version).await,
                        _ => Err(SyncError(format!("api key {} has no usable IBKR session material", self.key_id))),
                    },
                    // Alpaca's, and a key on any other venue: the Alpaca sync's load_key refuses it as it always did.
                    Some(BalanceSync::Alpaca) | None => balances::sync_captured(&cx.db, &self.venues.connect(&credentials), self.prices.as_ref(), self.key_id, &credentials, cx.clock, &version).await,
                },
            };
            // Its key stopped reading while it ran: nothing was committed, and the reader's own job reads.
            let outcome = match &done { Err(SyncError(e)) if e == SUPERSEDED => Outcome::NothingNew, _ => outcome(done, |_| true) };
            if outcome == Outcome::NothingNew {
                let key_id = self.key_id;
                if let Ok(Some(reader)) = cx.db.run(move |c, _| superseded(c, key_id).map_err(|e| e.0)).await {
                    cx.wakers.wake(BALANCE_SYNC, Some(&reader.to_string()), None);
                    return outcome;
                }
            }
            // #710: a pair that may be one venue account keeps the verdict of its comparable reads; a partner whose read is too
            // far off is read now, so the two stay comparable.
            if outcome == Outcome::Done {
                let (key, at) = (self.key_id, cx.clock.now());
                match cx.db.run(move |c, _| {
                    let partners = crate::identity::after_balance_read(c, key, at).map_err(|e| e.to_string())?;
                    // A standing pair's live check needs both reads: the merge job tries the user's pairs with this one.
                    let standing = crate::identity::standings_ready(c).map_err(|e| e.to_string())? && c.query_row(
                        "SELECT EXISTS(SELECT 1 FROM exchange_account_standings x JOIN api_keys k ON k.user_id = x.user_id WHERE k.id = ?1)", [key], |r| r.get::<_, bool>(0)).map_err(|e| e.to_string())?;
                    Ok((partners, standing))
                }).await {
                    Ok((partners, standing)) => {
                        for partner in partners { cx.wakers.wake(BALANCE_SYNC, Some(&partner.to_string()), None); }
                        if standing { cx.wakers.wake(crate::copies::JOB, None, None); }
                    }
                    Err(e) => crate::engine::log(&format!("[sync] standing of key {key} not reconsidered: {e}")),
                }
            }
            // 2.x's AccountBalance::SyncJob ends in PortfolioSnapshot.record!, whatever the sync did: the user's tracker
            // rewrites today's rows.
            if outcome == Outcome::NothingNew { cx.wakers.wake(BALANCE_SYNC, Some(&self.key_id.to_string()), None); }
            else if let Err(e)=crate::tracker::jobs::wake_for_key(&cx,self.key_id).await {return Outcome::Failed(e);}
            outcome

            }).await;
            crate::engine::model::Produced::new(result,Some(version))
        })
    }
}

/// The jobs of an install, for the scheduler's start: per reading Alpaca, Binance, Binance.US, KuCoin, Bitvavo or MEXC key (`ApiKey.reading`,
/// what 2.x's nightly jobs iterate) one ledger job and one balance job, every ledger job before every balance job, so jobs due together run in 2.x's order. New scopes are registered by the same constructors on their first wake.
pub fn register<C: Connect + Clone + 'static>(c: &Connection, venues: &C, prices: Rc<dyn PriceSource>) -> Result<Vec<Box<dyn Job>>, SyncError> {
    seed_wide(c, chrono::Utc::now()).map_err(SyncError)?;
    let mut jobs: Vec<Box<dyn Job>> = vec![];
    for key in ledger_reading_keys(c)? { jobs.push(Box::new(LedgerSync::new(venues.clone(), key).beside())); }
    for key in balance_reading_keys(c)? { jobs.push(Box::new(BalanceSync::new(venues.clone(), prices.clone(), key))); }
    jobs.push(Box::new(ScopeFactory { venues: venues.clone(), prices }));
    // A completed ledger sync wakes it: registered wherever the syncs are.
    jobs.push(Box::new(crate::copies::Copies::default()));
    Ok(jobs)
}

/// Item 3 (Codex r1 #3), once per install, at the start before any ledger sync runs (so before any can read narrow): every
/// ledger sync before the wide record read wide, so each key's last ledger success is its last wide one, kept for Merge and
/// 2.x order recovery. A wide record already there is kept. The unscoped `ledger_sync_wide` row marks it done.
pub fn seed_wide(c: &Connection, now: chrono::DateTime<chrono::Utc>) -> Result<(), String> {
    use crate::jobs::state;
    if state::find(c, LEDGER_SYNC_WIDE, None)?.is_some() { return Ok(()); }
    let tx = c.unchecked_transaction().map_err(|e| e.to_string())?;
    for (name, s) in state::all(&tx)? {
        let (Some(key), Some(at)) = (name.strip_prefix("ledger_sync:"), s.last_success_at) else { continue };
        if state::find(&tx, LEDGER_SYNC_WIDE, Some(key))?.is_none() { state::record_success(&tx, LEDGER_SYNC_WIDE, Some(key), at)?; }
    }
    state::record_run(&tx, LEDGER_SYNC_WIDE, None, now)?;
    tx.commit().map_err(|e| e.to_string())
}

struct ScopeFactory<C: Connect> { venues:C, prices:Rc<dyn PriceSource> }
impl<C: Connect + Clone + 'static> Job for ScopeFactory<C> {
    fn manual(&self)->bool { false }
    fn spec(&self)->Spec { Spec{name:"credential_scope_factory",scope:None,schedule:None,jitter:Jitter::NONE,retry:Retry::None,deadline:DEADLINE} }
    fn spawn(&self,name:&str,scope:Option<&str>)->Option<Box<dyn Job>> {
        let id=scope?.parse::<i64>().ok().filter(|id|*id>0)?;
        match name {
            API_KEY_VALIDATOR => Some(Box::new(Validator{venues:self.venues.clone(),key_id:id})),
            LEDGER_SYNC => Some(Box::new(LedgerSync::new(self.venues.clone(),id).beside())),
            BALANCE_SYNC => Some(Box::new(BalanceSync::new(self.venues.clone(),self.prices.clone(),id))),
            _ => None,
        }
    }
    fn run<'a>(&'a self,_cx:Cx<'a>,_wakes:Vec<Wake>)->JobFuture<'a> {Box::pin(async {Outcome::Failed("scope factory cannot run as a job".into())})}
}

/// 2.x ApiKeyValidatorJob: validate a committed credential, then enqueue its trading balance sync.
pub struct Validator<C:Connect>{pub venues:C,pub key_id:i64}
impl<C:Connect> Job for Validator<C>{
    fn spec(&self)->Spec{Spec{name:API_KEY_VALIDATOR,scope:Some(self.key_id.to_string()),schedule:None,jitter:Jitter::NONE,retry:Retry::None,deadline:DEADLINE}}
    fn run<'a>(&'a self,cx:Cx<'a>,wakes:Vec<Wake>)->JobFuture<'a>{ Box::pin(async move{self.run_attributed(cx,wakes).await.value}) }
    fn run_attributed<'a>(&'a self,cx:Cx<'a>,_wakes:Vec<Wake>)->AttributedJobFuture<'a>{
        Box::pin(async move {
        let id=self.key_id;
        let (credentials,version,values)=match cx.db.run(move|c,cipher|super::validation_material(c,cipher,id).map_err(|e|e.0)).await{Ok(v)=>v,Err(e)=>return crate::engine::model::Produced::new(Outcome::Failed(e),None)};
        // #710 7b §2: an IBKR check's read numbered in its login's order.
        let reads=cx.db.run({let credentials=credentials.clone();move|c,cipher|Ok(crate::venue::ibkr_account::reads(c,cipher,&credentials))}).await.unwrap_or_else(|_|Some(crate::venue::ibkr_account::Reads::closed()));
        let handle=crate::web::settings::validator::ValidationHandle::stored(credentials,version).with_reads(reads);
        let before_result=|value|crate::engine::model::Produced::new(value,Some(handle.producer().clone()));
        let (exchange,name)=match cx.db.run(move|c,_|c.query_row("SELECT e.type,e.name FROM api_keys k JOIN exchanges e ON e.id=k.exchange_id WHERE k.id=?1",[id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?.unwrap_or_default()))).map_err(|_|"cannot read credential exchange".into())).await{Ok(e)=>e,Err(e)=>return before_result(Outcome::Failed(e))};
        let checked=crate::venue::registry::key_check_proxy(&exchange);
        if exchange!=ALPACA&&checked.is_none(){return before_result(Outcome::Failed("credential validation unavailable for this exchange".into()))}
        let kind=match cx.db.run(move|c,_|c.query_row("SELECT key_type FROM api_keys WHERE id=?1",[id],|r|r.get::<_,i64>(0)).map_err(|_|"cannot read credential capability".into())).await{Ok(k)=>k,Err(e)=>return before_result(Outcome::Failed(e))};
        // ApiKey#get_validity: Alpaca's account read, or the venue's own key check through its proxy (ExchangeProxy.for).
        let (result,identity)=if let Some(proxy)=checked {
            let stored=match cx.db.run(move|c,cipher|crate::app_config::get(c,cipher,&format!("proxy_{proxy}")).map_err(|_|format!("the {proxy} proxy setting is unreadable"))).await{Ok(s)=>s,Err(e)=>return before_result(Outcome::Failed(e))};
            let egress=self.venues.key_check_egress(&exchange,stored);
            match egress {
                Ok((base,client))=>handle.check_via(&exchange,&base,Ok(client),kind).await,
                Err(why)=>handle.check_via(&exchange,"",Err(why),kind).await,
            }
        } else {
            let venue=self.venues.connect(handle.credentials());
            match handle.check(&venue.urls().trading,kind).await{Ok(v)=>v,Err(_)=>return before_result(Outcome::Failed("credential validation unavailable".into()))}
        };
        use crate::web::settings::validator::Validity;
        // ApiKey#update_status!: a permission problem is incorrect; a failure leaves the key pending, its reason logged.
        let account=match &result.value{Validity::Account(account)=>Some(account.clone()),_=>None};
        let status=result.map(|result|match result{Validity::Correct|Validity::Account(_)=>(1,None),Validity::PendingActivation=>(3,None),
            Validity::Incorrect=>{crate::engine::log(&format!("[{name}] API key validation: incorrect key"));(2,Some("incorrect key".to_string()))},
            Validity::Permissions{..}=>(2,Some("incorrect key".to_string())),
            Validity::Pending(e)=>{let stored=crate::web::settings::keys::scrub(&e.summary(),&values);let logged=crate::venue::http::logged(crate::web::settings::keys::scrub(&e.log_text(),&values),||stored.clone());crate::engine::log(&format!("[{name}] API key validation failed: {logged}"));(0,Some(stored))}});
        // D-IBKR-INCONCLUSIVE: an IBKR check with no verdict (IBKR down, a timeout, a busy login) writes nothing. 2.x writes
        // pending_validation, and nothing would validate the key again: it would leave every sync and the startup validation.
        if exchange==crate::venue::ibkr::IBKR && status.value.0==0 { return crate::engine::model::Produced::new(Outcome::Failed(status.value.1.clone().unwrap_or_default()),status.origin().clone()); }
        let origin=status.origin().clone();
        let Some(version)=origin.clone() else{return crate::engine::model::Produced::new(Outcome::NothingNew,None)};
        let error=status.value.1.clone();
        // ApiKeyValidator: only a correct key's balances are synced (a key awaiting IBKR activation waits, unlogged).
        let correct=status.value.0==1;
        let status=status.map(|(status,_)|status);
        let outcome=async {
        let at=cx.clock.now();
        let (credentials,version_read)=(handle.credentials().clone(),handle.producer().clone());
        let venue=exchange.clone();
        let verdict=handle.taken();
        let okx_region=handle.okx_region();
        // PLAN-okx-eea R3.2: the version this commit leaves (the host is the only thing it moves, under the version check),
        // recorded as this run's, so a Global -> EEA move is this run's success.
        let after=okx_region.map(|to|version.clone().with_okx_region_moved(credentials.okx_region,to));
        let moved=match super::commit_record_for(&cx.db,&version,move|c,cipher|{
            // #710 7b §2: a later read of the login decides; this verdict writes nothing.
            if !crate::venue::ibkr_account::verdict_current(c,&verdict)? {return Err(SyncError(STALE_READ.into()));}
            let named=match &identity {Some(crate::identity::Observed::Read(read))=>Some(read.clone()),_=>None};
            // #710 7a rules K5/M4, as the web recheck: the check may make the key (or another) its account's reader.
            let generations=crate::identity::generations_of_key(c,id).map_err(SyncError)?;
            let kept=crate::web::settings::keys::transient_kept(c,id,&venue,status.value,identity.as_ref())?;
            let status=crate::web::settings::keys::bound_status(c,cipher,id,status.clone().map(|_|kept),account.as_deref(),at)?;
            crate::venue::ibkr_account::commit_verdict(c,cipher,&verdict,named.as_ref())?;
            crate::web::settings::keys::store_status(c,&status,id,at)?;
            // PLAN-okx-eea R2.1: the host that authenticated the key; none (a timeout, 50110) leaves it as it is.
            if let Some(region)=okx_region {crate::venue::okx::set_key_region(c,id,region)?;}
            if let Some(observed)=&identity{crate::identity::record(c,cipher,id,&credentials,&version_read,observed,at).map_err(SyncError)?;}
            super::settle_readers_of_key(c,id)?;
            Ok((crate::identity::moved_readers(c,id,&generations).map_err(SyncError)?,true))
        }).await{
            Ok(moved)=>moved,
            Err(SyncError(e)) if e==crate::engine::model::CREDENTIALS_CHANGED=>{cx.wakers.wake(API_KEY_VALIDATOR,Some(&id.to_string()),None);return (Outcome::NothingNew,None);}
            Err(SyncError(e)) if e==STALE_READ=>return (Outcome::NothingNew,None),
            Err(SyncError(e))=>return (Outcome::Failed(e),None),
        };
        cx.wakers.wake_engine();
        for k in moved {for job in [LEDGER_SYNC,BALANCE_SYNC] {cx.wakers.wake(job,Some(&k.to_string()),None);}}
        if let Some(error)=error {return (Outcome::Failed(error),after)}
        if kind==0 && correct {cx.wakers.wake(BALANCE_SYNC,Some(&id.to_string()),None);}
        (Outcome::Done,after)
        }.await;
        let (outcome,after)=outcome;
        let origin=after.or(origin);
        crate::engine::model::Produced::new(outcome,origin)
        })}

}

/// #710 7b §2: a verdict whose read is no longer its login's latest (another read decides): nothing written.
pub const STALE_READ: &str = "a later IBKR read of this login decides; this one's verdict is not used";

/// The correct IBKR keys with no binding (keys 2.x left): each is validated at start (API_KEY_VALIDATOR, the key check
/// that binds), so its account is known before anything reads it.
/// #710 7b rule 7: and the fenced ones (a read named another account), so a login that opens their account again lifts the
/// fence at start, with no user action.
pub fn unbound_ibkr_keys(c: &Connection) -> rusqlite::Result<Vec<i64>> {
    let fenced = crate::identity::fenced_sql(c, "k").map_err(|e| rusqlite::Error::InvalidParameterName(format!("{e:?}")))?;
    let mut s = c.prepare(&format!("SELECT k.id FROM api_keys k JOIN exchanges e ON e.id = k.exchange_id WHERE k.status = 1 AND k.key_type = 0 AND e.type = ?1
                           AND (NOT EXISTS (SELECT 1 FROM ibkr_bindings b WHERE b.api_key_id = k.id) OR {fenced}) ORDER BY k.id"))?;
    let ids = s.query_map([crate::venue::ibkr::IBKR], |r| r.get(0))?.collect();
    ids
}

/// Ibkr::CheckActivationJob's name (config/recurring.yml `ibkr_check_activation_job`).
pub const IBKR_ACTIVATION: &str = "ibkr_check_activation";

/// Ibkr::CheckActivationJob, every 6 hours at :17: each IBKR key awaiting activation is checked again, and one IBKR now
/// answers for is marked correct (and bound to its account); its parked bots resume on their next tick. Nothing else is
/// written: a key still waiting stays as it is, unlogged (the waiting is the key's state, not news). A check that fails,
/// and a key waiting past ApiKey::ACTIVATION_DEADLINE (14 days), are logged. D-IBKR-ACCOUNT: a login that now holds several
/// accounts, or names another account than the bound one, is marked incorrect and logged.
pub struct IbkrActivation<C: Connect> { pub venues: C }
impl<C: Connect> Job for IbkrActivation<C> {
    fn spec(&self) -> Spec {
        Spec { name: IBKR_ACTIVATION, scope: None, schedule: Some(Schedule::EveryHours { every: 6, minute: 17 }), jitter: Jitter::NONE, retry: Retry::None, deadline: DEADLINE }
    }
    fn run<'a>(&'a self, cx: Cx<'a>, _wakes: Vec<Wake>) -> JobFuture<'a> {
        Box::pin(async move {
            use crate::web::settings::validator::{ValidationHandle, Validity};
            let ibkr = crate::venue::ibkr::IBKR;
            // #710 7b rule 7: with the keys awaiting activation, every IBKR key a read fenced (or a 7a check refused) and every
            // one that has not named its account: each is checked again, so the fence lifts once the login opens its account.
            // r6: and every correct, bound, unfenced key whose login's latest read was not acted on (none since 7b, or one cut
            // short: a crash, an inconclusive answer), so a hold without an accounts read of its own may send again (rule 12b).
            let pending = cx.db.run(move |c, _| {
                let fenced = crate::identity::fenced_sql(c, "k").map_err(|e| e.to_string())?;
                let mut s = c.prepare(&format!("SELECT k.id, k.updated_at, k.status, k.status = 1 AND NOT {fenced} AND EXISTS (SELECT 1 FROM ibkr_bindings b WHERE b.api_key_id = k.id)
                                                FROM api_keys k JOIN exchanges e ON e.id = k.exchange_id WHERE e.type = ?1 AND k.key_type = 0 AND k.status IN (1, 2, 3) ORDER BY k.id")).map_err(|e| e.to_string())?;
                let rows = s.query_map([ibkr], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, bool>(3)?))).map_err(|e| e.to_string())?;
                let keys = rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
                Ok((keys, crate::venue::ibkr_account::awaiting(c).map_err(|e| e.to_string())?))
            }).await;
            let (pending, registrations) = match pending { Ok(p) => p, Err(e) => return Outcome::Failed(e) };
            let mut activated = false;
            let mut checked = !registrations.is_empty();
            for (id, updated_at, was, settled) in pending {
                let log = |line: &str| crate::engine::log(&format!("[IBKR] api_key={id} {line}"));
                if was == 3 && crate::codec::parse_time(&updated_at).is_ok_and(|at| at <= cx.clock.now() - chrono::Duration::days(14)) {
                    log("has waited for IBKR's activation past 14 days; a registration this old will not activate: connect again");
                }
                let material = cx.db.run(move |c, cipher| super::validation_material(c, cipher, id).map_err(|e| e.0)).await;
                let (credentials, version, values) = match material { Ok(m) => m, Err(e) => { log(&format!("activation check failed: {e}")); continue } };
                let reads = cx.db.run({ let credentials = credentials.clone(); move |c, cipher| Ok(crate::venue::ibkr_account::reads(c, cipher, &credentials)) }).await.unwrap_or_else(|_| Some(crate::venue::ibkr_account::Reads::closed()));
                // A connected key whose login's latest read named its account needs no check (unnumbered: as before 7b).
                if settled && reads.as_ref().is_none_or(|r| r.authorized(id)) { continue; }
                checked = true;
                let handle = ValidationHandle::stored(credentials, version.clone()).with_reads(reads);
                let stored = cx.db.run(|c, cipher| crate::app_config::get(c, cipher, "proxy_ibkr").map_err(|_| "the ibkr proxy setting is unreadable".to_string())).await;
                let egress = stored.and_then(|stored| self.venues.key_check_egress(ibkr, stored));
                let (result, observed) = match egress {
                    Ok((base, client)) => handle.check_via(ibkr, &base, Ok(client), 0).await,
                    Err(why) => handle.check_via(ibkr, "", Err(why), 0).await,
                };
                let status = match &result.value {
                    Validity::Account(_) | Validity::Correct => 1,
                    Validity::Incorrect | Validity::Permissions { .. } => 2,
                    Validity::PendingActivation => continue,
                    Validity::Pending(e) => { log(&format!("activation check failed: {}", crate::venue::http::logged(crate::web::settings::keys::scrub(&e.log_text(), &values), || crate::web::settings::keys::scrub(&e.summary(), &values)))); continue }
                };
                let account = match &result.value { Validity::Account(a) => Some(a.clone()), _ => None };
                // A key whose state the check would not change is left as it is (a waiting or refused key stays unlogged).
                if status == was && account.is_none() { continue; }
                let status = result.map(|_| status);
                let at = cx.clock.now();
                let (credentials, read_with, verdict) = (handle.credentials().clone(), handle.producer().clone(), handle.taken());
                // #710 7b rule 7: committed as a key's own check is (`commit_record_for` admits a fenced producer), the read
                // recorded with it: a read naming the bound account lifts the fence, another sets it. §2: only while it is
                // its login's latest read.
                let stored = super::commit_record_for(&cx.db, &version, move |c, cipher| {
                    if !crate::venue::ibkr_account::verdict_current(c, &verdict)? { return Err(SyncError(STALE_READ.into())); }
                    let named = match &observed { Some(crate::identity::Observed::Read(read)) => Some(read.clone()), _ => None };
                    let status = crate::web::settings::keys::bound_status(c, cipher, id, status, account.as_deref(), at)?;
                    crate::venue::ibkr_account::commit_verdict(c, cipher, &verdict, named.as_ref())?;
                    crate::web::settings::keys::store_status(c, &status, id, at)?;
                    if let Some(observed) = &observed { crate::identity::record(c, cipher, id, &credentials, &read_with, observed, at).map_err(SyncError)?; }
                    let fenced: bool = c.query_row(&format!("SELECT {} FROM api_keys k WHERE k.id = ?1", crate::identity::fenced_sql(c, "k")?), [id], |r| r.get(0))?;
                    Ok(((status.value, fenced), true))
                }).await;
                match stored {
                    Ok((1, false)) => {
                        log(if was == 1 { "opens its account again" } else { "activated; parked bots will resume" });
                        activated = true;
                        // Its balance sync is registered now (the scope factory), not at the next start.
                        cx.wakers.wake(BALANCE_SYNC, Some(&id.to_string()), None);
                    }
                    Ok((1, true)) => { if was != 1 { log("activated, but the login opens another account than this connection's"); } activated = true; }
                    Ok(_) => { if was != 2 { log("is incorrect: IBKR names no single account this connection can use"); } activated = true; }
                    Err(SyncError(e)) if e == crate::engine::model::CREDENTIALS_CHANGED || e == STALE_READ => {}
                    Err(SyncError(e)) => return Outcome::Failed(e),
                }
            }
            // #710 7b rule 5: a registration IBKR has activated becomes its account's key as its save would make it, unless
            // that needs the user (a question, rule 4's wait): then it waits for the user's resubmit.
            for reg in registrations {
                let log = |line: &str| crate::engine::log(&format!("[IBKR] registration {reg} {line}"));
                let found = cx.db.run(move |c, cipher| {
                    let Some(r) = crate::venue::ibkr_account::registration(c, cipher, reg)? else { return Ok(None) };
                    let reads = crate::venue::ibkr_account::reads(c, cipher, &r.credentials);
                    Ok(Some((r, reads)))
                }).await;
                let (r, reads) = match found { Ok(Some(f)) => f, Ok(None) => continue, Err(e) => { log(&format!("activation check failed: {e}")); continue } };
                let producer = r.producer.clone();
                let values: Vec<Option<String>> = r.credentials.redaction_values.iter().cloned().map(Some).collect();
                let handle = ValidationHandle::stored(r.credentials, producer).with_reads(reads);
                let stored = cx.db.run(|c, cipher| crate::app_config::get(c, cipher, "proxy_ibkr").map_err(|_| "the ibkr proxy setting is unreadable".to_string())).await;
                let egress = stored.and_then(|stored| self.venues.key_check_egress(ibkr, stored));
                let (result, _) = match egress {
                    Ok((base, client)) => handle.check_via(ibkr, &base, Ok(client), 0).await,
                    Err(why) => handle.check_via(ibkr, "", Err(why), 0).await,
                };
                let account = match &result.value {
                    Validity::Account(a) => a.clone(),
                    Validity::PendingActivation => continue,
                    Validity::Pending(e) => { log(&format!("activation check failed: {}", crate::venue::http::logged(crate::web::settings::keys::scrub(&e.log_text(), &values), || crate::web::settings::keys::scrub(&e.summary(), &values)))); continue }
                    _ => { log("is incorrect: IBKR names no single account this connection can use"); continue }
                };
                let (verdict, revision, at) = (handle.taken(), r.revision, cx.clock.now());
                let finished = cx.db.run(move |c, cipher| crate::web::settings::keys::finish_registration(c, cipher, reg, revision, &account, &verdict, at).map_err(|e| format!("{e:?}"))).await;
                match finished {
                    Ok(crate::web::settings::keys::Finished::Key(id)) => {
                        log(&format!("activated: api_key={id}"));
                        activated = true;
                        cx.wakers.wake(BALANCE_SYNC, Some(&id.to_string()), None);
                    }
                    Ok(crate::web::settings::keys::Finished::Waits(why)) => log(&format!("activated; waits for the user: {}", why.trim_start_matches('\u{0}'))),
                    // Branch r1 #10: the user's later save of its slot stands; the registration is gone.
                    Ok(crate::web::settings::keys::Finished::Closed(why)) => log(&format!("closed: {why}")),
                    Err(e) => log(&format!("activation failed: {e}")),
                }
            }
            if activated { cx.wakers.wake_engine(); }
            if checked { Outcome::Done } else { Outcome::NothingNew }
        })
    }
}

