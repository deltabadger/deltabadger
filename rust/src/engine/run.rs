//! The engine loop. No job table: each pass re-reads the working bots (UI changes are seen within a minute),
//! ticks the due ones, and sleeps until the earliest next event. What 2.x would hold in Solid Queue —
//! follow-up polls, retries — is kept in memory and rebuilt from the database on start.
use super::events::{EngineEvent, EngineEvents};
use super::schedule::checkpoints;
use super::tick::{self, Attempts, PriceCache, TickContext, TickOutcome};
use super::{amount, eligibility, model, placement, polling, Clock, EngineError};
use crate::crypto::Cipher;
use crate::lease::EngineLock;
use crate::venue::VenueFactory;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::Notify;

const IDLE_US: i64 = 60_000_000;
const AFTER_CHECKPOINT_US: i64 = 1_000;
const POLL_AFTER_US: i64 = 5_000_000;
const RECONCILE_EVERY_US: i64 = 30_000_000;
/// How often reversal reserves and liquidation orders are scanned, beside every engine start.
const SETTLE_SCAN_EVERY_US: i64 = 600_000_000;
/// How long a bot refused for stale reference data waits before it is ticked again. 2.x's catalog sync runs once a day and the
/// bound is 49 h, so 5 minutes delays the first tick after a refresh by at most 5 minutes for 12 staleness reads an hour.
pub const STALE_RECHECK_US: i64 = 300_000_000;

type CacheInsertStep=Box<dyn FnOnce(&Connection)->Result<(),EngineError>>;

pub struct Engine<F: VenueFactory> {
    pub primary: Connection, pub factory: F, pub cipher: Cipher, pub lock: EngineLock,
    started: bool,
    attempts: HashMap<i64, model::Produced<Attempts>>,
    run_keys: HashMap<i64, model::RunIdentity>,
    retry_at: HashMap<i64, model::Produced<i64>>,
    closed_until: HashMap<i64, (model::Produced<i64>, serde_json::Value)>,
    /// When a bot paused by its price rule is checked next (Bot::PriceLimitCheckJob's chain), µs. Rebuilt at start: a paused
    /// bot is checked at once, or at Repair's next pass when its chain died (conditions::DEAD).
    condition_at: HashMap<i64, i64>,
    cache_insert_step: Option<CacheInsertStep>,
    /// Follow-up polls owed, one per ORDER (FetchAndUpdateOrderJob): tx id → (bot, due time, that job's own retry counters).
    polls: HashMap<i64, model::Produced<(i64, i64, Attempts)>>,
    reconcile_at: HashMap<i64, model::Produced<i64>>,
    /// 2.x's 5 s price cache, shared by every tick of this process.
    prices: PriceCache,
    /// Set by the first `step`: an Alpaca absence is trusted only a full margin (20 min) after it (placement::recover_since).
    process_start: Option<DateTime<Utc>>,
    /// The unresolved order (its client order id) each bot's open pages were told to ask about: told once (`ask_owners`).
    asked: HashMap<i64, String>,
    /// Notified to make the loop step now (a stop request; the web UI after it starts or stops a bot).
    wake: Arc<Notify>,
    stop: Arc<AtomicBool>,
    /// The awaitable side of `stop`, for the parts of `serve` beside the engine (`Shutdown::requested`).
    stopped: Arc<tokio::sync::watch::Sender<bool>>,
    /// Set by `supervisor::serve`: every other writer of `bots` in this process runs `eligibility::guard` before it
    /// commits, so a pass that finds the install ineligible means one skipped it.
    pub(crate) writers_guarded: bool,
    /// Bots whose tick was refused for stale reference data, by the source named: logged once, not on every pass.
    stale_logged: HashMap<i64, &'static str>,
    /// Bots refused for a persisted deferral this build cannot read: logged once, not on every pass.
    defer_refused: HashSet<i64>,
    /// Told after each tick what it recorded, never called into.
    events: EngineEvents,
    /// When the reversal and composition settle scans run next (0: at the first pass).
    settle_scan_at: i64,
    /// Bot::EvaluateRebalancersJob's next fire (`30 */4 * * *`), in memory: set at the first pass to the first fire after it,
    /// so a fire missed while the engine was down is not run late (Solid Queue does not backfill a recurring task either).
    rebalance_at: Option<i64>,
    /// D-REBALANCE-INSTANT-BUY: the (bot, filled sell) pairs already run at once; one try per sell, then the fire's.
    owed_buys: std::collections::HashSet<(i64, i64)>,
    /// The composition resyncs' retry waits and once-only logs.
    resyncs: Resyncs,
    /// D-REBALANCE-ON-START, this pass only: the bots the fire or an owed buy evaluated (a request skips them), and the
    /// working bots `step_bot` ran, with the run generation it read (a request waits for a bot's tick to go first).
    rebalanced: HashSet<i64>,
    stepped: HashMap<i64, i64>,
    /// The last process's API order requests are still unswept: none is taken until they are (api_orders::sweep_orders).
    sweep_pending: bool,
}

/// What `resync_bot` keeps between passes, in memory (a restart grants a fresh retry budget, which 2.x's timing allows).
#[derive(Default)]
pub struct Resyncs {
    /// A resync's retry (Alpaca transport failures only): failed attempts and when the next one runs, µs.
    retry: HashMap<i64, (u32, i64)>,
    /// Bots whose pending resync is left to 2.x (outside this engine's slice) or keeps failing here: logged once.
    logged: HashSet<i64>,
    /// The RankingMissing wakes sent in this process (index::ranking_wake), by the tick and the resync alike.
    ranking_sent: HashSet<super::index::WakeKey>,
    /// The RankingMissing wakes a resync owes, sent by `run_resyncs` once it returns.
    ranking_owed: Vec<String>,
}
impl Resyncs {
    /// When the bot's resync is tried again, µs, if it waits for a retry.
    pub fn retry_at(&self, id: i64) -> Option<i64> { self.retry.get(&id).map(|(_, at)| *at) }
    /// The RankingMissing wakes owed since the last call (the followed external ids), for its caller to send.
    pub fn take_ranking_wakes(&mut self) -> Vec<String> { std::mem::take(&mut self.ranking_owed) }
}

impl<F: VenueFactory> Engine<F> {
    /// Built before the web serves (`supervisor::serve`), so an API order request or an in-progress Idempotency-Key still in
    /// the database belongs to a process that died: it is settled here (api_orders::sweep_at_start), never taken.
    pub fn new(primary: Connection, factory: F, cipher: Cipher, lock: EngineLock) -> Self {
        let built = Utc::now();
        let sweep_pending = match super::api_orders::sweep_at_start(&primary, built) {
            Ok(()) => false,
            Err(err) => { super::log(&format!("[engine] the API order requests and Idempotency-Keys of the last process were not swept: {err:?}; \
                                               the requests are retried before any is taken, the keys at the next start")); true }
        };
        Self { sweep_pending, primary, factory, cipher, lock, started: false, attempts: HashMap::new(), run_keys: HashMap::new(), retry_at: HashMap::new(), closed_until: HashMap::new(), condition_at: HashMap::new(), cache_insert_step:None, polls: HashMap::new(), reconcile_at: HashMap::new(),
               prices: PriceCache::default(), process_start: None, asked: HashMap::new(), wake: Arc::new(Notify::new()), stop: Arc::new(AtomicBool::new(false)),
               stopped: Arc::new(tokio::sync::watch::Sender::new(false)), writers_guarded: false, stale_logged: HashMap::new(), defer_refused: HashSet::new(),
               events: EngineEvents::default(), settle_scan_at: 0, rebalance_at: None, owed_buys: Default::default(), resyncs: Resyncs::default(),
               rebalanced: HashSet::new(), stepped: HashMap::new() }
    }
    /// Tests only: the start sweep failed, so the next pass retries it (api_orders::sweep_orders).
    #[doc(hidden)] pub fn inject_sweep_pending(&mut self) { self.sweep_pending = true; }
    #[doc(hidden)] pub fn inject_cache_insert_step(&mut self, step: impl FnOnce(&Connection)->Result<(),EngineError> + 'static) { self.cache_insert_step=Some(Box::new(step)); }
    pub fn wake_handle(&self) -> Arc<Notify> { self.wake.clone() }
    /// A receiver of every event this engine sends from now on. Taken before `run::run` consumes the engine.
    pub fn subscribe(&mut self) -> UnboundedReceiver<EngineEvent> { self.events.subscribe() }
    /// The events `wants` accepts (`EngineEvents::subscribe_to`).
    pub fn subscribe_to(&mut self, wants: fn(&EngineEvent) -> bool) -> UnboundedReceiver<EngineEvent> { self.events.subscribe_to(wants) }
    pub fn stop_handle(&self) -> Shutdown { Shutdown { flag: self.stop.clone(), wake: self.wake.clone(), stopped: self.stopped.clone() } }
    fn stopping(&self) -> bool { self.stop.load(Ordering::SeqCst) }
    /// Tests only: the rebalancers' next fire, as if the engine had started before it.
    #[doc(hidden)] pub fn inject_rebalance_at(&mut self, at: DateTime<Utc>) { self.rebalance_at = Some(at.timestamp_micros()); }
    #[doc(hidden)] pub fn inject_stale_retry(&mut self, bot: i64, at_us: i64) { self.retry_at.insert(bot, model::Produced::new(at_us,None)); }
    fn venue_for(&self, bot: &model::Bot) -> Result<(crate::venue::Handle<F::V>, Option<model::CredentialVersion>), EngineError> { venue_for(&self.primary, &self.factory, &self.cipher, bot) }
}

/// When a pass that met CredentialsChanged runs again: at once, on a fresh handle for the new key; but a key fenced for
/// reading another account (#710 7a §9.1) is the same key on every pass, so it waits as a stale bot does.
fn credentials_retry(c: &Connection, bot_id: i64, now_us: i64) -> Result<i64, EngineError> {
    Ok(if model::key_fenced(c, &model::load_bot(c, bot_id)?)? { now_us + STALE_RECHECK_US } else { now_us })
}

/// The bot's venue.
pub(crate) fn venue_for<F: VenueFactory>(primary: &Connection, factory: &F, cipher: &Cipher, bot: &model::Bot) -> Result<(crate::venue::Handle<F::V>, Option<model::CredentialVersion>), EngineError> {
    // A request with no bot carries its key holder's account (`key_holder`).
    let scope = match bot.holder() { Some(account) => Some(crate::venue_ids::Scope::of(primary, account)?), None => crate::venue_ids::Scope::of_bot(primary, bot.id)? };
    built(primary, factory, cipher, bot, scope)
}

/// `venue_for` with the account scope given (a key holder has no bot to read it from).
fn built<F: VenueFactory>(primary: &Connection, factory: &F, cipher: &Cipher, bot: &model::Bot, scope: Option<crate::venue_ids::Scope>) -> Result<(crate::venue::Handle<F::V>, Option<model::CredentialVersion>), EngineError> {
    let (credentials,version,sensitive)=model::credentials_with_redaction(primary,cipher,bot)?;
    let exchange = model::exchange_type(primary, bot)?;
    let venue = if exchange == crate::venue::kucoin::KUCOIN {
        factory.for_kucoin(credentials, sensitive, version.clone())
    } else { factory.for_bot_with_redaction(&exchange, credentials, sensitive) };
    // #710: the scope the caller resolved (`venue_for`: the bot's account, else its key holder's; `venue_for_key`: the account's).
    let venue = match scope { Some(scope) => crate::venue::Venue::for_account(venue, scope), None => venue };
    // #710 7a rule R1: a key found to open another account gets a handle that sends nothing.
    Ok((crate::venue::Handle::new(venue,version.clone()).fenced_by(primary)?,version))
}

/// `account`'s trading-key venue, built as a bot's on that venue (`venue_for`): for a request with no bot (an API cancel
/// by exchange order id).
pub(crate) fn venue_for_key<F: VenueFactory>(primary: &Connection, factory: &F, cipher: &Cipher, account: crate::identity::Account) -> Result<crate::venue::Handle<F::V>, EngineError> {
    // With the account's own scope (its venue ids, Bybit's placement time), as the bot that placed there had.
    Ok(built(primary, factory, cipher, &model::Bot::key_holder(account), Some(crate::venue_ids::Scope::of(primary, &account)?))?.0)
}

/// `placement::settle_answered` with the key of the account the answered order was placed on: the engine's (`run_answers`)
/// and `deltabadger resolve-placement`'s.
pub async fn settle_answer<F: VenueFactory>(primary: &Connection, factory: &F, cipher: &Cipher, bot_id: i64, answer: &placement::Answer, operator: bool, clock: &dyn Clock) -> Result<placement::Settled, EngineError> {
    let venue = |bot: &model::Bot| match answer.account_id.map(|id| crate::identity::Account::by_id(primary, id)).transpose()?.flatten() {
        Some(account) => venue_for_key(primary, factory, cipher, account),
        None => Ok(venue_for(primary, factory, cipher, bot)?.0),
    };
    placement::settle_answered(primary, bot_id, answer, venue, operator, clock).await
}

/// A stop request for the loop: the tick in hand finishes, nothing new starts, and `run` returns `EngineError::Stopped`.
/// The process's one stop signal (`serve`: the engine, the web and every background service).
#[derive(Clone)]
pub struct Shutdown { flag: Arc<AtomicBool>, wake: Arc<Notify>, stopped: Arc<tokio::sync::watch::Sender<bool>> }

impl Shutdown {
    pub fn request(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.stopped.send_replace(true);
        self.wake.notify_one(); // a permit is stored if the loop is not asleep yet
    }
    pub fn is_requested(&self) -> bool { self.flag.load(Ordering::SeqCst) }
    /// The desktop's stdin latch (crate::stop) requests the stop synchronously, from the thread that saw stdin's end.
    fn on_stdin_latch(&self) {
        let me = self.clone();
        crate::stop::on_request(move || me.request());
    }
    /// `true` once a stop is requested: for a service that selects on a `watch` (a scheduler).
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<bool> { self.stopped.subscribe() }
    /// Resolves once a stop is requested, at once if it already was. It never takes the engine's wake permit.
    pub async fn requested(&self) {
        let mut rx = self.subscribe();
        let _ = rx.wait_for(|stopped| *stopped).await;
    }
    /// Requests the stop on SIGTERM (`docker stop`) or SIGINT; off Unix, on Ctrl-C (the only signal Windows delivers); and,
    /// on every OS, once the desktop's stdin latch is set (crate::stop), at once if it already is.
    /// The handlers are registered before this returns, so a signal that arrives afterwards is never lost. Call inside
    /// the runtime.
    #[cfg(unix)]
    pub fn on_signals(&self) {
        self.on_stdin_latch();
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("a SIGTERM handler");
        let mut int = signal(SignalKind::interrupt()).expect("a SIGINT handler");
        let me = self.clone();
        tokio::spawn(async move {
            tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
            me.request();
        });
    }
    #[cfg(not(unix))]
    pub fn on_signals(&self) {
        self.on_stdin_latch();
        // The same as `tokio::signal::ctrl_c()`, but this registers the console handler now, not on first poll.
        let mut ctrl_c = tokio::signal::windows::ctrl_c().expect("a Ctrl-C handler");
        let me = self.clone();
        tokio::spawn(async move {
            ctrl_c.recv().await;
            me.request();
        });
    }
}

