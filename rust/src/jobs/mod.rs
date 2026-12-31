//! The in-process scheduler. While the Rust engine owns an install, 2.x and Solid Queue are stopped, so the
//! recurring jobs of config/recurring.yml that the install needs run here. There is no job table: like the bots' ticks
//! (engine/run.rs), each job's next run is derived from its schedule and its last success (state.rs).
//!
//! One runner runs one job at a time. When several are due, the oldest due runs first; a job due only because it was
//! woken never runs ahead of a job whose scheduled fire is overdue past its staleness bound. Every run has an overall
//! deadline (Spec::deadline, DEADLINE by default): past it the run is dropped and recorded as an error. A retry is a later
//! due time, never a sleep. A wake (Wakers::wake, or an engine event the job wants) makes the job due from the moment the
//! runner sees it. One that arrives while the job runs runs it again right after: Solid Queue's discard-on-conflict, plus
//! the delay 2.x adds so a sync lands after the one in flight, become "run again once
//! the current run ends". On stop, the job in hand is dropped at its next await and nothing is recorded for it, so a
//! scheduled run is due again at the next start. A job's blocking work is a sequence of bounded units (one chunk each,
//! import::publish), so a deadline or a stop takes effect within one unit: no abandoned closure outlives its unit.
//!
//! A job may be registered once per scope (`Spec::scope`, e.g. a ledger sync per API key): each scope has its own due
//! time, wakes and record (`rust_job.<name>:<scope>`).
pub mod app_update;
pub mod asset_color;
pub mod broker_listings;
pub mod categories;
pub mod coingecko;
pub mod data_api;
pub mod import;
pub mod market;
pub mod progress;
pub mod reference;
pub mod resolve;
pub mod schedule;
pub mod setup_sync;
pub mod synchronizer;
pub mod state;

use crate::crypto::Cipher;
pub mod notifications;
use crate::engine::events::EngineEvent;
use crate::engine::{log, Clock};
use chrono::{DateTime, Utc};
use rusqlite::Connection;
use schedule::{first_due, Jitter, Schedule};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::mpsc::{error::TryRecvError, UnboundedReceiver};
use tokio::sync::{watch, Notify};

/// While idle, re-read the clock at least this often: a wall-clock step is noticed within a minute.
const IDLE: Duration = Duration::from_secs(60);

/// How long the runner's record waits for SQLite's write lock (another job's write unit holds it at most 100 ms).
const RECORD_BUSY: Duration = Duration::from_secs(1);

/// What the runner records for a run.
#[derive(Debug)]
enum Record { Success, Run, Error(String) }

/// A run's overall deadline unless its Spec declares another. Generous for every reference job: the longest, the stock
/// pull, is two 60 s reads and a chunked import. A job that may need longer (a full ledger sync) declares its own.
pub const DEADLINE: Duration = Duration::from_secs(600);

pub type AttributedJobFuture<'a> = Pin<Box<dyn Future<Output=crate::engine::model::Produced<Outcome>>+'a>>;
pub type JobFuture<'a> = Pin<Box<dyn Future<Output = Outcome> + 'a>>;

/// Rows per write unit of a bulk import (import::publish): no other writer waits on SQLite's write lock for longer
/// than one chunk.
pub const CHUNK: usize = 500;

/// What a run gets: the scheduler's database handle, the clock, and the runner's wakers, so a run that ends early can
/// wake itself to go on (S-7.7: the runner runs it again as soon as it is free, other due jobs first). Outside the
/// scheduler (a hand-run job, a test), `Wakers::default()`: such a wake reaches no runner.
pub struct Cx<'a> { pub db: Db, pub clock: &'a dyn Clock, pub wakers: Wakers }

/// The scheduler's connection for job work (a `store::open` of its own) and the instance's cipher.
#[derive(Default)]
struct PendingDb { count: std::sync::atomic::AtomicUsize, idle: Notify }
struct PendingUnit(Arc<PendingDb>);
impl Drop for PendingUnit {
    fn drop(&mut self) {
        if self.0.count.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) == 1 { self.0.idle.notify_waiters(); }
    }
}

#[derive(Clone)]
pub struct Db { pending: Arc<PendingDb>, pub notifications: notifications::Notifications, conn: Arc<Mutex<Connection>>, cipher: Arc<Cipher>, longest_hold_us: Arc<std::sync::atomic::AtomicU64> }

impl Db {
    pub fn with_notifications(mut self, notifications: notifications::Notifications) -> Self { self.notifications = notifications; self }

    /// A timed-out future may leave a queued or running blocking unit. Join all of them
    /// before looking up the owner or publishing completion, including units awaiting the mutex.
    pub async fn settled(&self) {
        loop {
            let idle = self.pending.idle.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if self.pending.count.load(std::sync::atomic::Ordering::SeqCst) == 0 { return; }
            idle.await;
        }
    }

    /// Capture the owner before the run, so a key removed by outstanding work cannot
    /// erase the destination of that run's timeout notification.
    pub async fn completion_owner(&self, name: &str, scope: Option<&str>) -> Option<i64> {
        if name != crate::tracker::jobs::TRACKER_LEDGER && name != crate::sync::jobs::LEDGER_SYNC { return None; }
        let Some(id) = scope.and_then(|s| s.parse::<i64>().ok()) else {
            log("[tracker] deadline completion scope unavailable"); return None;
        };
        if name == crate::tracker::jobs::TRACKER_LEDGER { return Some(id); }
        match self.run(move |c, _| c.query_row("SELECT user_id FROM api_keys WHERE id=?1", [id], |r| r.get::<_, i64>(0)).map_err(|error| match error {
            rusqlite::Error::SqliteFailure(code, detail) => format!("SQLite {:?} (extended {}): {}", code.code, code.extended_code, match detail.as_deref() { Some("no such table: api_keys") => "owner table missing", Some("no such column: user_id") => "owner column missing", _ => "owner query failed" }),
            rusqlite::Error::QueryReturnedNoRows => "owner row missing".into(),
            rusqlite::Error::InvalidColumnType(_, _, kind) => format!("owner column has {kind:?} type"),
            _ => "owner query could not decode its result".into(),
        })).await {
            Ok(owner) => Some(owner),
            Err(reason) => { log(&format!("[tracker] deadline completion owner unavailable: {reason}")); None }
        }
    }