/// Every order still unknown/open, whatever its bot's status (2.x's adopt_handback! polls them all): (tx, bot).
fn outstanding_orders(c: &Connection) -> Result<Vec<(i64, i64)>, EngineError> {
    let mut s = c.prepare(&format!("SELECT id, bot_id FROM transactions WHERE status = 0 AND external_status IN (0, 1) AND bot_id IS NOT NULL AND {} ORDER BY id", super::retired::TRACKED))?;
    let rows = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<Vec<(i64, i64)>, _>>()?;
    Ok(rows)
}

/// After a tick, whether it ended well or in an error: each order it placed gets one follow-up poll shortly after (a
/// deliberate small delay; 2.x enqueues FetchAndUpdateOrderJob at placement), and each row it inserted or recovered is
/// announced. An order it placed is in no later sweep's waiting set, so this is its only announcement and its only poll.
fn after_tick<F: VenueFactory>(e: &mut Engine<F>, id: i64, tick_start: &str, last_tx: i64, recovered: Option<i64>, clock: &dyn Clock, producer:&Option<model::CredentialVersion>) -> Result<(), EngineError> {
    let mut s = e.primary.prepare(
        "SELECT id FROM transactions WHERE bot_id = ?1 AND status = 0 AND external_status IN (0, 1) AND created_at >= ?2")?;
    let accepted = s.query_map(rusqlite::params![id, tick_start], |r| r.get::<_, i64>(0))?.collect::<Result<Vec<_>, _>>()?;
    drop(s);
    for tx in accepted.into_iter().chain(recovered) { e.polls.insert(tx, model::Produced::new((id, clock.now().timestamp_micros() + POLL_AFTER_US, Attempts::default()),producer.clone())); }
    let mut s = e.primary.prepare("SELECT id FROM transactions WHERE bot_id = ?1 AND id > ?2 ORDER BY id")?;
    let created = s.query_map(rusqlite::params![id, last_tx], |r| r.get::<_, i64>(0))?.collect::<Result<Vec<_>, _>>()?;
    drop(s);
    for tx in created.iter().copied().chain(recovered.filter(|r| !created.contains(r))) {
        e.events.send(EngineEvent::OrderRecorded { bot_id: id, transaction_id: tx });
    }
    Ok(())
}