    pub async fn deadline_completion(&self, captured: Option<i64>, name: &str, scope: Option<&str>) {
        // Draining is unconditional, even for unknown owners and unrelated job kinds.
        self.settled().await;
        // A tax report past its deadline ends `failed`, its owner read from its row (PLAN-A12 r1 #1).
        if name == crate::tax::job::JOB { crate::tax::job::deadline(self).await; return; }
        // An import's toast follows the runner (web::sync_status): nothing else to end here.
        let _ = (captured, scope);
    }

    pub fn longest_write_hold(&self) -> Duration { Duration::from_micros(self.longest_hold_us.load(std::sync::atomic::Ordering::Relaxed)) }
    pub fn note_write_hold(&self, held: Duration) { self.longest_hold_us.fetch_max(u64::try_from(held.as_micros()).unwrap_or(u64::MAX), std::sync::atomic::Ordering::Relaxed); }

    /// (`balance_store::fallback` on an install without the balance stores; a connection that cannot read its schema fails its
    /// first unit as it would have.)
    pub fn new(conn: Connection, cipher: Cipher) -> Self { let _ = crate::sync::balance_store::fallback(&conn); Self { pending: Arc::new(PendingDb::default()), notifications: notifications::Notifications::default(), conn: Arc::new(Mutex::new(conn)), cipher: Arc::new(cipher), longest_hold_us: Arc::new(std::sync::atomic::AtomicU64::new(0)) } }

    /// Runs `f` on tokio's blocking pool, as the web's App::db does. Every SQLite statement and every large JSON walk of a
    /// job goes through here: nothing holds the runtime thread the engine ticks on past its 250 ms bound, and a wait
    /// on SQLite's lock happens off that thread. One call is one bounded unit (a read, or one chunk's transaction): a
    /// blocking closure cannot be cancelled, so a dropped run's work ends with its unit. Inside:
    /// `BEGIN IMMEDIATE` for a multi-statement write, and no transaction outlives the closure.
    pub async fn run<R: Send + 'static>(&self, f: impl FnOnce(&Connection, &Cipher) -> Result<R, String> + Send + 'static) -> Result<R, String> {
        let me = self.clone();
        self.pending.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let unit = PendingUnit(self.pending.clone());
        tokio::task::spawn_blocking(move || {
            let _unit = unit;
            let c = me.conn.lock().unwrap_or_else(PoisonError::into_inner);
            let bound: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM pragma_function_list WHERE name='rust_index_decrypt')",[],|r|r.get(0)).map_err(|_|"index configuration reader unavailable".to_string())?;
            if !bound { crate::engine::provider::bind(&c,&me.cipher,&|k|std::env::var(k).ok()).map_err(|_|"index configuration reader unavailable".to_string())?; }
            let out = f(&c, &me.cipher);
            // A closure that returned early inside its own transaction must not leave the shared connection holding the
            // write lock into the next job.
            if !c.is_autocommit() {
                c.execute_batch("ROLLBACK").map_err(|_|"job transaction rollback failed".to_string())?;
                if out.is_ok(){return Err("job left an uncommitted transaction".into())}
            }
            out
        })
            .await
            .map_err(|e| format!("the blocking pool lost the work: {e}"))?
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Spec {
    /// The state key (`rust_job.<name>`), the log prefix, and what Wakers::wake names.
    pub name: &'static str,
    /// None for a job registered once; Some for one registered per scope (an API key id, …): its own schedule, wakes and
    /// record, `rust_job.<name>:<scope>`. Owned: scopes are known only at run time, and nothing is leaked.
    pub scope: Option<String>,
    /// None: on demand only (wakes and events).
    pub schedule: Option<Schedule>,
    pub jitter: Jitter,
    pub retry: Retry,
    /// The run's overall deadline: past it the run is dropped and recorded as an error. DEADLINE unless the job
    /// declares its own.
    pub deadline: Duration,
}

/// ActiveJob's retry_on. Transient and rate-limited outcomes are counted apart, as ActiveJob counts each retry_on apart.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Retry {
    None,
    /// `wait: :polynomially_longer, attempts: n`: executions⁴ + 2 s. ActiveJob's 15 % jitter is left out (timing only).
    Polynomial { attempts: u32 },
    /// `wait: w, attempts: n`.
    Fixed { wait_secs: u64, attempts: u32 },
}