/// The bot's waiting orders, each with what a poll writes on it: a tick's sweep that changed one is announced as 2.x's
/// update! of it is (OrderWritten).
fn waiting_rows(c: &Connection, bot_id: i64) -> Result<Vec<(i64, String)>, EngineError> {
    let mut s = c.prepare("SELECT id, json_array(status, external_status, amount, quote_amount, amount_exec, quote_amount_exec, price, updated_at) \
                           FROM transactions WHERE bot_id = ?1 AND status = 0 AND external_status IN (0, 1) ORDER BY id")?;
    let rows = s.query_map([bot_id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The rows of `before` that are no longer as they were.
fn written_since(c: &Connection, before: &[(i64, String)]) -> Result<Vec<i64>, EngineError> {
    let mut written = vec![];
    for (id, was) in before {
        let now: Option<String> = c.query_row("SELECT json_array(status, external_status, amount, quote_amount, amount_exec, quote_amount_exec, price, updated_at) \
                                               FROM transactions WHERE id = ?1", [id], |r| r.get(0)).optional()?;
        if now.as_ref() != Some(was) { written.push(*id); }
    }
    Ok(written)
}

/// Bots outside the working set that still hold a placement intent (stopped after an ambiguous send). No tick
/// runs for them, so the loop reconciles them itself, every 30 s until settled.
/// A signal bot is working but never ticks, so its intents are reconciled here whatever its status.
fn idle_bots_with_intents(c: &Connection) -> Result<Vec<i64>, EngineError> {
    let mut s = c.prepare(&format!(
        "SELECT id FROM bots WHERE (json_extract(transient_data, '$.rust_placement') IS NOT NULL AND (status NOT IN ({}) OR type = '{}')) OR (json_extract(transient_data, '$.rust_placement') IS NULL AND (json_extract(transient_data, '$.liquidation_pending.state') = 'placing' OR json_extract(transient_data, '$.redeploy_pending.state') = 'placing')) ORDER BY id",
        model::working_list(), model::SIGNAL_TYPE))?;
    let ids = s.query_map([], |r| r.get(0))?.collect::<Result<Vec<i64>, _>>()?;
    Ok(ids)
}

/// A signal bot's marker (engine::signal::MARKER_KEY) as stored, to tell when a pass set or lifted it.
fn signal_marker(c: &Connection, id: i64) -> Result<Option<String>, EngineError> {
    Ok(c.query_row(&format!("SELECT json_extract(transient_data, '$.{}') FROM bots WHERE id = ?1", super::signal::MARKER_KEY), [id], |r| r.get(0)).optional()?.flatten())
}

/// D-LIQUIDATION-ONE-LINE: the newest activity line, so a step that writes lines outside the bot page's live events can
/// announce them (`announce_lines`).
fn last_line(c: &Connection) -> i64 { c.query_row("SELECT COALESCE(max(id),0) FROM bot_activity_logs", [], |r| r.get(0)).unwrap_or(i64::MAX) }

/// Each bot with an activity line above `since` gets a TickEnded: its page shows the line, as a reload would.
fn announce_lines<F: VenueFactory>(e: &Engine<F>, since: i64) {
    let bots = e.primary.prepare("SELECT DISTINCT bot_id FROM bot_activity_logs WHERE id > ?1 ORDER BY bot_id")
        .and_then(|mut s| s.query_map([since], |r| r.get::<_, i64>(0))?.collect::<Result<Vec<_>, _>>());
    match bots {
        Ok(bots) => for bot_id in bots { e.events.send(EngineEvent::TickEnded { bot_id }); },
        Err(err) => super::log(&format!("[engine] new activity lines not announced: {err:?}")),
    }
}

async fn reconcile_idle<F: VenueFactory>(e: &mut Engine<F>, id: i64, clock: &dyn Clock, wake: &mut i64) -> Result<(), EngineError> {
    let marker = signal_marker(&e.primary, id)?;
    let since = last_line(&e.primary);
    let result = reconcile_intent(e, id, clock, wake).await;
    if signal_marker(&e.primary, id)? != marker { e.events.send(EngineEvent::SignalMarkerChanged { bot_id: id }); }
    announce_lines(e, since);
    result
}

async fn reconcile_intent<F: VenueFactory>(e: &mut Engine<F>, id: i64, clock: &dyn Clock, wake: &mut i64) -> Result<(), EngineError> {
    super::composition::promote_orphans(&e.primary, id, clock.now())?;
    let bot = model::load_bot(&e.primary, id)?;
    let (venue, producer) = e.venue_for(&bot)?;
    if e.reconcile_at.get(&id).is_some_and(|state|!state.current_for(&producer).is_fresh()){e.reconcile_at.remove(&id);}
    if let Some(state)=e.reconcile_at.get(&id){if state.value>clock.now().timestamp_micros(){*wake=(*wake).min(state.value);return Ok(())}}
    match placement::recover_since(&e.primary, &venue, &bot, clock, e.process_start.expect("set by step")).await? {
        placement::Recovery::Pending => {
            if let Some(kind) = bot.rust_placement().and_then(|v| v["transaction_type"].as_str().and_then(super::amount::TxKind::parse)) {
                placement::halt_unknown(&e.primary, id, kind, crate::venue::Venue::rules(&venue), clock.now())?;
            }
            let at = clock.now().timestamp_micros() + RECONCILE_EVERY_US;
            e.reconcile_at.insert(id, model::Produced::new(at,producer.clone()));
            *wake = (*wake).min(at);
        }
        placement::Recovery::Recorded(tx) => {
            e.events.send(EngineEvent::OrderRecorded { bot_id: id, transaction_id: tx });
            e.events.send(EngineEvent::OrderAnswered { bot_id: id });
            e.reconcile_at.remove(&id);
            e.polls.insert(tx, model::Produced::new((id, clock.now().timestamp_micros() + POLL_AFTER_US, Attempts::default()),producer.clone()));
        }
        placement::Recovery::NotPlaced | placement::Recovery::NoIntent => {
            e.events.send(EngineEvent::OrderAnswered { bot_id: id });
            e.reconcile_at.remove(&id);
        }
    }
    Ok(())
}

pub async fn step<F: VenueFactory>(e: &mut Engine<F>, clock: &dyn Clock) -> Result<i64, EngineError> {
    e.process_start.get_or_insert(clock.now());
    super::provider::bind_cipher(&e.primary,&e.cipher)?;
    let mut report = eligibility::check_install(&e.primary)?;
    // A signal bot never ticks: its webhook calls run in run_signals.
    let mut s = e.primary.prepare(&format!("SELECT id FROM bots WHERE type = '{}'", model::SIGNAL_TYPE))?;
    let signal: Vec<i64> = s.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    drop(s);
    report.eligible.retain(|id| !signal.contains(id));
    // In one process every other writer of `bots` runs eligibility::guard, so this is a write that skipped it.
    // Debug builds (every test) name the bot; release builds end the engine, and the process with it.
    #[cfg(debug_assertions)]
    if e.writers_guarded { assert_guarded(&e.primary, &report); }
    if !report.problems.is_empty() { return Err(EngineError::Ineligible(report.problems)); }
    for (id, err) in &report.unreadable { super::log(&format!("[engine] bot {id} is unreadable and skipped: {err}")); }
    // A bot that left the working set (stopped from the web UI) starts again as a fresh 2.x job would: no retry
    // counters and no retry time carried over. Polls (per order) and reconciliation (per intent) are not per job and stay.
    // Each bot also checks its lifecycle generation: STOP and resume may both occur between passes.
    e.run_keys.retain(|id, _| report.eligible.contains(id));
    e.attempts.retain(|id, _| report.eligible.contains(id));
    e.retry_at.retain(|id, _| report.eligible.contains(id));
    e.closed_until.retain(|id, _| report.eligible.contains(id));
    e.condition_at.retain(|id, _| report.eligible.contains(id));

    if !e.started {
        // Rebuilt obligation: every outstanding order is polled once, as 2.x's adopt_handback! does.
        let now_us = clock.now().timestamp_micros();
        for (tx, bot) in outstanding_orders(&e.primary)? {
            let producer=model::load_bot(&e.primary,bot).and_then(|row|e.venue_for(&row))?.1;
            e.polls.entry(tx).or_insert_with(||model::Produced::new((bot,now_us,Attempts::default()),producer));
        }
        // Amount-limit stops a swept fill committed before a crash (polling::apply_committed): 2.x's StopJobs would have run.
        let mut s = e.primary.prepare("SELECT id FROM bots WHERE json_extract(transient_data, '$.rust_amount_limit_stops_pending') IS NOT NULL ORDER BY id")?;
        let pending = s.query_map([], |r| r.get::<_, i64>(0))?.collect::<Result<Vec<_>, _>>()?;
        drop(s);
        for id in pending {
            // Per bot: one this build cannot read (eligibility lists it as unreadable) is skipped here as everywhere else.
            match tick::run_pending_amount_limit_stops(&e.primary, id, clock.now()) {
                Err(err @ (EngineError::Lease(_) | EngineError::Store(_))) => return Err(err),
                Err(err) => super::log(&format!("[engine] bot {id}: its counted amount-limit stops could not run: {err:?}; skipped")),
                Ok(()) => e.events.send(EngineEvent::StatusChanged { bot_id: id }),
            }
        }
        e.started = true;
    }

    let mut wake = clock.now().timestamp_micros() + IDLE_US;
    e.rebalanced.clear();
    e.stepped.clear();
    run_reversals(e, clock).await?;
    run_commands(e, clock).await?;
    run_answers(e, clock).await?;
    run_api_orders(e, clock).await?;
    run_cancel_rereads(e, clock)?;
    run_polls(e, clock, &mut wake).await;
    run_rebalances(e, &report.unreadable, clock, &mut wake).await?;
    reconcile_idle_intents(e, clock, &mut wake).await?;
    run_signals(e, clock, &mut wake).await?;
    super::withdrawal::phase(&e.primary, &e.cipher, &e.factory, clock).await?;
    run_condition_infos(e, &report.unreadable, clock, &mut wake).await?;
    run_open_orders(e, &report.unreadable, clock, &mut wake).await?;
    run_bookings(e, clock).await?;
    run_resyncs(e, clock, &mut wake).await?;
    for id in report.eligible {
        if e.stopping() { break; }
        // Between bots too, so one slow bot never holds an API order past its window.
        run_api_orders(e, clock).await?;
        let stepped = step_bot(e, id, clock, &mut wake).await;
        if stepped.is_err() { e.stepped.remove(&id); }
        if let Err(err) = stepped {
            // Lease/store errors end the engine. Sqlite errors stay per bot and are retried next pass; a replay after an
            // accepted order is prevented by the early last_action_job_at write and the persisted intent.
            if matches!(err, EngineError::Lease(_) | EngineError::Store(_)) { return Err(err); }
            super::log(&format!("[engine] bot {id}: {err:?}; retrying at the next pass"));
        }
    }
    run_rebalance_requests(e, &report.unreadable, clock).await?;
    ask_owners(e, clock, &mut wake)?;
    // Every terminal sell fill this pass committed, once per bot (polling::apply_in noted it in the fill's transaction).
    for bot_id in polling::settled_sales(&e.primary)? { e.events.send(EngineEvent::SaleSettled { bot_id }); }
    // Polls queued during this pass (a placement, a recovered intent) must pull the wake in too.
    for state in e.polls.values() { wake = wake.min(state.value.1); }
    let now_us = clock.now().timestamp_micros();
    Ok(wake.max(now_us + 1))
}

/// Every bot a write that skipped `eligibility::guard` left behind, as the guard would have refused it: outside the
/// slice, unreadable, or changed under an unresolved order (stranded). Release builds skip the last two
/// as before (unreadable rows are logged and skipped; a stranded intent waits for `resolve-placement`).
#[cfg(debug_assertions)]
fn assert_guarded(c: &Connection, report: &eligibility::Report) {
    let mut named = report.problems.clone();
    named.extend(report.unreadable.iter().map(|(id, err)| format!("bot {id}: unreadable ({err})")));
    // An error here (a row it cannot load) is an unreadable bot, named above.
    let stranded = placement::stranded(c).unwrap_or_default();
    named.extend(stranded.iter().map(|id| format!("bot {id}: stranded: its composition, asset, exchange or quote changed while its order is unresolved")));
    assert!(named.is_empty(), "a write to bots skipped eligibility::guard: {}", named.join("; "));
}

/// A reversal's work that needs the venue (reversal::cancel_captured), for any bot whatever its status, before any bot ticks;
/// each cancelled order gets its follow-up poll. Then, at start and every 10 minutes, every registered reserve whose order is
/// final is settled and every one still waiting is polled again (reversal::scan).
async fn run_reversals<F: VenueFactory>(e: &mut Engine<F>, clock: &dyn Clock) -> Result<(), EngineError> {
    for id in super::reversal::unrecorded(&e.primary)? {
        if e.stopping() { break; }
        let done = match model::load_bot(&e.primary, id).and_then(|bot| e.venue_for(&bot)) {
            // UTA r3.1: the account's mode first; while it can't be told, this bot's cancels wait for the next pass.
            Ok((venue, producer)) => match super::reconcile::observe(&e.primary, &venue, clock.now()).await {
                Ok(true) => super::reversal::cancel_captured(&e.primary, &venue, id, clock.now()).await.map(|txs| (txs, producer)),
                Ok(false) => Ok((vec![], producer)),
                Err(err) => Err(err),
            },
            Err(err) => Err(err),
        };
        match done {
            Ok((txs, producer)) => {
                let at = clock.now().timestamp_micros() + POLL_AFTER_US;
                for tx in txs {
                    // A poll already due for it keeps its deadline (an HF cancel acknowledged again each pass must not push
                    // its settling read away), unless it was scheduled under other credentials.
                    if e.polls.get(&tx).is_some_and(|p| p.current_for(&producer).is_fresh()) { continue; }
                    e.polls.insert(tx, model::Produced::new((id, at, Attempts::default()), producer.clone()));
                    e.events.send(EngineEvent::OrderWritten { bot_id: id, transaction_id: tx });
                }
                e.events.send(EngineEvent::OrderUpdated { bot_id: id });
            }
            Err(err @ (EngineError::Lease(_) | EngineError::Store(_))) => return Err(err),
            Err(err) => super::log(&format!("[engine] bot {id}: a reversal's cancels could not be recorded: {err:?}; retried at the next pass")),
        }
    }
    let now_us = clock.now().timestamp_micros();
    if now_us >= e.settle_scan_at {
        e.settle_scan_at = now_us + SETTLE_SCAN_EVERY_US;
        let scan = match super::reversal::scan(&e.primary, clock.now()) {
            Ok(scan) => scan,
            Err(err @ (EngineError::Lease(_) | EngineError::Store(_))) => return Err(err),
            Err(err) => { super::log(&format!("[engine] reversal reserves could not be scanned: {err:?}; retried in 10 minutes")); super::reversal::Scan::default() }
        };
        let composition = super::composition::scan(&e.primary,clock.now())?;
        for (bot,tx) in composition.waiting {
            if e.polls.contains_key(&tx) { continue; }
            let producer=model::load_bot(&e.primary,bot).and_then(|b|e.venue_for(&b)).map(|(_,p)|p).unwrap_or(None);
            e.polls.insert(tx,model::Produced::new((bot,now_us,Attempts::default()),producer));
        }
        for (bot,tx) in composition.late {
            let result=match model::load_bot(&e.primary,bot).and_then(|b|e.venue_for(&b)) {
                Ok((venue,_))=>polling::refresh_terminal(&e.primary,&venue,bot,tx,clock.now()).await.map_err(|err|EngineError::Data(format!("{err:?}"))),
                Err(err)=>Err(err),
            };
            match result {
                Ok(())=>{
                    e.events.send(EngineEvent::OrderUpdated {bot_id:bot});
                    e.events.send(EngineEvent::OrderWritten {bot_id:bot,transaction_id:tx});
                }
                Err(err @ (EngineError::Lease(_) | EngineError::Store(_)))=>return Err(err),
                Err(err)=>super::log(&format!("[engine] late proceeds bot={bot} transaction={tx}: {err:?}")),
            }
        }
        for bot_id in scan.status_changed { e.events.send(EngineEvent::StatusChanged { bot_id }); }
        for (bot, tx) in scan.waiting {
            if e.polls.contains_key(&tx) { continue; }
            let producer = model::load_bot(&e.primary, bot).and_then(|row| e.venue_for(&row)).map(|(_, p)| p).unwrap_or(None);
            e.polls.insert(tx, model::Produced::new((bot, now_us, Attempts::default()), producer));
        }
    }
    Ok(())
}

/// A user cancel's re-read (web::bot::cancel, PLAN-A4-cancel r4.1): the row's follow-up poll, due now with a fresh
/// retry budget whatever poll was queued for it (one backing off would wait), under the bot that owns the row now.
/// The key goes once the poll is queued; a row gone or not on a bot leaves nothing to read.
fn run_cancel_rereads<F: VenueFactory>(e: &mut Engine<F>, clock: &dyn Clock) -> Result<(), EngineError> {
    let prefix = crate::web::bot::cancel::REREAD;
    let mut s = e.primary.prepare("SELECT k.key, t.id, t.bot_id FROM app_configs k LEFT JOIN transactions t ON t.id = CAST(substr(k.key, ?2) AS INTEGER) \
                                   WHERE substr(k.key, 1, ?1) = ?3 ORDER BY k.key")?;
    let rows = s.query_map(rusqlite::params![prefix.len() as i64, prefix.len() as i64 + 1, prefix], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Option<i64>>(2)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(s);
    let now_us = clock.now().timestamp_micros();
    for (key, tx, bot) in rows {
        if let (Some(tx), Some(bot)) = (tx, bot) {
            let producer = match model::load_bot(&e.primary, bot).and_then(|row| e.venue_for(&row)) {
                Ok((_, producer)) => producer,
                Err(err @ (EngineError::Lease(_) | EngineError::Store(_))) => return Err(err),
                // An unreadable bot: its key stays for the next pass.
                Err(err) => { super::log(&format!("[engine] bot {bot}: a cancel's re-read waits: {err:?}")); continue; }
            };
            e.polls.insert(tx, model::Produced::new((bot, now_us, Attempts::default()), producer));
        }
        crate::app_config::delete(&e.primary, &key).map_err(EngineError::Data)?;
    }
    Ok(())
}

/// Every signal bot's first waiting webhook call (engine::signal), one per bot per pass, oldest first; the next pass comes at
/// once while calls wait, and a call held by the barrier wakes the loop when it expires. What a call placed is polled and
/// announced, as a tick's is. A bot's failure is logged; its call stays, and runs again on the next pass (until it expires).
async fn run_signals<F: VenueFactory>(e: &mut Engine<F>, clock: &dyn Clock, wake: &mut i64) -> Result<(), EngineError> {
    // A takeover's import whose queue rows may still be there (handover::SIGNAL_IMPORT_KEY): no call runs until the next start finishes it.
    if super::handover::signal_import_pending(&e.primary)? { return Ok(()); }
    for id in super::signal::bots_with_calls(&e.primary)? {
        if e.stopping() { break; }
        run_api_orders(e, clock).await?;
        match signal_call(e, id, clock).await {
            Ok(super::signal::Step::Waiting(until)) => *wake = (*wake).min(until.timestamp_micros()),
            Ok(super::signal::Step::Ran) => if model::load_bot(&e.primary, id)?.signal_calls().is_ok_and(|c| !c.is_empty()) { *wake = (*wake).min(clock.now().timestamp_micros()); },
            // Sized under credentials or a pair that changed meanwhile: sized again at once, on a fresh handle.
            Ok(super::signal::Step::Again) => *wake = (*wake).min(clock.now().timestamp_micros()),
            Ok(super::signal::Step::Idle) => {}
            Err(err @ (EngineError::Lease(_) | EngineError::Store(_))) => return Err(err),
            Err(err) => super::log(&format!("[engine] bot {id}: its signal call failed: {err:?}; retried at the next pass")),
        }
    }
    Ok(())
}

/// One call, with the engine's price cache and credentials; what it placed is polled and announced.
async fn signal_call<F: VenueFactory>(e: &mut Engine<F>, id: i64, clock: &dyn Clock) -> Result<super::signal::Step, EngineError> {
    let bot = model::load_bot(&e.primary, id)?;
    let (venue, producer) = e.venue_for(&bot)?;
    let start = crate::codec::format_time(clock.now());
    let last_tx: i64 = e.primary.query_row("SELECT coalesce(max(id), 0) FROM transactions", [], |r| r.get(0))?;
    let stop = e.stop.clone();
    let stopping = move || stop.load(Ordering::SeqCst);
    let cx = TickContext { credential_version: producer.clone(), prices: &e.prices, process_start: e.process_start.ok_or_else(|| EngineError::Data("engine start time missing".into()))?,
                           stopping: &stopping, below_minimum: &|_, _| {}, claimed: &|_| {} };
    let marker = signal_marker(&e.primary, id)?;
    let info_before = info_marker(&e.primary, id)?;
    let step = super::signal::run_next(&e.primary, &venue, id, clock, &cx).await;
    e.events.send(EngineEvent::OrderUpdated { bot_id: id });
    if signal_marker(&e.primary, id)? != marker { e.events.send(EngineEvent::SignalMarkerChanged { bot_id: id }); }
    after_tick(e, id, &start, last_tx, None, clock, &producer)?;
    announce_condition_infos(e, id, info_before)?;
    step
}

/// Bot::ResyncIndexCompositionJob (`retry_on Client::TransientNetworkError, wait: :polynomially_longer, attempts: 3`).
const RESYNC_RETRY: crate::jobs::Retry = crate::jobs::Retry::Polynomial { attempts: 3 };

/// Every pending composition resync (index::RESYNC_KEY), before any bot ticks, for any status: 2.x enqueues the job for a
/// created or stopped bot too. A bot's failure is logged; its marker decides whether it runs again.
async fn run_resyncs<F: VenueFactory>(e: &mut Engine<F>, clock: &dyn Clock, wake: &mut i64) -> Result<(), EngineError> {
    let marked = super::index::resync_marked(&e.primary)?;
    e.resyncs.retry.retain(|id, _| marked.iter().any(|(m, _)| m == id));
    for (id, marker) in marked {
        if e.stopping() { break; }
        let Engine { primary, factory, cipher, prices, resyncs, .. } = &mut *e;
        let resynced = resync_bot(primary, id, &marker, clock, prices, resyncs, |bot| venue_for(primary, factory, cipher, bot), wake).await;
        for external_id in e.resyncs.take_ranking_wakes() { e.events.send(EngineEvent::RankingMissing { external_id }); }
        match resynced {
            Err(err @ (EngineError::Lease(_) | EngineError::Store(_))) => return Err(err),
            Err(err) => if e.resyncs.logged.insert(id) { super::log(&format!("[engine] bot {id}: its composition resync failed: {err:?}; retried at the next pass")); },
            Ok(true) => {
                e.events.send(EngineEvent::OrderUpdated { bot_id: id });
                if model::load_bot(&e.primary, id).is_ok_and(|bot| bot.stored_groups()) { e.events.send(EngineEvent::Recomposed { bot_id: id }); }
            }
            Ok(false) => {}
        }
    }
    Ok(())
}

/// One Bot::ResyncIndexCompositionJob#perform for a marked bot, or why it waits; `venue` builds the bot's venue, asked only
/// once the bot is known to run here. The marker is cleared where 2.x's job ends (done, a returned Failure, a raise,
/// retries spent) and kept where it would still run: a bot this engine does not run (2.x resyncs it after a handback),
/// an unresolved placement (the membership its order was sized against stays until it settles), a retry wait, a trigger
/// that landed during the run. Ok(true): the job's broadcast_metrics_panel is owed.
#[allow(clippy::too_many_arguments)]
pub async fn resync_bot<V: crate::venue::Attributed>(c: &Connection, id: i64, marker: &str, clock: &dyn Clock, prices: &PriceCache, state: &mut Resyncs,
                                                     venue: impl FnOnce(&model::Bot) -> Result<(V, Option<model::CredentialVersion>), EngineError>, wake: &mut i64) -> Result<bool, EngineError> {
    use crate::enums::BotStatus::{Archived, Deleted};
    use super::index::{clear_resync, Refusal};
    let now_us = clock.now().timestamp_micros();
    let clear = || model::locked(c, |tx| clear_resync(tx, id, marker).map(|_| ()));
    let no_exchange: bool = c.query_row("SELECT exchange_id IS NULL FROM bots WHERE id = ?1", [id], |r| r.get(0))?;
    if no_exchange { clear()?; return Ok(false); } // never enqueued for one
    let bot = model::load_bot(c, id)?;
    if matches!(bot.status, Deleted | Archived) { clear()?; return Ok(false); } // `return if bot.deleted? || bot.archived?`
    // A17-4 item 2: the INDICES job is woken for a followed index with no usable ranking before any refusal below returns.
    state.ranking_owed.extend(super::index::ranking_wake(c, &bot, clock.now(), &mut state.ranking_sent)?);
    let reasons = eligibility::bot_reasons(c, &bot)?;
    if !reasons.is_empty() {
        if state.logged.insert(id) { super::log(&format!("[engine] bot {id}: its composition resync is left to 2.x ({})", reasons.join(", "))); }
        return Ok(false);
    }
    if bot.rust_placement().is_some() { return Ok(false); }
    // D-CG-RESYNC-FENCED: after a provider or credential change, members wait for a complete refresh under the new
    // configuration; the marker stays, and that refresh's mark_resync_all wakes it again.
    if let Some(stale) = super::provider::stale(c, &bot)? {
        if state.logged.insert(id) { super::log(&format!("[engine] bot {id}: its composition resync waits: {}", stale.message)); }
        return Ok(false);
    }
    // D-INDEX-FRESH-PER-ROW: no membership from a ranking the tick would refuse; the marker stays, and the ranking's own
    // write (mark_resync_all) wakes it again.
    if let Some(stale) = super::staleness::ranking_stale(c, &bot, clock.now())? {
        if state.logged.insert(id) { super::log(&format!("[engine] bot {id}: its composition resync waits: {}", stale.message)); }
        return Ok(false);
    }
    if let Some(at) = state.retry_at(id) { if at > now_us { *wake = (*wake).min(at); return Ok(false); } }
    let (venue, version) = venue(&bot)?;
    let claimed = placement::composition_snapshot(c, &bot)?;
    let refreshed = super::index::refresh_for_resync(c, &venue, &bot, &claimed, marker, clock, prices, &version).await;
    match refreshed {
        Ok(Ok(_)) => {
            state.retry.remove(&id);
            state.logged.remove(&id);
            super::log(&format!("bot {id}: composition resynced"));
            Ok(true)
        }
        Ok(Err(Refusal::Transient(m))) if m == super::index::CHANGED => { *wake = (*wake).min(now_us + 1_000_000); Ok(false) }
        Ok(Err(Refusal::Transient(m))) => {
            let n = state.retry.get(&id).map_or(0, |(n, _)| *n) + 1;
            match RESYNC_RETRY.wait(n) {
                Some(wait) => {
                    super::log(&format!("bot {id}: composition resync failed: {m} (retrying in {} s)", wait.as_secs()));
                    let at = now_us + wait.as_micros() as i64;
                    state.retry.insert(id, (n, at));
                    *wake = (*wake).min(at);
                }
                None => {
                    super::log(&format!("bot {id}: composition resync failed: {m} (attempts exhausted)"));
                    state.retry.remove(&id);
                    clear()?;
                }
            }
            Ok(false)
        }
        Ok(Err(Refusal::Failure(m))) => {
            // The engine's own refusal of a bot that became ineligible during the run stays 2.x's to resync.
            let reasons = eligibility::bot_reasons(c, &model::load_bot(c, id)?)?;
            if !reasons.is_empty() {
                if state.logged.insert(id) { super::log(&format!("[engine] bot {id}: its composition resync is left to 2.x ({m})")); }
                return Ok(false);
            }
            super::log(&format!("bot {id}: composition resync failed: {m}"));
            state.retry.remove(&id);
            clear()?;
            // A returned Failure is broadcast (the job completes); a rejected key raised, and nothing is.
            Ok(!m.contains(" rejected the API key: "))
        }
        Err(EngineError::RunFenced) => { clear()?; Ok(false) } // deleted or archived during the run
        Err(EngineError::CredentialsChanged) => { *wake = (*wake).min(now_us + 1_000_000); Ok(false) }
        Err(err) => Err(err),
    }
}

/// Bot::EvaluateRebalancersJob's schedule.
pub const REBALANCE_SCHEDULE: crate::jobs::schedule::Schedule = crate::jobs::schedule::Schedule::EveryHours { every: 4, minute: 30 };

/// Bot::EvaluateRebalancersJob#candidates: every rebalanceable bot that is neither deleted nor archived (a stopped one
/// included), with the rule on or a swap pending.
/// The swaps a filled order moves on: a pending rebalance still in its selling phase whose sell row is final (closed or
/// cancelled), with no buy attempted yet; and one in its buying phase whose buy row filled with a positive spend
/// (D-REBALANCE-SETTLE-AT-FILL; a cancelled buy, or one filled with no spend, stays the fire's). (bot id, transaction id,
/// whether it is the buy).
fn owed_buys(c: &Connection) -> Result<Vec<(i64, i64, bool)>, EngineError> {
    let mut s = c.prepare("SELECT b.id, t.id, 0 FROM bots b JOIN transactions t ON t.id = json_extract(b.transient_data, '$.rebalance_pending.sell_transaction_id') AND t.bot_id = b.id \
                           WHERE json_extract(b.transient_data, '$.rebalance_pending.phase') = ?1 AND json_extract(b.transient_data, '$.rebalance_pending.buy_attempted') IS NOT 1 \
                           AND t.status = 0 AND t.external_status IN (2, 3) AND b.status NOT IN (?2, ?3) \
                           UNION ALL \
                           SELECT b.id, t.id, 1 FROM bots b JOIN transactions t ON t.id = json_extract(b.transient_data, '$.rebalance_pending.buy_transaction_id') AND t.bot_id = b.id \
                           WHERE json_extract(b.transient_data, '$.rebalance_pending.phase') = ?4 \
                           AND t.status = 0 AND t.external_status = 2 AND CAST(coalesce(t.quote_amount_exec, t.amount_exec * t.price) AS REAL) > 0 AND b.status NOT IN (?2, ?3) \
                           ORDER BY 1, 2")?;
    let rows = s.query_map(rusqlite::params![super::rebalance::PHASE_SELLING, crate::enums::BotStatus::Deleted as i64, crate::enums::BotStatus::Archived as i64,
                                             super::rebalance::PHASE_BUYING],
                           |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The bots the rebalance fire evaluates (?1 Deleted, ?2 Archived).
const REBALANCE_CANDIDATE: &str = "type IN ('Bots::DcaIndex', 'Bots::DcaMultiAsset') AND status NOT IN (?1, ?2) \
    AND (json_extract(settings, '$.rebalance_enabled') IN (1, 'true') OR json_extract(transient_data, '$.rebalance_pending') IS NOT NULL)";

fn rebalance_candidates(c: &Connection) -> Result<Vec<i64>, EngineError> {
    let mut s = c.prepare(&format!("SELECT id FROM bots WHERE {REBALANCE_CANDIDATE} ORDER BY id"))?;
    let ids = s.query_map(rusqlite::params![crate::enums::BotStatus::Deleted as i64, crate::enums::BotStatus::Archived as i64], |r| r.get(0))?.collect::<Result<Vec<i64>, _>>()?;
    Ok(ids)
}

/// Whether the rebalance fire evaluates bot `id` (`check`'s rebalance clause, engine::index_bot).
pub(crate) fn rebalance_candidate(c: &Connection, id: i64) -> Result<bool, EngineError> {
    Ok(c.query_row(&format!("SELECT EXISTS (SELECT 1 FROM bots WHERE id = ?3 AND {REBALANCE_CANDIDATE})"),
                   rusqlite::params![crate::enums::BotStatus::Deleted as i64, crate::enums::BotStatus::Archived as i64, id], |r| r.get(0))?)
}

/// The rebalance leg's clock: at each fire, Bot::RebalanceJob for every candidate, one after another (the loop is serial,
/// which is what BotJob's per-exchange concurrency key and the shared Bot::ActionJob group buy in 2.x). Placed orders get
/// their follow-up poll and are announced, as a tick's are. A bot's failure is logged; the next fire evaluates it again.
async fn run_rebalances<F: VenueFactory>(e: &mut Engine<F>, unreadable: &[(i64, String)], clock: &dyn Clock, wake: &mut i64) -> Result<(), EngineError> {
    // D-REBALANCE-INSTANT-BUY (AUDIT #7): a swap whose sell has filled buys at once, not at the next fire (2.x waits for
    // it, up to four hours, while the proceeds sit idle). D-REBALANCE-SETTLE-AT-FILL: a swap whose buy has filled with
    // nothing or only dust left owed ends at once too, not at the next fire, which a closed market can put a day away.
    // One try per order: one that does not get on is the fire's again.
    // The swaps the leg ended this pass: the fire, if due, does not evaluate them again (one evaluation per pass).
    let mut ended = vec![];
    for (id, tx, buy) in owed_buys(&e.primary)? {
        if e.stopping() { break; }
        if unreadable.iter().any(|(u, _)| *u == id) || !e.owed_buys.insert((id, tx)) { continue; }
        let request = if buy { None } else { check_marker(&e.primary, id)? };
        let done = rebalance_bot_fenced(e, id, clock, None, buy.then_some(tx)).await;
        // Settling a buy checks no drift: a start's request (rebalance::CHECK_KEY) is kept, for the next pass.
        if buy { e.rebalanced.insert(id); } else { evaluated(e, id, request)?; }
        if buy && swap_marker(&e.primary, id)?.is_none() { ended.push(id); }
        let leg = if buy { "settle after its buy" } else { "buy after its sell" };
        match done {
            Ok(outcome) => super::log(&format!("bot {id}: rebalance {leg} {outcome:?}")),
            Err(err @ (EngineError::Lease(_) | EngineError::Store(_))) => return Err(err),
            Err(err) => super::log(&format!("[engine] bot {id}: rebalance {leg} failed: {err:?}; evaluated again at the next fire")),
        }
    }
    let now = clock.now();
    let due = *e.rebalance_at.get_or_insert_with(|| REBALANCE_SCHEDULE.next_fire(now).timestamp_micros());
    if now.timestamp_micros() < due { *wake = (*wake).min(due); return Ok(()); }
    let next = REBALANCE_SCHEDULE.next_fire(now).timestamp_micros();
    e.rebalance_at = Some(next);
    *wake = (*wake).min(next);
    for id in rebalance_candidates(&e.primary)? {
        if e.stopping() { break; }
        if unreadable.iter().any(|(u, _)| *u == id) || ended.contains(&id) { continue; }
        let request = check_marker(&e.primary, id)?;
        let done = rebalance_bot(e, id, clock).await;
        evaluated(e, id, request)?;
        match done {
            Ok(outcome) => super::log(&format!("bot {id}: rebalance {outcome:?}")),
            Err(err @ (EngineError::Lease(_) | EngineError::Store(_))) => return Err(err),
            Err(err) => super::log(&format!("[engine] bot {id}: rebalance failed: {err:?}; evaluated again at the next fire")),
        }
    }
    Ok(())
}

/// The bot's evaluation request as stored (JSON text), if any (rebalance::CHECK_KEY).
fn check_marker(c: &Connection, id: i64) -> Result<Option<String>, EngineError> {
    Ok(c.query_row(&format!("SELECT json_extract(transient_data, '$.{}') FROM bots WHERE id = ?1", super::rebalance::CHECK_KEY), [id], |r| r.get(0)).optional()?.flatten())
}

/// Clears the request only if it is still `read`: one written meanwhile stays, for the next pass.
fn clear_check(c: &Connection, id: i64, read: Option<&str>) -> Result<bool, EngineError> {
    let key = super::rebalance::CHECK_KEY;
    model::locked(c, |tx| Ok(tx.execute(&format!("UPDATE bots SET transient_data = json_remove(transient_data, '$.{key}') WHERE id = ?1 \
                                                  AND json_extract(transient_data, '$.{key}') IS ?2"), rusqlite::params![id, read])? == 1))
}

/// The fire or an owed buy evaluated the bot: the request read before it is answered, and none runs again this pass.
fn evaluated<F: VenueFactory>(e: &mut Engine<F>, id: i64, request: Option<String>) -> Result<(), EngineError> {
    e.rebalanced.insert(id);
    if let Some(read) = request { clear_check(&e.primary, id, Some(&read))?; }
    Ok(())
}

/// D-REBALANCE-ON-START: each requested evaluation (rebalance::CHECK_KEY), after the ticks, as the fire runs it
/// (`rebalance_bot`), unless the bot's own DCA order must go first. A request that waits is kept and looked at again at
/// the next pass (at most a minute away); one past its `until` is the fire's, which evaluates the bot anyway. Any outcome
/// ends a request: the fire is its retry.
async fn run_rebalance_requests<F: VenueFactory>(e: &mut Engine<F>, unreadable: &[(i64, String)], clock: &dyn Clock) -> Result<(), EngineError> {
    use crate::enums::BotStatus::{Archived, Deleted};
    let key = super::rebalance::CHECK_KEY;
    // Per bot, whatever is stored: a row that is not JSON is skipped, a marker that is not `{"n", "until": µs}` is dropped.
    let mut s = e.primary.prepare(&format!("SELECT id, json_extract(transient_data, '$.{key}'), \
                                            CASE WHEN json_type(transient_data, '$.{key}.until') = 'integer' THEN json_extract(transient_data, '$.{key}.until') END FROM bots \
                                            WHERE CASE WHEN json_valid(transient_data) THEN json_type(transient_data, '$.{key}') IS NOT NULL ELSE 0 END ORDER BY id"))?;
    let marked = s.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<i64>>(2)?)))?.collect::<Result<Vec<_>, _>>()?;
    drop(s);
    for (id, read, until) in marked {
        if e.stopping() { break; }
        if e.rebalanced.contains(&id) || unreadable.iter().any(|(u, _)| *u == id) { continue; }
        let now_us = clock.now().timestamp_micros();
        let bot = match model::load_bot(&e.primary, id) {
            Ok(bot) => bot,
            Err(err @ (EngineError::Lease(_) | EngineError::Store(_))) => return Err(err),
            Err(err) => { super::log(&format!("[engine] bot {id}: its rebalance request is skipped: {err:?}")); continue; }
        };
        let Some(until) = until.filter(|&u| now_us < u && !matches!(bot.status, Deleted | Archived)) else {
            clear_check(&e.primary, id, read.as_deref())?;
            continue;
        };
        if super::rebalance::rule(&e.primary, id)?.is_none() { clear_check(&e.primary, id, read.as_deref())?; continue; }
        if request_waits(e, &bot, until)? { continue; }
        if !clear_check(&e.primary, id, read.as_deref())? { continue; }
        let generation = bot.run_generation();
        match rebalance_bot_fenced(e, id, clock, Some(generation), None).await {
            Ok(outcome) => super::log(&format!("bot {id}: rebalance on request {outcome:?}")),
            Err(err @ (EngineError::Lease(_) | EngineError::Store(_))) => return Err(err),
            Err(err) => super::log(&format!("[engine] bot {id}: rebalance on request failed: {err:?}; evaluated again at the next fire")),
        }
    }
    Ok(())
}

/// Whether a requested evaluation waits for the bot's own DCA order (its first buy after a start goes first, and nothing is
/// sized against holdings a buy in flight is about to change), or for any swap of its user's to settle (the fire's
/// open-buy guard, `rebalance::account_waiting_buys`, has that scope).
fn request_waits<F: VenueFactory>(e: &Engine<F>, bot: &model::Bot, until: i64) -> Result<bool, EngineError> {
    let id = bot.id;
    // A working bot's tick has run in this pass, under the run it has now; a continue it has not decided yet may buy, and
    // a run-now wait (a credentials retry, a continue that runs now) or a retry before the fire runs the tick next.
    // A wait or retry at a later checkpoint (a continue deferred, a rescheduled failure) is no tick of this start's.
    if crate::enums::BOT_WORKING.contains(&bot.status) {
        if e.stepped.get(&id) != Some(&bot.run_generation()) || bot.transient.get("rust_continue_start").is_some() { return Ok(true); }
        if bot.rust_defer_until_us().map_or(true, |t| t.is_some_and(|t| t < until)) { return Ok(true); }
    }
    if e.retry_at.get(&id).is_some_and(|t| t.value < until) { return Ok(true); }
    if bot.rust_placement().is_some_and(|v| placement::intent_kind(&v) == Some(amount::TxKind::Regular)) { return Ok(true); }
    if bot.transient.get(super::index::RESYNC_KEY).is_some_and(|v| !v.is_null()) { return Ok(true); }
    let open: bool = e.primary.query_row("SELECT EXISTS (SELECT 1 FROM transactions WHERE bot_id = ?1 AND transaction_type = 'REGULAR' AND status = 0 AND external_status IN (0, 1))",
                                         [id], |r| r.get(0))?;
    if open { return Ok(true); }
    let mut s = e.primary.prepare("SELECT transient_data FROM bots WHERE user_id = ?1 AND status <> ?2")?;
    let swaps = s.query_map(rusqlite::params![bot.user_id, crate::enums::BotStatus::Deleted as i64], |r| r.get::<_, Option<String>>(0))?.collect::<Result<Vec<_>, _>>()?;
    Ok(swaps.iter().flatten().any(|t| serde_json::from_str::<serde_json::Value>(t).is_ok_and(|t| super::rebalance::is_pending(&t))))
}

/// One Bot::RebalanceJob, with the engine's price cache and credentials; what it placed is polled and announced.
pub async fn rebalance_bot<F: VenueFactory>(e: &mut Engine<F>, id: i64, clock: &dyn Clock) -> Result<super::rebalance::Outcome, EngineError> {
    rebalance_bot_fenced(e, id, clock, None, None).await
}

/// `rebalance_bot`, its orders fenced on the run generation (rebalance::run_fenced).
async fn rebalance_bot_fenced<F: VenueFactory>(e: &mut Engine<F>, id: i64, clock: &dyn Clock, generation: Option<i64>, filled_buy: Option<i64>) -> Result<super::rebalance::Outcome, EngineError> {
    let bot = model::load_bot(&e.primary, id)?;
    let swap = swap_marker(&e.primary, id)?;
    let (venue, producer) = e.venue_for(&bot)?;
    let start = crate::codec::format_time(clock.now());
    let last_tx: i64 = e.primary.query_row("SELECT coalesce(max(id), 0) FROM transactions", [], |r| r.get(0))?;
    let stop = e.stop.clone();
    let stopping = move || stop.load(Ordering::SeqCst);
    let cx = TickContext { credential_version: producer.clone(), prices: &e.prices, process_start: e.process_start.ok_or_else(|| EngineError::Data("engine start time missing".into()))?,
                           stopping: &stopping, below_minimum: &|_, _| {}, claimed: &|_| {} };
    let outcome = super::rebalance::run_fenced(&e.primary, &venue, id, clock, &cx, generation, filled_buy).await;
    e.events.send(EngineEvent::OrderUpdated { bot_id: id });
    // The settled buy was read again: its row on the page follows (a spurious redraw costs a render), before what the
    // pass logged after it.
    if let Some(transaction_id) = filled_buy { e.events.send(EngineEvent::OrderWritten { bot_id: id, transaction_id }); }
    // The page's "Rebalancing…" row follows the swap's phase: a pass that moved or ended it redraws the status rows.
    if swap_marker(&e.primary, id)? != swap { e.events.send(EngineEvent::TickEnded { bot_id: id }); }
    // An order recovered for an earlier intent carries that intent's time: found by its id instead.
    let recovered = match &outcome { Ok(super::rebalance::Outcome::Placed(tx)) => Some(*tx), _ => None };
    after_tick(e, id, &start, last_tx, recovered, clock, &producer)?;
    outcome
}

/// The bot's pending swap as stored (JSON text), if any.
fn swap_marker(c: &Connection, id: i64) -> Result<Option<String>, EngineError> {
    Ok(c.query_row("SELECT transient_data -> '$.rebalance_pending' FROM bots WHERE id = ?1", [id], |r| r.get(0)).optional()?.flatten())
}

/// The status line's stored info, as text, to tell when a pass changed it (a condition write broadcasts it).
fn info_marker(c: &Connection, id: i64) -> Result<Option<String>, EngineError> {
    Ok(c.query_row(&format!("SELECT json_extract(transient_data, '$.{}') FROM bots WHERE id = ?1", super::conditions::INFO_KEY), [id], |r| r.get(0)).optional()?.flatten())
}

fn announce_condition_infos<F: VenueFactory>(e: &Engine<F>, id: i64, before: Option<String>) -> Result<(), EngineError> {
    let after = info_marker(&e.primary, id)?;
    if before == after { return Ok(()); }
    let parse = |s: Option<String>| s.and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok()).unwrap_or_default();
    let (before, after) = (parse(before), parse(after));
    for (_, rule) in super::conditions::TRIGGERS {
        for side in [super::conditions::BUYING, super::conditions::SELLING] {
            if !after[rule][side].is_null() && before[rule][side] != after[rule][side] {
                e.events.send(EngineEvent::ConditionInfo { bot_id: id, rule, side, locale: None });
            }
        }
    }
    Ok(())
}

/// The status-line requests the web left (BroadcastsController#price_limit_info_update → Bot::BroadcastPriceLimitInfoUpdateJob),
/// for any bot whatever its status. Each is claimed with its version and served once (conditions::info); a request whose bot
/// changed meanwhile, or whose key changed during the read, stays for the next pass.
async fn run_condition_infos<F: VenueFactory>(e: &mut Engine<F>, unreadable: &[(i64, String)], clock: &dyn Clock, wake: &mut i64) -> Result<(), EngineError> {
    use super::conditions;
    for (kind, name) in conditions::TRIGGERS {
        let claims = match conditions::info_claims(&e.primary, name) {
            Ok(claims) => claims,
            Err(err @ (EngineError::Lease(_) | EngineError::Store(_))) => return Err(err),
            // A status line never stops trading: the requests wait for the next pass.
            Err(err) => { super::log(&format!("[engine] the status-line requests could not be read: {err:?}")); return Ok(()) }
        };
        for claim in claims {
            if e.stopping() { break; }
            let id = claim.bot.id;
            if unreadable.iter().any(|(u, _)| *u == id) { continue; }
            let result = match e.venue_for(&claim.bot) {
                Ok((venue, version)) => conditions::info_rule(&e.primary, &venue, &claim, kind, clock, &e.prices, &version).await,
                Err(err) => Err(err),
            };
            match result {
                Ok(Some(_)) => e.events.send(EngineEvent::ConditionInfo { bot_id: id, rule: name, side: claim.side, locale: claim.locale.clone() }),
                Ok(None) => {}
                Err(err @ (EngineError::Lease(_) | EngineError::Store(_))) => return Err(err),
                // Changed since the claim: served again, on the bot as it is now.
                Err(EngineError::RunFenced) => *wake = (*wake).min(clock.now().timestamp_micros()),
                Err(EngineError::CredentialsChanged) => *wake = (*wake).min(credentials_retry(&e.primary, id, clock.now().timestamp_micros())?),
                Err(err) => {
                    super::log(&format!("[engine] bot {id}: its condition status line could not be computed: {err:?}"));
                    let tx = model::immediate(&e.primary)?;
                    conditions::ack_info(&tx, id, name, claim.side, claim.version)?;
                    tx.commit()?;
                }
            }
        }
    }
    Ok(())
}

/// D-OPEN-ORDERS-WAKE: the orders tables' refresh requests (BroadcastsController#fetch_open_orders), for any bot whatever its
/// status: Bot::FetchAndUpdateOpenOrdersJob as `success_or_kill` runs it. The sweep is a tick's (`polling::sweep`); a failure
/// of it is logged and the request served, never a failed or stopped bot by itself. A fill it committed still owes its
/// amount-limit stop (`end_of_run`), whatever came after. Credentials or rows that changed under it: served again next pass.
async fn run_open_orders<F: VenueFactory>(e: &mut Engine<F>, unreadable: &[(i64, String)], clock: &dyn Clock, wake: &mut i64) -> Result<(), EngineError> {
    for (id, version) in polling::refresh_claims(&e.primary)? {
        if e.stopping() { break; }
        if unreadable.iter().any(|(u, _)| *u == id) { continue; }
        match refresh_open_orders(e, id, version, clock, wake).await {
            Ok(()) => {}
            Err(err @ (EngineError::Lease(_) | EngineError::Store(_))) => return Err(err),
            // Its own reads or acknowledgement failed: the request stays for the next pass, and the other bots go on.
            Err(err) => super::log(&format!("[engine] bot {id}: open-orders refresh deferred: {}", err.kind())),
        }
    }
    Ok(())
}

async fn refresh_open_orders<F: VenueFactory>(e: &mut Engine<F>, id: i64, version: i64, clock: &dyn Clock, wake: &mut i64) -> Result<(), EngineError> {
    let waiting = waiting_rows(&e.primary, id)?;
    let status_of = |c: &Connection| c.query_row("SELECT status FROM bots WHERE id = ?1", [id], |r| r.get::<_, i64>(0)).optional();
    let status_before = status_of(&e.primary)?;
    let swept = async {
        let bot = model::load_bot(&e.primary, id)?;
        let (venue, _) = e.venue_for(&bot)?;
        Ok(polling::sweep(&e.primary, &venue, &bot, clock.now()).await.err())
    }.await;
    let outcome = tick::end_of_run(&e.primary, id, clock.now(), swept);
    for tx in written_since(&e.primary, &waiting).unwrap_or_default() { e.events.send(EngineEvent::OrderWritten { bot_id: id, transaction_id: tx }); } // allow-swallow: what the page hears is display only
    e.events.send(EngineEvent::OrderUpdated { bot_id: id });
    if status_of(&e.primary)? != status_before { e.events.send(EngineEvent::StatusChanged { bot_id: id }); }
    // Logged by kind only: a venue's answer can carry account details (an address, a name).
    match outcome {
        Ok(None) => {}
        Ok(Some(polling::PollFailure::CredentialsChanged)) => {
            *wake = (*wake).min(credentials_retry(&e.primary, id, clock.now().timestamp_micros())?);
            return Ok(());
        }
        Ok(Some(polling::PollFailure::OwnerChanged(_))) => {
            *wake = (*wake).min(clock.now().timestamp_micros());
            return Ok(());
        }
        Ok(Some(failure)) => super::log(&format!("[engine] bot {id}: open-orders refresh failed: {}", failure.kind())),
        Err(err @ (EngineError::Lease(_) | EngineError::Store(_))) => return Err(err),
        Err(err) => super::log(&format!("[engine] bot {id}: open-orders refresh failed: {}", err.kind())),
    }
    // After a key's replacement (`polling::HANDOFF_KEY`, `merge::refresh_polled`) an order still waiting is followed up as at a
    // start (`outstanding_orders`) when no poll holds it: the old key's failed follow-up has left the queue, so one sweep
    // alone would leave a stopped bot's order unread until the next refresh. A page's refresh restarts nothing.
    let handoff = format!("$.{}", polling::HANDOFF_KEY);
    let handed: bool = e.primary.query_row("SELECT json_extract(transient_data, ?2) IS NOT NULL FROM bots WHERE id = ?1 AND json_valid(transient_data)", rusqlite::params![id, handoff], |r| r.get(0)).optional()?.unwrap_or(false);
    if handed { e.primary.execute("UPDATE bots SET transient_data = json_remove(transient_data, ?2) WHERE id = ?1", rusqlite::params![id, handoff])?; }
    let still = if handed { waiting_rows(&e.primary, id)? } else { vec![] };
    if still.iter().any(|(tx, _)| !e.polls.contains_key(tx)) {
        let producer = model::load_bot(&e.primary, id).and_then(|row| e.venue_for(&row)).map(|(_, p)| p).unwrap_or(None);
        let at = clock.now().timestamp_micros() + POLL_AFTER_US;
        for (tx, _) in still { e.polls.entry(tx).or_insert_with(|| model::Produced::new((id, at, Attempts::default()), producer.clone())); }
    }
    polling::ack_refresh(&e.primary, id, version)
}

/// A28-2 (r2.1, r3.2): the owners' booking requests, each re-checked and booked or refused; a booked row is polled now and
/// announced as a recorded order, and a booked row no poll holds is enrolled again in an hour.
async fn run_bookings<F: VenueFactory>(e: &mut Engine<F>, clock: &dyn Clock) -> Result<(), EngineError> {
    let polled: HashSet<i64> = e.polls.keys().copied().collect();
    let since = last_line(&e.primary);
    let served = super::v2_unrecorded::serve_bookings(&e.primary, &e.factory, &e.cipher, &|tx| polled.contains(&tx), clock.now()).await;
    // A refusal's `v2_order_not_added` line has no order to announce it; a booking's lines follow its order's event.
    let served = match served {
        Ok(served) => served,
        Err(err) => {
            announce_lines(e, since);
            if matches!(err, EngineError::Lease(_) | EngineError::Store(_)) { return Err(err); }
            super::log(&format!("[engine] 2.x-unrecorded bookings deferred: {}", err.kind()));
            return Ok(());
        }
    };
    let now_us = clock.now().timestamp_micros();
    for ((bot, tx), at) in served.booked.iter().map(|r| (*r, now_us)).chain(served.watch.iter().map(|r| (*r, now_us + super::v2_unrecorded::WATCH_AFTER_US))) {
        let producer = model::load_bot(&e.primary, bot).and_then(|row| e.venue_for(&row)).map(|(_, p)| p).unwrap_or(None);
        e.polls.insert(tx, model::Produced::new((bot, at, Attempts::default()), producer));
    }
    for &(bot_id, transaction_id) in &served.booked { e.events.send(EngineEvent::OrderRecorded { bot_id, transaction_id }); }
    announce_lines(e, since);
    Ok(())
}

/// Due follow-up polls, for any bot whatever its status (a job 2.x enqueued at placement runs even if the
/// bot is stopped meanwhile). Transient/RateLimited failures and a still-open order retry as FetchAndUpdateOrderJob's retry_on.
async fn run_polls<F: VenueFactory>(e: &mut Engine<F>, clock: &dyn Clock, wake: &mut i64) {
    let now_us = clock.now().timestamp_micros();
    let entries:Vec<_>=e.polls.iter().map(|(tx,state)|(*tx,state.clone())).collect();
    // D-6C-5: the pass's abandoned composition rows halt together, every base named.
    let mut watched=vec![];
    let ids:Vec<(i64,i64)>=entries.iter().map(|(tx,state)|(state.value.0,*tx)).collect();
    let before=super::composition::halted(&e.primary,&ids).unwrap_or_default();
    let since=last_line(&e.primary);
    for (tx,state) in entries {
        if e.stopping() { break; }
        let (id,at,mut attempts)=state.value;
        // #710 7a §9.1: a key whose identity read names another account polls nothing; the order waits, as on any failure here.
        let built=model::load_bot(&e.primary,id).and_then(|bot|if model::key_fenced(&e.primary,&bot)? {Err(EngineError::Data("its key reads another account".into()))} else {e.venue_for(&bot)});
        let (venue,producer)=match built{
            Ok(value)=>value,
            Err(err)=>{super::log(&format!("[engine] bot {id}: follow-up poll deferred 30 s: {err:?}"));e.polls.insert(tx,model::Produced::new((id,clock.now().timestamp_micros()+RECONCILE_EVERY_US,attempts),state.origin().clone()));continue;}
        };
        let fresh=state.current_for(&producer).is_fresh();
        if fresh && at>now_us {continue}
        e.polls.remove(&tx);
        if !fresh {attempts=Attempts::default();}
        let status_of = |c: &Connection| c.query_row("SELECT status FROM bots WHERE id = ?1", [id], |r| r.get::<_, i64>(0)).optional();
        let status_before = status_of(&e.primary);
        let mut announce_retry=true;
        watched.extend(super::composition::waiting_rows(&e.primary,Some(id),None).unwrap_or_default().into_iter().filter(|(_,row)|*row==tx));
        let retry = match polling::follow_up(&e.primary, &venue, id, tx, clock.now()).await {
            Ok(polling::FollowUp::Done) => None,
            // A Merge or Split moved the row while this poll ran: nothing was written; it is polled again at once, under its owner.
            Ok(polling::FollowUp::OwnerChanged(owner)) | Err(polling::PollFailure::OwnerChanged(owner)) => {
                e.polls.insert(tx, model::Produced::new((owner, clock.now().timestamp_micros(), attempts), producer));
                continue;
            }
            Ok(polling::FollowUp::StillOpen) => { attempts.open += 1; (attempts.open < 8).then(|| (tick::retry_wait(attempts.open, false), "the order is still open".to_string(), false)) }
            // D-KUCOIN-ZERO-FILL-FUNDS: a zero fill too young to be final is asked again as a still-open order is; when those
            // retries end before it is final, once more just past that time, so a bot stopped meanwhile still settles.
            Ok(polling::FollowUp::SettlesAt(at)) => {
                attempts.open += 1;
                let past = (at + chrono::Duration::seconds(1) - clock.now()).to_std().ok();
                if attempts.open < 8 { Some((tick::retry_wait(attempts.open, false), "the order may not be final yet".to_string(), false)) }
                else { past.map(|wait| (wait, "the order is final soon".to_string(), false)) }
            }
            Err(polling::PollFailure::CredentialsChanged) => {announce_retry=false;Some((std::time::Duration::ZERO, "credentials changed; retry with fresh credentials".into(), true))},
            Err(polling::PollFailure::Transient(m)) => { attempts.transient += 1; (attempts.transient < 3).then(|| (tick::retry_wait(attempts.transient, false), m, true)) }
            Err(polling::PollFailure::RateLimited(m)) => { attempts.rate += 1; (attempts.rate < 4).then(|| (tick::retry_wait(attempts.rate, true), m, true)) }
            Err(polling::PollFailure::General(m)) => { super::log(&format!("[engine] bot {id}: follow-up poll failed: {m}")); None }
            Err(polling::PollFailure::AwaitingReconciliation(..)) => None,
        };
        // Whatever the poll wrote, on success or on error, the bot is announced; nothing is read to decide.
        e.events.send(EngineEvent::OrderUpdated { bot_id: id });
        e.events.send(EngineEvent::OrderWritten { bot_id: id, transaction_id: tx });
        // A fill that spent the amount limit stopped the bot (polling::apply_committed, Bot::StopJob).
        if let (Ok(before), Ok(after)) = (status_before, status_of(&e.primary)) { if before != after { e.events.send(EngineEvent::StatusChanged { bot_id: id }); } }
        // A resting order is no failure: only a read that errored says "failed".
        if let Some((wait, m, failed)) = retry {
            if announce_retry {
                if failed { super::log(&format!("[engine] bot {id}: follow-up poll failed ({m}); retrying in {}s", wait.as_secs())); }
                else { super::log(&format!("[engine] bot {id}: {m}; next poll in {}s", wait.as_secs())); }
            }
            e.polls.insert(tx, model::Produced::new((id, clock.now().timestamp_micros() + wait.as_micros() as i64, attempts),producer));
        }
    }
    match super::composition::halt_abandoned(&e.primary,&watched,&before,clock.now()) {
        Ok(()) => { let mut bots:Vec<i64>=watched.iter().map(|(bot,_)|*bot).collect(); bots.dedup(); for bot_id in bots { e.events.send(EngineEvent::OrderUpdated { bot_id }); } }
        Err(err) => super::log(&format!("[engine] abandoned composition order halt: {err:?}")),
    }
    // A poll's own lines (an abandoned order, the halt's ambiguity) are newer than the order its OrderWritten names.
    announce_lines(e, since);
    for state in e.polls.values() { *wake = (*wake).min(state.value.1); }
}

/// The web continued this bot (Bot::Lifecycle#start(start_fresh: false)) and left `rust_continue_start` for the engine.
/// 2.x's decision (amount::continue_runs_now) becomes a persisted wait: one that has ended (run now) or one for the next
/// checkpoint. In the same transaction the request goes, with any amount-limit stop still counted (the user's resume
/// overrides a stop 2.x would already have run) and the old wait (the decision replaces it). A request whose value is not
/// `{"requested_at": a readable timestamp}` refuses without deleting the request (R9). The web also sends
/// `was_stopped`: only an originally stopped bot may wait. Older requests omit it and
/// retain the stopped-bot contract that preceded lifecycle writes.
fn continue_start(c: &Connection, expected: &model::Bot, now: DateTime<Utc>) -> Result<model::Bot, EngineError> {
    let id = expected.id;
    let tx = model::immediate(c)?;
    model::require_run(&tx, expected)?;
    let bot = model::load_bot(&tx, id)?;
    let Some(request) = bot.transient.get("rust_continue_start") else { return Ok(bot) };
    crate::codec::optional_time(request.get("requested_at")).map_err(|_|EngineError::Data("unreadable stored timestamp".into()))?
        .ok_or_else(||EngineError::Data("missing continue timestamp".into()))?;
    if let (Some(anchor), Some(eff)) = (bot.started_at_us()?, bot.effective()) {
        checkpoints(anchor, now.timestamp_micros(), eff)?.validate_times()?;
    }
    tx.execute("UPDATE bots SET transient_data = json_remove(transient_data, '$.rust_continue_start', '$.rust_amount_limit_stops_pending') \
                WHERE id = ?1", [id])?;
    placement::remove_wait(&tx, Some(id))?;
    let decision = if bot.started_at_us()?.is_none() || bot.effective().is_none() {
        "never ticks" // step_bot skips it as before
    } else if bot.started_at_us()?.is_some_and(|start| start > now.timestamp_micros()) {
        // D-START-CONTINUE-WAITS: a delayed start not reached yet keeps its time; the next checkpoint is started_at.
        placement::defer_to_next_checkpoint(&tx, &bot, now)?;
        "waits for its start"
    } else if request.get("was_stopped").and_then(serde_json::Value::as_bool) == Some(false)
        || amount::continue_runs_now(&tx, &bot, now.timestamp_micros())? {
        placement::run_now(&tx, &bot, now)?;
        "runs now"
    } else {
        placement::defer_to_next_checkpoint(&tx, &bot, now)?;
        "waits for its next checkpoint"
    };
    let continued = model::load_bot(&tx, id)?;
    tx.commit()?;
    super::log(&format!("[engine] bot {id}: continued; {decision}"));
    Ok(continued)
}

// A stop/start between loop passes also invalidates a wait, as does a changed index definition.
fn market_wait_key(c: &Connection, bot: &model::Bot) -> Result<serde_json::Value, EngineError> {
    let stopped: Option<String> = c.query_row("SELECT stopped_at FROM bots WHERE id=?1", [bot.id], |r| r.get(0))?;
    let ids = if bot.has_groups() { bot.index_external_ids().into_iter().map(Some).collect() } else { vec![None] };
    let index = wait_index(c, &ids)?;
    Ok(serde_json::json!({"composition":placement::composition_snapshot(c, bot)?, "index":index,
        "started":bot.started_at_us()?, "generation":bot.run_generation(), "stopped":stopped, "changed":bot.settings_changed_at_us()?}))
}

/// The wait key's index rows: per followed id in stored order, the rows as `external_id = ?` reads them (the index's own
/// order, which a delete and reinsert of the same row keeps). One id (or none) is that query's text; several are a JSON
/// array of them.
fn wait_index(c: &Connection, ids: &[Option<String>]) -> Result<String, EngineError> {
    let mut s = c.prepare_cached("SELECT json_group_array(json_array(source,top_coins,weights)) FROM indices WHERE external_id=?1")?;
    let rows = ids.iter().map(|id| s.query_row([id], |r| r.get::<_, String>(0))).collect::<Result<Vec<_>, _>>()?;
    Ok(match rows.as_slice() { [one] => one.clone(), _ => serde_json::to_string(&rows).map_err(|e| EngineError::Data(e.to_string()))? })
}

async fn step_bot<F: VenueFactory>(e: &mut Engine<F>, id: i64, clock: &dyn Clock, wake: &mut i64) -> Result<(), EngineError> {
    let mut bot = model::load_bot(&e.primary, id)?;
    e.stepped.insert(id, bot.run_generation());
    let now_us = clock.now().timestamp_micros();
    // A persisted deferral is a schedule decision: one this build cannot read (null, garbage or out of range) refuses
    // the bot and is kept, never removed, so a restart cannot turn it into an early buy.
    if let Err(err) = bot.rust_defer() {
        if e.defer_refused.insert(id) { super::log(&format!("[engine] warning: bot {id}: unreadable rust_defer_until: {err:?}; refused until it is readable")); }
        return Ok(());
    }
    e.defer_refused.remove(&id);
    bot.validate_times()?;
    if bot.transient.get("rust_continue_start").is_some() {
        e.closed_until.remove(&id);
        match continue_start(&e.primary, &bot, clock.now()) {
            Ok(continued) => bot = continued,
            Err(EngineError::RunFenced) => return Ok(()),
            Err(err @ (EngineError::Lease(_) | EngineError::Store(_))) => return Err(err),
            // The request stays: the bot is skipped this pass and decided again on the next one, never left silently.
            Err(err) => {
                super::log(&format!("[engine] warning: bot {id}: its continue could not be decided: {err:?}; skipped this pass, retried on the next"));
                return Ok(());
            }
        }
    }
    let key = bot.run_identity()?;
    if e.run_keys.insert(id, key.clone()).as_ref().is_some_and(|old| *old != key) {
        e.attempts.remove(&id); e.retry_at.remove(&id); e.closed_until.remove(&id); e.condition_at.remove(&id);
    }
    let (venue, credential_version) = e.venue_for(&bot)?;
    // Failure counters and retry waits belong to the immutable handle that produced them.
    if e.attempts.get(&id).is_some_and(|state|!state.current_for(&credential_version).is_fresh()) {e.attempts.remove(&id);}
    if e.retry_at.get(&id).is_some_and(|state|!state.current_for(&credential_version).is_fresh()) {e.retry_at.remove(&id);}

    if e.reconcile_at.get(&id).is_some_and(|state|!state.current_for(&credential_version).is_fresh()){e.reconcile_at.remove(&id);}
    if let Some((until, key)) = e.closed_until.get(&id) {
        if !until.current_for(&credential_version).is_fresh() || until.value <= now_us || model::all_crypto(&e.primary, &bot)? || *key != market_wait_key(&e.primary, &bot)? {
            e.closed_until.remove(&id);
        }
    }

    // Paused by a condition: only the check runs until it re-arms the bot, which then ticks at once (its run-now wait).
    if let Some(kind) = model::condition_paused_type(&e.primary, &bot)? {
        let dead = bot.transient.get(super::conditions::DEAD).is_some();
        let initial = if dead { super::conditions::repair_at(&bot, kind, clock.now())?.timestamp_micros() } else { now_us };
        let at = *e.condition_at.entry(id).or_insert(initial);
        if at > now_us { *wake = (*wake).min(at); return Ok(()); }
        let info_before = info_marker(&e.primary, id)?;
        let checked = super::conditions::check(&e.primary, &venue, &bot, clock, &e.prices, &credential_version).await;
        announce_condition_infos(e, id, info_before)?;
        match checked {
            Ok(super::conditions::Checked::Rearmed) => { e.condition_at.remove(&id); bot = model::load_bot(&e.primary, id)?; }
            Ok(super::conditions::Checked::Next(next)) => { e.condition_at.insert(id, next.timestamp_micros()); *wake = (*wake).min(next.timestamp_micros()); return Ok(()); }
            Ok(super::conditions::Checked::Gone) | Err(EngineError::RunFenced) => { e.condition_at.remove(&id); return Ok(()); }
            Err(err @ (EngineError::Lease(_) | EngineError::Store(_))) => return Err(err),
            // The key was replaced while the price read ran: nothing was written, and the check runs again on the next pass
            // with a handle on the new key (as reconcile_idle and the tick retry), never left for Repair.
            Err(EngineError::CredentialsChanged) => {
                let at = credentials_retry(&e.primary, id, clock.now().timestamp_micros())?;
                e.condition_at.insert(id, at);
                *wake = (*wake).min(at);
                return Ok(());
            }
            Err(err) => {
                // The check raised: 2.x's job dies, and Bot::RepairOrphanedBotsJob restarts the chain on its next pass. Marked,
                // so a restart waits for that pass too.
                super::log(&format!("[engine] bot {id}: its condition check failed: {err:?}; checked again at Repair's next pass"));
                let mark = model::run_write(&e.primary, &bot, |tx| model::merge_transient_compact(tx, id, &[(super::conditions::DEAD, serde_json::json!(true))]));
                if let Err(err @ (EngineError::Lease(_) | EngineError::Store(_))) = mark { return Err(err); }
                let next = super::conditions::repair_at(&bot, kind, clock.now())?.timestamp_micros();
                e.condition_at.insert(id, next);
                *wake = (*wake).min(next);
                return Ok(());
            }
        }
    } else {
        e.condition_at.remove(&id);
    }
    let (Some(anchor), Some(eff)) = (bot.started_at_us()?, bot.effective()) else { return Ok(()) };
    let cps = checkpoints(anchor, now_us, eff.clone())?;
    cps.validate_times()?;
    // A rescheduled run waits for the next checkpoint, across a restart too, while the schedule it was computed under holds.
    // A fresh start or an interval edit voids it: the bot then follows its schedule as a scheduled bot does.
    let wait_tx=model::immediate(&e.primary)?;
    match model::require_run(&wait_tx, &bot) { Ok(()) => {}, Err(EngineError::RunFenced) => return Ok(()), Err(e) => return Err(e) }
    let wait_bot=model::load_bot(&wait_tx,id)?;
    let defer = match wait_bot.rust_defer() {
        Ok(d) => match d {
            Some((t,schedule)) => {
                let fresh=model::wait_is_current(&wait_tx,&wait_bot.transient["rust_defer_until"])?;
                if !fresh {placement::remove_wait(&wait_tx,Some(id))?;None}
                else {let key = bot.schedule_key()?; Some((Some(schedule)==key).then_some(t))}
            }
            None=>None,
        },
        // Changed since the check above: refused and kept, as there; the next pass logs it.
        Err(_) => return Ok(()),
    };
    wait_tx.commit()?;
    let mut deferred = defer.flatten().filter(|&t| t >= now_us);
    let on_schedule = || -> Result<bool, EngineError> {
        Ok(anchor <= now_us && bot.last_action_job_at_us()?.is_none_or(|t| t.div_euclid(1000) < cps.last_us.div_euclid(1000))) // stored value is ms-truncated
    };
    let due = if bot.rust_placement().is_some() {
        e.reconcile_at.get(&id).is_none_or(|t| t.value <= now_us)
    } else if anchor > now_us {
        // D-START-CONTINUE-WAITS: no new order attempt before a started_at still ahead (a delayed start not yet reached),
        // whatever the status or wait says: a continue, or a 2.x row left retrying, would otherwise run now and again at
        // the start (for a seller, two sales). Only the placement intent above is reconciled.
        false
    } else if e.closed_until.get(&id).is_some_and(|(t, _)| t.value > now_us) || deferred.is_some() {
        false
    } else if defer.flatten().is_some_and(|t| t < now_us) {
        true // the wait has ended (strictly after it, as a checkpoint is): a continue start 2.x runs at once (placement::run_now)
    } else if defer == Some(None) {
        on_schedule()? // a retrying bot too: its in-memory wait was computed under the old schedule
    } else if bot.status == crate::enums::BotStatus::Retrying {
        e.retry_at.get(&id).is_none_or(|t| t.value <= now_us) // no in-memory state (a restart): due at once
            // A wait set only because this bot's account ledger was refreshing (tick::unclaim, or the tick-start check) ends
            // as soon as that ledger is fresh: the scheduler wakes the engine when a ledger sync's success is recorded.
            // Any other retry backoff never records a ledger Stale, so it keeps its time.
            || (e.stale_logged.get(&id) == Some(&super::staleness::LEDGER_SOURCE)
                && super::staleness::ledger_stale(&e.primary, &bot, clock.now())?.is_none())
    } else {
        on_schedule()?
    };

    if due {
        // The loop is single-threaded: a due bot met `executing`/`waiting` was left there by an error that escaped its
        // tick, and the tick would skip it forever.
        let now = clock.now();
        let unstuck = model::run_write(&e.primary, &bot, |tx| model::unstick(tx, id, now));
        match unstuck {
            Ok(true) => { super::log(&format!("[engine] bot {id}: left {:?} by an earlier tick; back to scheduled", bot.status)); bot.status = crate::enums::BotStatus::Scheduled; }
            Ok(false) => {}
            Err(EngineError::RunFenced) => return Ok(()),
            Err(e) => return Err(e),
        }
        let closed_key = market_wait_key(&e.primary, &bot)?;
        let tick_start = crate::codec::format_time(clock.now());
        let attempts = &mut e.attempts.entry(id).or_insert_with(||model::Produced::new(Attempts::default(),credential_version.clone())).value;
        let retry_producer=credential_version.clone();
        let mut recovered = None;
        let stop = e.stop.clone();
        let stopping = move || stop.load(Ordering::SeqCst);
        let below_minimum = |bot_id, transaction_ids| e.events.send(EngineEvent::BelowMinimum { bot_id, transaction_ids });
        let claimed = |bot_id| e.events.send(EngineEvent::StatusChanged { bot_id });
        let cx = TickContext { credential_version, prices: &e.prices, process_start: e.process_start.ok_or_else(||EngineError::Data("engine start time missing".into()))?, stopping: &stopping, below_minimum: &below_minimum, claimed: &claimed };
        // What this tick records is announced after it returns, when its writes have committed: rows by id (every row
        // the tick inserts, as 2.x's after_create_commit hears every create), and a new funds mail marker.
        let last_tx: i64 = e.primary.query_row("SELECT coalesce(max(id), 0) FROM transactions", [], |r| r.get(0))?;
        let funds_marker = |c: &Connection| c.query_row(&format!("SELECT json_extract(transient_data, '$.{}') FROM bots WHERE id = ?1", tick::FUNDS_MAIL_PENDING),
                                                         [id], |r| r.get::<_, Option<String>>(0));
        let funds_before = funds_marker(&e.primary)?;
        let waiting = waiting_rows(&e.primary, id)?;
        let info_before = info_marker(&e.primary, id)?;
        let selling_before = bot.selling();
        let unresolved = bot.rust_placement().is_some();
        // A17-4 item 2: judged before the tick, so the wake goes out whichever refusal the tick then returns.
        let ranking_wake = super::index::ranking_wake(&e.primary, &bot, clock.now(), &mut e.resyncs.ranking_sent)?;
        let ticked = tick::tick_recovering_for_run(&e.primary, &venue, &mut bot, clock, attempts, &mut recovered, &cx).await;
        // Whatever the tick wrote (its sweep's fills, its placement), on success or on error, the bot is announced, with
        // nothing read to decide; each order it placed is announced and gets its follow-up poll (`after_tick`).
        let flipped = bot.selling() != selling_before;
        if flipped {
            deferred = bot.rust_defer_until_us()?.filter(|&t| t >= now_us);
            e.events.send(EngineEvent::Reversed { bot_id: id });
            e.condition_at.remove(&id);
            // D-FLIP-CANCEL-AFTER: the transaction is committed even when Fundable failed.
            // Captured cancels run in this pass and their normal follow-up polls are queued.
            run_reversals(e, clock).await?;
        }
        e.events.send(EngineEvent::OrderUpdated { bot_id: id });
        if unresolved && model::load_bot(&e.primary, id).is_ok_and(|now| now.rust_placement().is_none()) { e.events.send(EngineEvent::OrderAnswered { bot_id: id }); }
        let committed = after_tick(e, id, &tick_start, last_tx, recovered, clock,&retry_producer);
        // The sweep's writes (polling::sweep), those committed before an error of it included.
        for tx in written_since(&e.primary, &waiting).unwrap_or_default() { e.events.send(EngineEvent::OrderWritten { bot_id: id, transaction_id: tx }); } // allow-swallow: what the page hears is display only; the tick's own outcome follows
        // After its rows are announced, so the page shows the failed order its status bar names.
        e.events.send(EngineEvent::TickEnded { bot_id: id });
        for external_id in ranking_wake { e.events.send(EngineEvent::RankingMissing { external_id }); }
        announce_condition_infos(e, id, info_before)?;
        let outcome = ticked?;
        e.run_keys.insert(id, bot.run_identity()?);
        committed?;
        let repeat = matches!(&outcome, TickOutcome::Stale { source, .. } if e.stale_logged.get(&id) == Some(source));
        if !repeat { super::log(&format!("bot {id}: {outcome:?}")); }
        match &outcome {
            TickOutcome::Stale { source, .. } => { e.stale_logged.insert(id, *source); }
            _ => { e.stale_logged.remove(&id); }
        }
        // tick.rs leaves the funds marker with the stamp where 2.x mails BotAlertsMailer#end_of_funds. The stamp alone is
        // no signal: a failure that stops the bot stamps it too, and its mail rides the error or stopped marker instead.
        let funds_after = funds_marker(&e.primary)?;
        if funds_after.is_some() && funds_after != funds_before {
            e.events.send(EngineEvent::FundsLow { bot_id: id, user_id: bot.user_id, quote_asset_id: bot.quote_asset_id() });
        }
        if let Some(step)=e.cache_insert_step.take(){step(&e.primary)?;}
        if !model::owns_identity(&e.primary, id, &bot.run_identity()?)? {
            e.retry_at.remove(&id); e.closed_until.remove(&id); e.attempts.remove(&id);
            return Ok(());
        }
        match outcome {
            TickOutcome::MarketClosed { until, producer } => {
                e.closed_until.insert(id, (model::Produced::new(until.timestamp_micros(),producer), closed_key));
                e.retry_at.remove(&id); e.reconcile_at.remove(&id); e.attempts.remove(&id);
            }
            TickOutcome::RetryAfter(d) => { e.retry_at.insert(id, model::Produced::new(clock.now().timestamp_micros() + d.as_micros() as i64,retry_producer.clone())); }
            TickOutcome::AwaitingReconciliation => { e.retry_at.remove(&id); e.reconcile_at.insert(id, model::Produced::new(clock.now().timestamp_micros() + RECONCILE_EVERY_US,retry_producer.clone())); }
            TickOutcome::Done { .. } | TickOutcome::Flipped => { e.retry_at.remove(&id); e.reconcile_at.remove(&id); e.condition_at.remove(&id); }
            // Rescheduled: `retrying` until the next checkpoint, as 2.x's reschedule leaves it.
            TickOutcome::Rescheduled => {
                // A flip can change both anchor and cadence before Fundable raises.
                let next = model::load_bot(&e.primary, id)?.rust_defer_until_us()?.unwrap_or(cps.next_us);
                deferred = Some(next).filter(|&t| t >= now_us);
                if flipped { e.retry_at.remove(&id); }
                else { e.retry_at.insert(id, model::Produced::new(next + AFTER_CHECKPOINT_US, retry_producer.clone())); }
                e.reconcile_at.remove(&id);
            }
            // The bot stays due and is rechecked after a bounded wait: an expired retry time left here would pull every wake to now.
            TickOutcome::Stale { .. } => { e.retry_at.insert(id, model::Produced::new(clock.now().timestamp_micros() + STALE_RECHECK_US,retry_producer.clone())); }
            TickOutcome::Skipped | TickOutcome::Stopped => { e.retry_at.remove(&id); e.reconcile_at.remove(&id); e.attempts.remove(&id); }
            // Bot::PriceLimitCheckJob.set(wait_until: Time.now.utc.end_of_minute).
            TickOutcome::Paused => {
                e.retry_at.remove(&id); e.reconcile_at.remove(&id); e.attempts.remove(&id);
                let paused = model::load_bot(&e.primary, id)?;
                let kind = model::condition_paused_type(&e.primary, &paused)?.unwrap_or(super::conditions::Rule::Price);
                let at = super::conditions::next_at(&paused, kind, clock.now())?.timestamp_micros();
                e.condition_at.insert(id, at);
                *wake = (*wake).min(at);
                return Ok(());
            }
        }
    }
    // Only entries that still apply count: a stale one (bot stopped and restarted) would spin the loop.
    if bot.status != crate::enums::BotStatus::Retrying && !due { e.retry_at.remove(&id); }
    if bot.rust_placement().is_none() && !due { e.reconcile_at.remove(&id); }
    // A deferral blocks retries in both the due decision and the wake calculation.
    for at in [e.retry_at.get(&id).map(|t|&t.value).filter(|_| deferred.is_none()), e.reconcile_at.get(&id).map(|t|&t.value), e.closed_until.get(&id).map(|(t, _)| &t.value).filter(|&&t| t > now_us)].into_iter().flatten() { *wake = (*wake).min(*at); }
    if let Some(t) = deferred {
        *wake = (*wake).min(t + AFTER_CHECKPOINT_US);
    } else {
        let next = checkpoints(bot.started_at_us()?.unwrap_or(anchor), clock.now().timestamp_micros(), bot.effective().unwrap_or(eff))?.next_us;
        *wake = (*wake).min(next + AFTER_CHECKPOINT_US);
    }
    Ok(())
}

/// Runs until a stop request (`Err(EngineError::Stopped)`) or an engine-level error; the caller exits accordingly.
/// Release builds abort on panic, so a half-alive process that serves pages while nothing trades cannot exist.
pub async fn run<F: VenueFactory>(mut e: Engine<F>, clock: &dyn Clock) -> Result<Infallible, EngineError> {
    loop {
        if e.stopping() { return Err(EngineError::Stopped); }
        // Tests: a tick that has begun, for a stop to arrive in (it finishes before the engine stops, PLAN-B7 r4.7).
        crate::stop::pause_async("in-tick").await;
        let wake = step(&mut e, clock).await?;
        if e.stopping() { return Err(EngineError::Stopped); }
        let wait = (wake - clock.now().timestamp_micros()).max(0) as u64;
        // A notify (a stop, or the web UI) cuts the sleep short; one stored before the sleep began counts too.
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_micros(wait)) => {}
            _ = e.wake.notified() => {}
        }
    }
}