impl Retry {
    /// The wait before the next execution after `n` failed ones, or None once the attempts are spent.
    pub fn wait(&self, n: u32) -> Option<Duration> {
        match *self {
            Retry::None => None,
            Retry::Polynomial { attempts } => (n < attempts).then(|| Duration::from_secs((n as u64).pow(4) + 2)),
            Retry::Fixed { wait_secs, attempts } => (n < attempts).then(|| Duration::from_secs(wait_secs)),
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// The run refreshed its data completely: recorded as a success, which is what a source's freshness reads.
    Done,
    /// The run ended well but refreshed nothing (an empty payload, no venue to serve): recorded as a run only, so the
    /// source keeps its age.
    NothingNew,
    /// An error 2.x logs, raises or returns without retrying. Recorded as the job's last error.
    Failed(String),
    /// Client::TransientNetworkError, or any failure the job's 2.x class retries.
    Transient(String),
    /// Client::RateLimitedError.
    RateLimited(String),
}

/// Why a run happened. A run receives every wake that made it due since the previous run, in arrival order.
#[derive(Clone, Debug, PartialEq)]
pub enum Wake { Schedule, Manual(Option<i64>), Event(EngineEvent) }

pub trait Job {
    /// Whether the admin jobs page (A25) may wake it by hand. False for a slot that only spawns other jobs.
    fn manual(&self) -> bool { true }
    /// S1: registered scope factories create a real job when a newly saved key/user is first woken.
    fn spawn(&self, _name: &str, _scope: Option<&str>) -> Option<Box<dyn Job>> { None }
    fn spec(&self) -> Spec;
    /// Engine events this job runs on. None by default.
    fn wants(&self, _event: &EngineEvent) -> bool { false }
    fn run<'a>(&'a self, cx: Cx<'a>, wakes: Vec<Wake>) -> JobFuture<'a>;
    fn run_attributed<'a>(&'a self,cx:Cx<'a>,wakes:Vec<Wake>)->AttributedJobFuture<'a>{
        Box::pin(async move { crate::engine::model::Produced::new(self.run(cx,wakes).await,None) })
    }
}

/// Wakes jobs on demand from anywhere in the process. It is Send + Sync, because the web runs on other threads.
#[derive(Clone, Default)]
pub struct Wakers(Arc<Shared>);

/// A wake not yet delivered; `claimed`: a tracker sync's (`wake_claimed`), which a run of its slot starting now absorbs.
type Pending = (String, Option<String>, Wake, bool);
type SlotId = (String, Option<String>);

/// `starts`: the runs of each slot that answer a press. `open`: the running slot's run does not (yet) answer one: it was
/// woken by engine events alone and has not said it reads wide (`Wakers::narrows`; an order-woken Binance ledger sync reads
/// only the account's traded pairs, item 3).
#[derive(Default)]
struct Queue { pending: Vec<Pending>, running: Option<SlotId>, open: bool, starts: std::collections::HashMap<SlotId, u64> }

#[derive(Default)]
struct Shared { pending: Mutex<Queue>, notify: Notify, engine:std::sync::OnceLock<Arc<Notify>>, listing: Mutex<Vec<Listed>>, watch: std::sync::OnceLock<Watch>,
    /// Wide imports being read beside the runner, and whether the history repair waits for them (`Wakers::import_beside`).
    beside: std::sync::atomic::AtomicUsize, repair_waits: std::sync::atomic::AtomicBool }

/// A wide import read beside the runner, for as long as it is held. The last one gone wakes the history repair that waited.
pub struct ImportBeside(Wakers);
impl Drop for ImportBeside {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::SeqCst;
        use crate::sync::binance_repair::{JOB, REPAIR_VERSION};
        if self.0.0.beside.fetch_sub(1, SeqCst) == 1 && self.0.0.repair_waits.swap(false, SeqCst) { self.0.wake(JOB, Some(&REPAIR_VERSION.to_string()), None); }
    }
}

/// Told the name and scope of a watched job (`WATCHED`) whose wake was queued, or whose slot started, ended or was woken.
type Watch = Arc<dyn Fn(&str, Option<&str>) + Send + Sync>;
/// The jobs a page's toast follows (web::sync_status): a ledger import, the tracker walk after it, and the history sweep.
const WATCHED: [&str; 3] = ["ledger_sync", "tracker_ledger", "portfolio_backfill"];

/// What the runner was doing when a tracker sync arrived: 2.x's sync jobs were `limits_concurrency to: 1, on_conflict:
/// :discard`, a press while one ran started nothing. Memory only, as the wakes are.
#[derive(Clone, Debug, Default)]
pub struct Snapshot { running: Option<SlotId>, open: bool, starts: std::collections::HashMap<SlotId, u64> }

/// A sync a press may start: its slot was not running when the press arrived, or its run was `open` (an order-woken run
/// that reads narrow, or has not said yet: one run follows it unless it says it reads wide before reading anything).
#[derive(Clone, Debug, PartialEq)]
pub struct Claim { slot: SlotId, starts: u64 }

impl Snapshot {
    pub fn claim(&self, job: &str, scope: Option<&str>) -> Option<Claim> {
        let slot = (job.to_string(), scope.map(String::from));
        if self.running.as_ref() == Some(&slot) && !self.open { return None; }
        Some(Claim { starts: self.starts.get(&slot).copied().unwrap_or(0), slot })
    }
}

/// A slot as the scheduler last published it (A25's admin page): read-only, a copy.
#[derive(Clone, Debug, PartialEq)]
pub struct Listed {
    pub name: &'static str,
    pub scope: Option<String>,
    pub schedule: Option<Schedule>,
    /// The next scheduled fire, plus its draw.
    pub scheduled: Option<DateTime<Utc>>,
    /// A failed run's retry, in memory only (lost on restart, as the runner loses it).
    pub retry_at: Option<DateTime<Utc>>,
    /// Woken and waiting for the runner.
    pub woken: bool,
    pub running: bool,
    pub manual: bool,
}

impl Wakers {
    pub fn import_beside(&self) -> ImportBeside { self.0.beside.fetch_add(1, std::sync::atomic::Ordering::SeqCst); ImportBeside(self.clone()) }
    /// Whether a wide import is being read beside the runner; if so the asking repair is woken once none is.
    pub fn repair_waits(&self) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        let reading = self.0.beside.load(SeqCst) > 0;
        if reading { self.0.repair_waits.store(true, SeqCst); }
        reading
    }
    /// Bind the process's engine once; every clone shares its wake handle.
    pub fn attach_engine(&self,wake:Arc<Notify>){self.0.engine.get_or_init(||wake);}
    pub fn wake_engine(&self){if let Some(wake)=self.0.engine.get(){wake.notify_one();}}

    /// Runs `job` (in `scope`, for a job registered per scope) as soon as the runner is free. `key` is the job's own to
    /// interpret (an api key id, a user id). If it is running, it runs again right after. A wake for a name and scope that
    /// has no slot is resolved and registered by the scheduler before delivery.
    pub fn wake(&self, job: &str, scope: Option<&str>, key: Option<i64>) {
        self.queue().pending.push((job.to_string(), scope.map(String::from), Wake::Manual(key), false));
        self.0.notify.notify_one(); // a permit is kept while the runner is busy: no wake is lost
        self.watched(job, scope);
    }

    /// The import toast's hook (web::sync_status): set once, by the web.
    pub fn on_change(&self, watch: impl Fn(&str, Option<&str>) + Send + Sync + 'static) { let _ = self.0.watch.set(Arc::new(watch)); }
    /// Whether the import toast's hook is set (a served app).
    pub fn watching(&self) -> bool { self.0.watch.get().is_some() }
    fn watched(&self, job: &str, scope: Option<&str>) {
        if let Some(watch) = self.0.watch.get().filter(|_| WATCHED.contains(&job)) { watch(job, scope); }
    }

    fn queue(&self) -> std::sync::MutexGuard<'_, Queue> { self.0.pending.lock().unwrap_or_else(PoisonError::into_inner) }

    pub fn snapshot(&self) -> Snapshot { let q = self.queue(); Snapshot { running: q.running.clone(), open: q.open, starts: q.starts.clone() } }

    /// Whether `claim` still holds: its slot is not running a run that covers it, and no such run of it began since the
    /// snapshot (that run covers it). An `open` run covers no press.
    pub fn holds(&self, claim: &Claim) -> bool { Self::held(&self.queue(), claim) }
    fn held(q: &Queue, claim: &Claim) -> bool {
        (q.running.as_ref() != Some(&claim.slot) || q.open) && q.starts.get(&claim.slot).copied().unwrap_or(0) == claim.starts
    }

    /// Wakes the claimed slot, as `wake`, if the claim still holds; else drops it. One check and push, under one lock.
    pub fn wake_claimed(&self, claim: Claim) -> bool {
        let mut q = self.queue();
        if !Self::held(&q, &claim) { return false; }
        let (job, scope) = claim.slot;
        q.pending.push((job.clone(), scope.clone(), Wake::Manual(None), true));
        drop(q);
        self.0.notify.notify_one();
        self.watched(&job, scope.as_deref());
        true
    }

    /// The runner takes `slot` in hand, its run woken by `earlier`: it is running, the claimed wakes waiting for it are this
    /// run's (they came before it read anything), and one more run of it that answers a press has begun, unless every wake is
    /// an engine event: that run is `open` until it says it reads wide (`narrows`). Other wakes wait for the next run.
    fn start(&self, slot: SlotId, earlier: &[Wake]) -> Vec<Wake> {
        let mut q = self.queue();
        let mine = Self::claimed(&mut q, &slot);
        // A Binance read beside the runner saying its result is in hand (`READ_DONE`) answers no press either: it stores a
        // read that began before it, and says so (`narrows`).
        q.open = !(earlier.is_empty() && mine.is_empty())
            && earlier.iter().chain(&mine).all(|w| matches!(w, Wake::Event(_)) || *w == Wake::Manual(Some(crate::sync::jobs::READ_DONE)));
        if !q.open { *q.starts.entry(slot.clone()).or_default() += 1; }
        q.running = Some(slot);
        mine
    }
    /// The claimed wakes of `slot` waiting, taken out of the queue.
    fn claimed(q: &mut Queue, slot: &SlotId) -> Vec<Wake> {
        let (mine, rest): (Vec<Pending>, Vec<Pending>) = std::mem::take(&mut q.pending).into_iter().partition(|(n, s, _, claimed)| *claimed && n == &slot.0 && s == &slot.1);
        q.pending = rest;
        mine.into_iter().map(|p| p.2).collect()
    }
    fn finish(&self) { let mut q = self.queue(); q.running = None; q.open = false; }

    /// An `open` run of `job` in `scope` says, before it reads anything, whether it reads narrow (item 3: an order-woken Binance
    /// ledger sync of a healthy key). Wide: it answers a press after all, as a run that began now would: the presses that
    /// came while it was open are its own (their claimed wakes are taken), and one more run of it that answers a press has
    /// begun. Narrow: it stays open, and those presses run after it. A run that never says stays open.
    pub fn narrows(&self, job: &str, scope: Option<&str>, narrow: bool) {
        let slot = (job.to_string(), scope.map(String::from));
        let mut q = self.queue();
        if narrow || !q.open || q.running.as_ref() != Some(&slot) { return; }
        Self::claimed(&mut q, &slot);
        q.open = false;
        *q.starts.entry(slot).or_default() += 1;
    }

    /// Runs `job` in `scope` for `wakes`, another slot's (a key that hands its run to its account's reader): engine events
    /// stay those events, so the reader's run is as narrow as they allow; anything else is one manual wake, as `wake`.
    pub fn forward(&self, job: &str, scope: Option<&str>, wakes: &[Wake]) {
        if wakes.is_empty() || !wakes.iter().all(|w| matches!(w, Wake::Event(_))) { return self.wake(job, scope, None); }
        self.queue().pending.extend(wakes.iter().map(|w| (job.to_string(), scope.map(String::from), w.clone(), false)));
        self.0.notify.notify_one();
        self.watched(job, scope);
    }

    /// The wakes not yet delivered, by job name and scope (for tests: what a request asked the runner to do).
    #[doc(hidden)]
    pub fn pending(&self) -> Vec<(String, Option<String>)> {
        self.queue().pending.iter().map(|(job, scope, _, _)| (job.clone(), scope.clone())).collect()
    }

    /// Every slot as the scheduler last published it: empty until a scheduler holding these wakers starts (or lists).
    pub fn listing(&self) -> Vec<Listed> { self.0.listing.lock().unwrap_or_else(PoisonError::into_inner).clone() }

    fn take(&self) -> Vec<Pending> {
        std::mem::take(&mut self.queue().pending)
    }
}

struct Slot {
    job: Box<dyn Job>,
    spec: Spec,
    /// The next scheduled fire, plus its draw.
    scheduled: Option<DateTime<Utc>>,
    retry_at: Option<DateTime<Utc>>,
    /// The failed run's wakes, which its retry replays (ActiveJob retries with the same arguments).
    replay: Vec<Wake>,
    pending: Vec<Wake>,
    /// When the runner first saw a pending wake: its due time, for "oldest due first".
    pending_since: Option<DateTime<Utc>>,
    transient: u32,
    rate: u32,
}

impl Slot {
    fn due(&self) -> Option<DateTime<Utc>> { [self.scheduled, self.retry_at, self.pending_since].into_iter().flatten().min() }