/// The idle recovery phase, also exercised independently while composition engines remain unadmitted.
pub async fn reconcile_idle_intents<F: VenueFactory>(e: &mut Engine<F>, clock: &dyn Clock, wake: &mut i64) -> Result<(), EngineError> {
    e.process_start.get_or_insert(clock.now());
    for id in idle_bots_with_intents(&e.primary)? {
        if e.stopping() { break; }
        if let Err(err) = reconcile_idle(e, id, clock, wake).await {
            if matches!(err, EngineError::Lease(_) | EngineError::Store(_)) { return Err(err); }
            let changed=matches!(err,EngineError::CredentialsChanged);
            if !changed {super::log(&format!("[engine] bot {id}: placement reconciliation failed: {err:?}; retrying in 30 s"));}
            let now_us = clock.now().timestamp_micros();
            let at = if changed { credentials_retry(&e.primary, id, now_us)? } else { now_us + RECONCILE_EVERY_US };
            // Held under the bot's key as it is now, so the next wake keeps the wait (a key replaced since ends it at once).
            let producer = model::load_bot(&e.primary, id).and_then(|bot| e.venue_for(&bot)).ok().and_then(|(_, producer)| producer);
            e.reconcile_at.insert(id, model::Produced::new(at,producer));
            *wake = (*wake).min(at);
        }
    }
    Ok(())
}