    fn push(&mut self, wake: Wake, now: DateTime<Utc>) {
        self.pending_since.get_or_insert(now);
        self.pending.push(wake);
    }

    /// Due now only because it was woken: neither its schedule nor its retry is due.
    fn woken_only(&self, now: DateTime<Utc>) -> bool {
        self.scheduled.is_none_or(|t| t > now) && self.retry_at.is_none_or(|t| t > now)
    }

    /// Its scheduled fire is overdue past the job's staleness bound (Schedule::stale_after: 2 × period + 1 h).
    fn overdue(&self, now: DateTime<Utc>) -> bool {
        matches!((self.spec.schedule, self.scheduled), (Some(s), Some(t)) if now - t > s.stale_after())
    }
}

pub type Resolver = Box<dyn Fn(&str, Option<&str>) -> Result<Box<dyn Job>, String>>;
/// Told the name and scope of each job that ran.
pub type Ran = Box<dyn Fn(&str, Option<&str>)>;

pub struct Scheduler {
    resolver: Option<Resolver>,
    ran: Option<Ran>,
    db: Db,
    /// The database file, for the runner's own state writes on a connection of their own (never behind `db`'s mutex,
    /// which a run dropped at its deadline may hold for its unit in hand). None: an in-memory database.
    records: Option<String>,
    slots: Vec<Slot>,
    wakers: Wakers,
    events: Option<UnboundedReceiver<EngineEvent>>,
}

impl Scheduler {
    /// `db`: the scheduler's own connection (its own `store::open`, as the web has its own). `events`: the engine's
    /// subscription (Engine::subscribe), or None. Ties in due time go by the order of `jobs`.
    pub fn new(db: Connection, cipher: Cipher, jobs: Vec<Box<dyn Job>>, events: Option<UnboundedReceiver<EngineEvent>>) -> Self {
        let slots = jobs.into_iter()
            .map(|job| Slot { spec: job.spec(), job, scheduled: None, retry_at: None, replay: vec![], pending: vec![], pending_since: None, transient: 0, rate: 0 })
            .collect();
        let records = db.path().filter(|p| !p.is_empty()).map(String::from);
        Self { db: Db::new(db, cipher), records, slots, wakers: Wakers::default(), events, resolver: None, ran: None }
    }

    pub fn with_notifications(mut self, notifications: notifications::Notifications) -> Self { self.db = self.db.with_notifications(notifications); self }

    pub fn with_resolver(mut self, resolver: Resolver) -> Self { self.resolver=Some(resolver); self }

    /// Told of every run, whatever its outcome, once it ended (`web::figure::warm::job_ran`).
    pub fn with_ran(mut self, ran: Ran) -> Self { self.ran=Some(ran); self }

    pub fn wakers(&self) -> Wakers { self.wakers.clone() }

    /// Every slot's name and scope, once the wakes queued so far are admitted (late scopes resolve here, as in `run`).
    /// The listing is published with them.
    pub fn slots(&mut self, now: DateTime<Utc>) -> Result<Vec<(String, Option<String>)>, String> {
        self.collect(now)?;
        self.publish(None);
        Ok(self.slots.iter().map(|s| (s.spec.name.to_string(), s.spec.scope.clone())).collect())
    }