/// A bot's open page gets the question about its unresolved order when it becomes due (placement::asked_from), once per
/// order: a page is not redrawn while its owner types.
fn ask_owners<F: VenueFactory>(e: &mut Engine<F>, clock: &dyn Clock, wake: &mut i64) -> Result<(), EngineError> {
    let mut s = e.primary.prepare("SELECT id FROM bots WHERE json_type(transient_data, '$.rust_placement') = 'object' ORDER BY id")?;
    let ids = s.query_map([], |r| r.get::<_, i64>(0))?.collect::<Result<Vec<_>, _>>()?;
    drop(s);
    e.asked.retain(|id, _| ids.contains(id));
    for id in ids {
        // A bot this build cannot read is logged and skipped by the pass itself.
        let Ok(Some((order, from))) = model::load_bot(&e.primary, id).and_then(|bot| placement::asked_from(&e.primary, &bot)) else { continue };
        if clock.now() < from { *wake = (*wake).min(from.timestamp_micros()); continue; }
        if e.asked.get(&id) == Some(&order) { continue; }
        e.asked.insert(id, order);
        // The signal marker gives way to the question.
        for event in [EngineEvent::SignalMarkerChanged { bot_id: id }, EngineEvent::OrderAnswered { bot_id: id }] { e.events.send(event); }
    }
    Ok(())
}