    /// Runs jobs until `stop` turns true, then returns Ok at once, dropping the job in hand.
    /// a job's failure is recorded and is the job's own. An unresolved wake stops the service with an error.
    pub async fn run(mut self, mut stop: watch::Receiver<bool>, clock: &dyn Clock) -> Result<(), String> {
        let now = clock.now();
        for s in &mut self.slots {
            let Some(schedule) = s.spec.schedule else { continue };
            let (name, scope) = (s.spec.name, s.spec.scope.clone());
            let last = match self.db.run(move |c, _| state::read(c, name, scope.as_deref())).await {
                // A run left its data incomplete (an import stopped between two runs, its self-wake lost with the process):
                // its latest fire is not served, so the job is due at once.
                Ok(st) if st.incomplete_since.is_some() => None,
                Ok(st) => st.last_run_at.max(st.last_success_at),
                Err(e) => { log(&format!("[jobs] {name}: state unreadable ({e}); treated as never run")); None }
            };
            s.scheduled = Some(first_due(schedule, s.spec.jitter.draw(), last, now));
        }
        self.publish(None);
        loop {
            if *stop.borrow() { return Ok(()); }
            let now = clock.now();
            self.collect(now)?;
            if let Some(i) = self.pick(now) {
                self.publish(Some(i));
                let ran = self.run_slot(i, &mut stop, clock).await;
                self.publish(None);
                if !ran? { return Ok(()); }
                continue;
            }
            self.publish(None);
            let wait = self.slots.iter().filter_map(Slot::due).min().map_or(IDLE, |t| (t - now).to_std().unwrap_or_default().min(IDLE));
            let event = tokio::select! {
                _ = tokio::time::sleep(wait) => None,
                _ = self.wakers.0.notify.notified() => None,
                e = next_event(&mut self.events) => Some(e),
                _ = stop.wait_for(|stopped| *stopped) => return Ok(()),
            };
            match event {
                Some(Some(e)) => self.route(&e, clock.now()),
                Some(None) => self.events = None, // the engine is gone; the supervisor ends the process
                None => {}
            }
        }
    }

    /// The slot to run now: the oldest due first, ties by registration order. A slot due only because it was woken
    /// never runs ahead of a job whose scheduled fire is overdue past its staleness bound: the oldest of those runs first.
    fn pick(&self, now: DateTime<Utc>) -> Option<usize> {
        let oldest = |overdue_only: bool| self.slots.iter().enumerate()
            .filter(|(_, s)| !overdue_only || s.overdue(now))
            .filter_map(|(i, s)| s.due().filter(|t| *t <= now).map(|t| (t, i)))
            .min().map(|(_, i)| i);
        let i = oldest(false)?;
        if self.slots[i].woken_only(now) { oldest(true).or(Some(i)) } else { Some(i) }
    }

    /// Moves the wakes and the queued events into their slots, due from `now`.
    fn collect(&mut self, now: DateTime<Utc>) -> Result<(),String> {
        for (name, scope, wake, _) in self.wakers.take() {
            match self.slots.iter_mut().find(|s| s.spec.name == name && s.spec.scope == scope) {
                Some(s) => s.push(wake, now),
                None => {
                    let resolver=self.resolver.as_ref().ok_or("job resolver unavailable")?;
                    let job=resolver(&name,scope.as_deref())?;
                    let spec=job.spec();
                    if spec.name!=name || spec.scope!=scope {return Err("job resolver returned a different consumer".into())}
                    let scheduled=spec.schedule.map(|schedule|schedule.next_fire(now)+spec.jitter.draw());
                    let mut slot=Slot{job,spec,scheduled,retry_at:None,replay:vec![],pending:vec![],pending_since:None,transient:0,rate:0};
                    slot.push(wake,now);
                    self.slots.push(slot);
                },
            }
        }
        let (mut queued, mut closed) = (vec![], false);
        if let Some(rx) = &mut self.events {
            loop {
                match rx.try_recv() {
                    Ok(e) => queued.push(e),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => { closed = true; break; }
                }
            }
        }
        if closed { self.events = None; }
        for e in queued { self.route(&e, now); }
        Ok(())
    }