/// Every owner's answer about an unresolved order (placement::queue_answer), between sends: one that settles nothing leaves
/// its order as it was and says why in the bot's activity.
pub async fn run_answers<F: VenueFactory>(e: &mut Engine<F>, clock: &dyn Clock) -> Result<(), EngineError> {
    use placement::Settled;
    let mut s = e.primary.prepare("SELECT id FROM bots WHERE json_type(transient_data, '$.rust_placement.answer') = 'object' ORDER BY id")?;
    let ids = s.query_map([], |r| r.get::<_, i64>(0))?.collect::<Result<Vec<_>, _>>()?;
    drop(s);
    for id in ids {
        if e.stopping() { break; }
        let bot = match model::load_bot(&e.primary, id) {
            Ok(bot) => bot,
            Err(err) => { super::log(&format!("[engine] bot {id}: its answer could not be read: {err:?}")); continue }
        };
        let Some(answer) = placement::queued_answer(&bot) else {
            super::log(&format!("[engine] bot {id}: its stored answer about its unresolved order says nothing; the owner is asked again"));
            placement::forget_answer(&e.primary, id)?;
            e.events.send(EngineEvent::OrderAnswered { bot_id: id });
            continue;
        };
        let settled = match settle_answer(&e.primary, &e.factory, &e.cipher, id, &answer, false, clock).await {
            Err(err @ (EngineError::Lease(_) | EngineError::Store(_))) => return Err(err),
            Err(err) => { super::log(&format!("[engine] bot {id}: its order could not be settled as answered: {err:?}")); if answer.order_id.is_some() { Settled::Unread } else { Settled::Unreached } }
            Ok(settled) => settled,
        };
        let refused = match settled {
            Settled::Placed(tx) => {
                let producer = model::load_bot(&e.primary, id).and_then(|bot| e.venue_for(&bot)).ok().and_then(|(_, producer)| producer);
                e.polls.insert(tx, model::Produced::new((id, clock.now().timestamp_micros() + POLL_AFTER_US, Attempts::default()), producer));
                e.events.send(EngineEvent::OrderRecorded { bot_id: id, transaction_id: tx });
                None
            }
            Settled::NotPlaced | Settled::NotPlacedUnchecked => None,
            Settled::Unreached => Some("order_answer_unreached"),
            Settled::Unread | Settled::TooEarly => Some("order_answer_unread"),
            Settled::Mismatch => Some("order_answer_mismatch"),
            Settled::Gone => Some("order_answer_stale"),
        };
        match refused.map(|event| placement::drop_answer(&e.primary, id, &answer, event, clock.now())) {
            Some(Err(err @ (EngineError::Lease(_) | EngineError::Store(_)))) => return Err(err),
            Some(Err(err)) => super::log(&format!("[engine] bot {id}: its answer could not be put aside: {err:?}; retried at the next pass")),
            Some(Ok(())) => {}
            None => { e.reconcile_at.remove(&id); }
        }
        // The figures, the page's status and lines, the signal marker and the notice, in that order.
        for event in [EngineEvent::OrderUpdated { bot_id: id }, EngineEvent::StatusChanged { bot_id: id }, EngineEvent::SignalMarkerChanged { bot_id: id }, EngineEvent::OrderAnswered { bot_id: id }] { e.events.send(event); }
    }
    Ok(())
}

/// A one-shot request is taken under the claim's lock. A surviving taken request belongs to a
/// previous process: discard it, leaving any durable placement to the normal recovery loop.
pub async fn run_commands<F: VenueFactory>(e: &mut Engine<F>, clock: &dyn Clock) -> Result<(),EngineError> {
    for kind in [super::amount::TxKind::Liquidation, super::amount::TxKind::Redeploy] { run_command(e, clock, kind).await?; }
    Ok(())
}

async fn run_command<F: VenueFactory>(e: &mut Engine<F>, clock: &dyn Clock, kind: super::amount::TxKind) -> Result<(),EngineError> {
    use super::{liquidation, redeploy};
    let liquidating = kind == super::amount::TxKind::Liquidation;
    let (key, select) = if liquidating { (liquidation::REQUEST_KEY, liquidation::PENDING_SQL) } else { (redeploy::REQUEST_KEY, redeploy::PENDING_SQL) };
    let name = super::composition::name(kind).expect("composition kind");
    let refuse = |c: &Connection, id: i64, reason: serde_json::Value| if liquidating { liquidation::refuse(c,id,reason,clock) } else { redeploy::refuse(c,id,reason,clock) };
    let clear = |c: &Connection, id: i64, request: &serde_json::Value| if liquidating { liquidation::clear(c,id,request) } else { redeploy::clear(c,id,request) };
    let mut s=e.primary.prepare(&format!("SELECT id FROM bots WHERE {select} ORDER BY id"))?;
    let ids=s.query_map([],|r|r.get::<_,i64>(0))?.collect::<Result<Vec<_>,_>>()?;
    drop(s);
    for id in ids {
        if e.stopping() { break; }
        let request=model::locked(&e.primary,|c|{
            let bot=model::load_bot(c,id)?;
            let mut request=bot.transient[key].clone();
            if !request.is_object() || (liquidating && request.get("holdings").is_none()) {return Ok(None);}
            if request.get("taken_at").is_some() {
                clear(c,id,&request)?;
                return Ok(None);
            }
            request["taken_at"]=serde_json::json!(clock.now().timestamp());
            model::merge_transient_compact(c,id,&[(key,request.clone())])?;
            Ok(Some(request))
        })?;
        let Some(request)=request else {
            e.events.send(EngineEvent::TickEnded {bot_id:id});
            e.events.send(EngineEvent::OrderUpdated {bot_id:id});
            continue;
        };
        let start=crate::codec::format_time(clock.now());
        let last_tx=e.primary.query_row("SELECT COALESCE(max(id),0) FROM transactions",[],|r|r.get(0));
        let mut producer=None;
        let outcome=async {
            let last_tx=last_tx?;
            let bot=model::load_bot(&e.primary,id)?;
            // These refusals must land even when credentials cannot construct a venue.
            if matches!(bot.status,crate::enums::BotStatus::Deleted | crate::enums::BotStatus::Archived) {
                return refuse(&e.primary,id,serde_json::json!("archived"));
            }
            if model::key_pending(&e.primary,&bot)? || model::key_fenced(&e.primary,&bot)? {
                return refuse(&e.primary,id,serde_json::json!("api_key_pending"));
            }
            let (venue,version)=e.venue_for(&bot)?;
            producer=version.clone();
            let stop=e.stop.clone();
            let stopping=move || stop.load(Ordering::SeqCst);
            let cx=TickContext {credential_version:version,prices:&e.prices,process_start:e.process_start.unwrap_or(clock.now()),stopping:&stopping,below_minimum:&|_,_|{},claimed:&|_|{}};
            let result=if liquidating { liquidation::run(&e.primary,&venue,id,&request["holdings"],clock,&cx).await } else { redeploy::run(&e.primary,&venue,id,clock,&cx).await };
            after_tick(e,id,&start,last_tx,None,clock,&producer)?;
            result
        }.await;
        // A command's sweep owes the same StopJobs as a tick's, even on a refusal or error.
        // Drain before compare-clear or error reporting can fail and leave the bot scheduled.
        let status_of = |c: &Connection| c.query_row("SELECT status FROM bots WHERE id = ?1", [id], |r| r.get::<_, i64>(0)).optional();
        let status_before = status_of(&e.primary);
        let outcome=tick::end_of_run(&e.primary,id,clock.now(),outcome);
        // Announce a committed stop before cleanup or error reporting can fail.
        if let (Ok(before), Ok(after)) = (status_before, status_of(&e.primary)) { if before != after { e.events.send(EngineEvent::StatusChanged { bot_id: id }); } }
        // Compare-clear precedes propagation, including SQL, credential, and lease failures.
        clear(&e.primary,id,&request)?;
        // D-LIQUIDATION-ONE-LINE: the failure line is written before the redraw that announces it.
        let failed=match &outcome { Err(err)=>model::log_activity(&e.primary,id,&format!("{name}_failed"),model::Level::Error,serde_json::json!({"reason":format!("{err:?}")}),clock.now()), Ok(())=>Ok(()) };
        // D-6C-6: after_tick ran before compare-clear; redraw after it so the status bar ends with this request.
        e.events.send(EngineEvent::TickEnded {bot_id:id});
        e.events.send(EngineEvent::OrderUpdated {bot_id:id});
        failed?;
        if let Err(err)=outcome {
            if matches!(err,EngineError::Lease(_) | EngineError::Store(_)) {return Err(err);}
            super::log(&format!("[engine] {name} bot={id}: {err:?}"));
        }
    }
    Ok(())
}