    /// Copies every slot into the wakers' listing; `running`: the slot in hand.
    fn publish(&self, running: Option<usize>) {
        let listed = self.slots.iter().enumerate().map(|(i, s)| Listed {
            name: s.spec.name, scope: s.spec.scope.clone(), schedule: s.spec.schedule, scheduled: s.scheduled, retry_at: s.retry_at,
            woken: s.pending_since.is_some(), running: running == Some(i), manual: s.job.manual(),
        }).collect::<Vec<_>>();
        let mut shown = self.wakers.0.listing.lock().unwrap_or_else(PoisonError::into_inner);
        // A watched slot that started, ended or was woken: told after the listing says so (and after the run's state is
        // recorded). Slots are only ever added, so a slot keeps its index; a new idle one changed nothing.
        let changed: Vec<usize> = if self.wakers.0.watch.get().is_none() { vec![] } else {
            listed.iter().enumerate().filter(|(i, l)| WATCHED.contains(&l.name)
                && shown.get(*i).map_or(l.running || l.woken, |b| (b.running, b.woken) != (l.running, l.woken))).map(|(i, _)| i).collect()
        };
        *shown = listed;
        let told: Vec<(&'static str, Option<String>)> = changed.into_iter().map(|i| (shown[i].name, shown[i].scope.clone())).collect();
        drop(shown);
        for (name, scope) in told { self.wakers.watched(name, scope.as_deref()); }
    }

    fn route(&mut self, e: &EngineEvent, now: DateTime<Utc>) {
        for s in self.slots.iter_mut().filter(|s| s.job.wants(e)) { s.push(Wake::Event(e.clone()), now); }
    }

    /// Runs slot `i` once, within its deadline, and records its outcome. False: a stop arrived mid-run (the run was
    /// dropped, nothing recorded).
    async fn run_slot(&mut self, i: usize, stop: &mut watch::Receiver<bool>, clock: &dyn Clock) -> Result<bool,String> {
        let now = clock.now();
        let s = &mut self.slots[i];
        let fired = s.scheduled.is_some_and(|t| t <= now);
        let mut wakes = std::mem::take(&mut s.replay);
        s.retry_at = None; // a wake before the retry's time runs the retry with it
        if fired { wakes.push(Wake::Schedule); }
        wakes.append(&mut s.pending);
        s.pending_since = None;
        let (name, scope, deadline) = (s.spec.name, s.spec.scope.clone(), s.spec.deadline);
        let claimed = self.wakers.start((name.to_string(), scope.clone()), &wakes);
        wakes.extend(claimed);
        let completion_owner = self.db.completion_owner(name, scope.as_deref()).await;
        let run=tokio::time::timeout(deadline,self.slots[i].job.run_attributed(Cx{db:self.db.clone(),clock,wakers:self.wakers.clone()},wakes.clone()));
        let outcome = tokio::select! {
            o = run => match o {
                Ok(outcome) => outcome,
                Err(_) => {
                    self.wakers.finish(); // the job is gone: a press may queue the next run while its leftovers drain
                    self.db.deadline_completion(completion_owner, name, scope.as_deref()).await;
                    // A ledger import cut at its deadline kept the pages it stored: the owner's tracker walks them, as a run that
                    // ended itself would have asked (`sync::jobs::LedgerSync`), after this run's record below.
                    if let (crate::sync::jobs::LEDGER_SYNC, Some(owner)) = (name, completion_owner) { self.wakers.wake(crate::tracker::jobs::TRACKER_LEDGER, Some(&owner.to_string()), None); }
                    crate::engine::model::Produced::new(Outcome::Failed(format!("dropped past its {deadline:?} deadline")),None)
                }
            },
            _ = stop.wait_for(|stopped| *stopped) => {
                self.wakers.finish();
                log(&format!("[jobs] {name} {scope:?}: stopped mid-run; a scheduled run is due again at the next start"));
                return Ok(false);
            }
        };
        self.wakers.finish();
        let version=outcome.origin().clone();
        let outcome=outcome.value;
        if let Some(ran) = &self.ran { ran(name, scope.as_deref()); }
        let end = clock.now();
        let s = &mut self.slots[i];
        if fired { s.scheduled = s.spec.schedule.map(|sch| sch.next_fire(end) + s.spec.jitter.draw()); }
        let (count, message) = match outcome {
            Outcome::Done | Outcome::NothingNew => {
                (s.transient, s.rate) = (0, 0);
                let what = if outcome == Outcome::Done { Record::Success } else { Record::Run };
                return self.record(name, scope, end, what, stop, version).await;
            }
            Outcome::Failed(m) => (None, m),
            Outcome::Transient(m) => { s.transient += 1; (Some(s.transient), m) }
            Outcome::RateLimited(m) => { s.rate += 1; (Some(s.rate), m) }
        };
        let line = match count.and_then(|n| s.spec.retry.wait(n)) {
            Some(wait) => {
                s.retry_at = Some(end + chrono::Duration::from_std(wait).expect("a short wait"));
                s.replay = wakes;
                format!("{message} (retrying in {} s)", wait.as_secs())
            }
            None => { (s.transient, s.rate) = (0, 0); message }
        };
        self.record(name, scope, end, Record::Error(line), stop, version).await
    }

    /// The runner's own state write, stop-aware: a stop that lands while it waits returns at once
    /// (false), and the record is skipped; the run is being dropped anyway, and a scheduled run is due again at the next
    /// start. (The abandoned write may still land within RECORD_BUSY if the lock frees: either way the record is true.)
    /// On the blocking pool, on a connection of its own, so never behind the job connection's mutex; it waits for SQLite's
    /// write lock at most RECORD_BUSY, then gives up (logged; the in-memory schedule still drives the next run).
    async fn record(&self, name: &'static str, scope: Option<String>, at: DateTime<Utc>, what: Record, stop: &mut watch::Receiver<bool>, version:Option<crate::engine::model::CredentialVersion>) -> Result<bool,String> {
        let retry_scope=scope.clone();
        // A bot whose tick waited for this key's ledger (engine::tick::unclaim) is due again: the engine re-sizes it now,
        // not at its next stale recheck. Only after the success is committed, so the tick finds the ledger fresh.
        let wakes_engine = name == crate::sync::jobs::LEDGER_SYNC && matches!(what, Record::Success);
        let balances_current = name == crate::sync::jobs::BALANCE_SYNC && matches!(what, Record::Success);
        let write = move |c: &Connection| {
            let tx=rusqlite::Transaction::new_unchecked(c,rusqlite::TransactionBehavior::Immediate).map_err(|_|"cannot begin scheduler state write".to_string())?;
            if version.is_none() && matches!(name,crate::sync::jobs::LEDGER_SYNC|crate::sync::jobs::BALANCE_SYNC|crate::sync::jobs::API_KEY_VALIDATOR) && matches!(what,Record::Success|Record::Run) {
                return Err(crate::engine::model::CREDENTIALS_CHANGED.to_string());
            }
            crate::engine::model::check_credential_record(&tx,&version).map_err(|e|match e{crate::engine::EngineError::CredentialsChanged=>crate::engine::model::CREDENTIALS_CHANGED.to_string(),_=>"cannot check scheduler credential origin".into()})?;
            match &what{
                Record::Success=>state::record_success(&tx,name,scope.as_deref(),at),
                Record::Run=>state::record_run(&tx,name,scope.as_deref(),at),
                Record::Error(m)=>state::record_error(&tx,name,scope.as_deref(),at,m),
            }?;
            tx.commit().map_err(|_|"cannot commit scheduler state write".to_string())?;
            if matches!(name,crate::sync::jobs::LEDGER_SYNC|crate::sync::jobs::BALANCE_SYNC|crate::sync::jobs::API_KEY_VALIDATOR) {
                log(&format!("[jobs] {name} {scope:?}: venue job result recorded"));
            } else { log(&format!("[jobs] {name} {scope:?}: {what:?}")); }
            Ok(())
        };
        let writing = async {
            match self.records.clone() {
                Some(path) => tokio::task::spawn_blocking(move || {
                    let c = Connection::open(&path).map_err(|e| e.to_string())?;
                    c.busy_timeout(RECORD_BUSY).map_err(|e| e.to_string())?;
                    write(&c)
                }).await.unwrap_or_else(|e| Err(format!("the blocking pool lost the write: {e}"))),
                None => self.db.run(move |c, _| write(c)).await,
            }
        };
        tokio::select! {
            written = writing => {
                if let Err(e) = written {
                    if e==crate::engine::model::CREDENTIALS_CHANGED{self.wakers.wake(name,retry_scope.as_deref(),None);}
                    else{return Err(format!("[jobs] {name}: the state write failed: {e}"));}
                } else {
                    if wakes_engine { self.wakers.wake_engine(); }
                    // D-LOW-FUNDS-STATUS: the key's balances are current now; the status bars that read them redraw.
                    if balances_current {
                        if let Some(key) = retry_scope.as_deref().and_then(|s| s.parse().ok()) { self.db.notifications.balances_changed(key); }
                    }
                }
                Ok(true)
            }
            _ = stop.wait_for(|stopped| *stopped) => {
                log(&format!("[jobs] {name}: stopped while recording; the record is skipped"));
                Ok(false)
            }
        }
    }
}

async fn next_event(rx: &mut Option<UnboundedReceiver<EngineEvent>>) -> Option<EngineEvent> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod claimed {
    use super::*;
    #[test]
    fn a_run_starting_takes_its_slots_claimed_wakes_and_leaves_the_others_queued() {
        let w = Wakers::default();
        let claim = w.snapshot().claim("ledger_sync", Some("1")).unwrap();
        assert!(w.wake_claimed(claim.clone()));
        w.wake("ledger_sync", Some("1"), Some(3));
        assert!(w.wake_claimed(w.snapshot().claim("balance_sync", Some("1")).unwrap()));
        // Pushed after the runner collected, before it started the run: folded into that run.
        assert_eq!(w.start(("ledger_sync".into(), Some("1".into())), &[]), vec![Wake::Manual(None)]);
        assert_eq!(w.pending(), [("ledger_sync".to_string(), Some("1".to_string())), ("balance_sync".to_string(), Some("1".to_string()))]);
        assert!(!w.holds(&claim));
        w.finish();
        assert!(w.snapshot().claim("ledger_sync", Some("1")).is_some());
    }

    /// Item 3: a run woken by engine events alone is open: a press while it runs, or after it began, is queued. Said wide
    /// before it reads anything, it takes those presses; said narrow, they run after it.
    #[test]
    fn an_open_run_takes_the_presses_only_when_it_reads_wide() {
        let slot = || ("ledger_sync".to_string(), Some("1".to_string()));
        let order = Wake::Event(EngineEvent::OrderRecorded { bot_id: 1, transaction_id: 1 });
        for narrow in [false, true] {
            let w = Wakers::default();
            let before = w.snapshot().claim("ledger_sync", Some("1")).unwrap();
            assert!(w.start(slot(), std::slice::from_ref(&order)).is_empty());
            assert!(w.holds(&before), "a run that began on an order since the press does not cover it yet");
            let during = w.snapshot().claim("ledger_sync", Some("1")).expect("a press while it is open may queue a run");
            assert!(w.wake_claimed(during));
            w.narrows("ledger_sync", Some("1"), narrow);
            w.narrows("balance_sync", Some("1"), false); // another slot's word changes nothing
            if narrow {
                assert_eq!(w.pending(), [slot()], "a narrow run leaves the press queued");
                assert!(w.holds(&before) && w.snapshot().claim("ledger_sync", Some("1")).is_some());
            } else {
                assert!(w.pending().is_empty(), "a wide run took the press");
                assert!(!w.holds(&before) && w.snapshot().claim("ledger_sync", Some("1")).is_none());
            }
            w.finish();
        }
        let w = Wakers::default();
        assert_eq!(w.start(slot(), &[order, Wake::Manual(None)]), vec![]);
        assert!(w.snapshot().claim("ledger_sync", Some("1")).is_none(), "a run any other wake joined covers a press");
    }

    /// A run woken by a Binance read's READ_DONE stores a read that began earlier: a press while it runs is queued, not covered.
    #[test]
    fn a_read_done_run_covers_no_press() {
        let slot = || ("ledger_sync".to_string(), Some("1".to_string()));
        let w = Wakers::default();
        let before = w.snapshot().claim("ledger_sync", Some("1")).unwrap();
        assert!(w.start(slot(), &[Wake::Manual(Some(crate::sync::jobs::READ_DONE))]).is_empty());
        assert!(w.holds(&before), "the press before it still holds");
        assert!(w.wake_claimed(w.snapshot().claim("ledger_sync", Some("1")).expect("a press while it stores may queue a run")));
        w.narrows("ledger_sync", Some("1"), true);
        assert_eq!(w.pending(), [slot()], "the press runs after the store");
        w.finish();
    }

    /// Item 3 (Codex r1 #2): a forwarded run keeps its orders as orders; anything else is a manual wake.
    #[test]
    fn a_forward_keeps_engine_events() {
        let w = Wakers::default();
        let order = Wake::Event(EngineEvent::OrderRecorded { bot_id: 1, transaction_id: 1 });
        w.forward("ledger_sync", Some("2"), std::slice::from_ref(&order));
        w.forward("ledger_sync", Some("2"), &[order, Wake::Schedule]);
        let q = w.queue();
        let wakes: Vec<&Wake> = q.pending.iter().map(|p| &p.2).collect();
        assert!(matches!(wakes.as_slice(), [Wake::Event(_), Wake::Manual(None)]), "{wakes:?}");
    }
}