pub const RULES_SCHEDULE: crate::jobs::schedule::Schedule = crate::jobs::schedule::Schedule::EveryHours { every: 4, minute: 0 };

/// PLAN-A9 O3: every queued API order (engine::api_orders), oldest first, each through its signal bot, until the queue is
/// empty or `api_orders::DRAIN` has passed. A bot's failure answers its request (nothing sent: `order_failed`; mid-send:
/// ambiguous, its intent left to recovery) and is logged.
pub async fn run_api_orders<F: VenueFactory>(e: &mut Engine<F>, clock: &dyn Clock) -> Result<(), EngineError> {
    use super::api_orders::{self, Outcome};
    if e.sweep_pending {
        api_orders::sweep_orders(&e.primary)?;
        e.sweep_pending = false;
    }
    let until = tokio::time::Instant::now() + api_orders::DRAIN;
    for id in api_orders::queued(&e.primary)? {
        if e.stopping() || tokio::time::Instant::now() >= until { break; }
        let Some(request) = api_orders::take(&e.primary, id, clock.now())? else { continue };
        let result = match request.bot_id {
            Some(bot_id) => { let r = api_order(e, &request, bot_id, clock).await; e.events.send(EngineEvent::OrderUpdated { bot_id }); r }
            None => standalone_order(e, &request, clock).await,
        };
        // Every path answers; one that did not (nothing sent) must not leave its caller waiting for the cap.
        if result.is_ok() && api_orders::still_taken(&e.primary, id)? { api_orders::finish(&e.primary, id, &Outcome::Busy)?; }
        if let Err(err) = result {
            if matches!(err, EngineError::Lease(_) | EngineError::Store(_)) { return Err(err); }
            super::log(&format!("[engine] api order {id} (bot {:?}): {err:?}", request.bot_id));
            let mid_send = e.primary.query_row("SELECT state = 'sending' FROM rust_api_orders WHERE id = ?1", [id], |r| r.get::<_, bool>(0)).optional()?.unwrap_or(false);
            let outcome = if mid_send { Outcome::Ambiguous { errors: vec!["the order's outcome could not be recorded".into()] } }
                else { Outcome::Failed { errors: vec!["An unexpected error occurred.".into()] } };
            api_orders::finish(&e.primary, id, &outcome)?;
        }
    }
    Ok(())
}

/// One taken request: the key validation saw, then the order (signal::run_api_order, which asks BotOrder's late
/// `bot_refusal` on the bot it sizes from). Retried in the same take while the pair changed under it, until its send deadline.
async fn api_order<F: VenueFactory>(e: &mut Engine<F>, request: &super::api_orders::Request, bot_id: i64, clock: &dyn Clock) -> Result<(), EngineError> {
    use super::api_orders::{self, Outcome};
    loop {
        let now = clock.now();
        if now > request.send_by { return api_orders::finish(&e.primary, request.id, &Outcome::Busy); }
        let bot = model::load_bot(&e.primary, bot_id)?;
        let (venue, producer) = e.venue_for(&bot)?;
        // A key found to open another account (#710 7a) is the same key on every pass: refused here, never retried until
        // the send deadline (whatever `signal::late_refusal` says).
        if producer.is_none() || producer != request.credential_version || model::key_fenced(&e.primary, &bot)? {
            let exchange = model::exchange_name(&e.primary, &bot)?;
            return api_orders::finish(&e.primary, request.id, &Outcome::Refused { code: "api_key_missing".into(),
                message: format!("No valid API key found for {exchange}. Please add an API key in Settings.") });
        }
        let start = crate::codec::format_time(clock.now());
        let last_tx: i64 = e.primary.query_row("SELECT coalesce(max(id), 0) FROM transactions", [], |r| r.get(0))?;
        let marker = signal_marker(&e.primary, bot.id)?;
        let step = {
            let stop = e.stop.clone();
            let stopping = move || stop.load(Ordering::SeqCst);
            let cx = TickContext { credential_version: producer.clone(), prices: &e.prices, process_start: e.process_start.ok_or_else(|| EngineError::Data("engine start time missing".into()))?,
                                   stopping: &stopping, below_minimum: &|_, _| {}, claimed: &|_| {} };
            super::signal::run_api_order(&e.primary, &venue, request, clock, &cx).await
        };
        if signal_marker(&e.primary, bot.id)? != marker { e.events.send(EngineEvent::SignalMarkerChanged { bot_id: bot.id }); }
        after_tick(e, bot.id, &start, last_tx, None, clock, &producer)?;
        if step? != super::signal::Step::Again { return Ok(()); }
    }
}

/// PLAN-A9 O4: one taken standalone request (no bot): the account's trading key on its venue, as validation saw it, then
/// api_orders::place_standalone. A key replaced since validation places nothing (`api_key_missing`).
async fn standalone_order<F: VenueFactory>(e: &mut Engine<F>, request: &super::api_orders::Request, clock: &dyn Clock) -> Result<(), EngineError> {
    use super::api_orders::{self, Outcome};
    let (exchange_id, account) = request.standalone.as_ref().map(|s| (s.exchange_id, s.account)).ok_or_else(|| EngineError::Data(format!("api order {}: no bot and no exchange", request.id)))?;
    if clock.now() > request.send_by { return api_orders::finish(&e.primary, request.id, &Outcome::Busy); }
    let (venue, producer) = venue_for(&e.primary, &e.factory, &e.cipher, &model::Bot::key_holder(account))?;
    if producer.is_none() || producer != request.credential_version {
        let exchange: String = e.primary.query_row("SELECT coalesce(name, '') FROM exchanges WHERE id = ?1", [exchange_id], |r| r.get(0)).optional()?.unwrap_or_default();
        return api_orders::finish(&e.primary, request.id, &Outcome::Refused { code: "api_key_missing".into(),
            message: format!("No valid API key found for {exchange}. Please add an API key in Settings.") });
    }
    let stop = e.stop.clone();
    let stopping = move || stop.load(Ordering::SeqCst);
    let cx = TickContext { credential_version: producer, prices: &e.prices, process_start: e.process_start.ok_or_else(|| EngineError::Data("engine start time missing".into()))?,
                           stopping: &stopping, below_minimum: &|_, _| {}, claimed: &|_| {} };
    api_orders::place_standalone(&e.primary, &venue, request, clock, &cx).await
}

#[cfg(test)]
mod wait_key_tests {
    /// Codex 2a r1: a source row deleted and reinserted unchanged keeps the key (the base read's own order), and two
    /// groups read in their stored order.
    #[test]
    fn the_wait_key_keeps_its_rows_across_a_reinsert_and_orders_groups_as_stored() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(r#"CREATE TABLE "indices" ("id" integer PRIMARY KEY AUTOINCREMENT NOT NULL, "external_id" varchar, "source" varchar, "top_coins" json, "weights" json DEFAULT '{}');
            CREATE UNIQUE INDEX "index_indices_on_external_id_and_source" ON "indices" ("external_id", "source");
            INSERT INTO indices (external_id, source, top_coins) VALUES ('top-coins', 'a', '["x"]'), ('top-coins', 'b', '["y"]'), ('defi', 'a', '["z"]');"#).unwrap();
        let one = [Some("top-coins".to_string())];
        let before = super::wait_index(&c, &one).unwrap();
        c.execute_batch("DELETE FROM indices WHERE external_id = 'top-coins' AND source = 'a'; INSERT INTO indices (external_id, source, top_coins) VALUES ('top-coins', 'a', '[\"x\"]');").unwrap();
        assert_eq!(super::wait_index(&c, &one).unwrap(), before);
        assert_eq!(super::wait_index(&c, &[None]).unwrap(), "[]");
        let two = super::wait_index(&c, &[Some("defi".into()), Some("top-coins".into())]).unwrap();
        assert_eq!(serde_json::from_str::<Vec<String>>(&two).unwrap(), vec![super::wait_index(&c, &[Some("defi".into())]).unwrap(), before]);
    }
}

#[cfg(test)]
mod stop_tests {
    fn shutdown() -> super::Shutdown {
        super::Shutdown { flag: Default::default(), wake: Default::default(), stopped: std::sync::Arc::new(tokio::sync::watch::channel(false).0) }
    }

    /// A latch already set when the handlers go in: the stop is requested before `on_signals` returns, with no task
    /// polled in between, so the loop's first `stopping()` sees it (Codex B6-0a r1 P1).
    #[test]
    fn a_stdin_latch_set_before_the_handlers_is_the_engines_stop_before_any_yield() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            crate::stop::request();
            let stop = shutdown();
            stop.on_signals();
            assert!(stop.is_requested());
        });
    }

    /// One set later, on the stdin thread: the flag is set on that thread, before the runtime polls anything.
    #[test]
    fn a_stdin_latch_set_later_is_the_engines_stop_on_the_thread_that_set_it() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let stop = shutdown();
            stop.on_signals();
            std::thread::spawn(crate::stop::request).join().unwrap();
            assert!(stop.is_requested());
        });
    }
}
