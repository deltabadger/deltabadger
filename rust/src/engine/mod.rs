//! The bot engine: DCA baskets of one or more assets (Kraken, Binance, Alpaca), decided exactly as 2.x decides them.
use chrono::{DateTime, Utc};

pub trait Clock {
    fn now(&self) -> DateTime<Utc>;
}

pub struct SystemClock;
impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> { Utc::now() }
}

pub struct FixedClock(pub DateTime<Utc>);
impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> { self.0 }
}

/// Advances by `step` on every read: stands in for time passing during awaited calls.
pub struct SteppingClock { now: std::cell::Cell<DateTime<Utc>>, step: chrono::Duration }
impl SteppingClock {
    pub fn new(start: DateTime<Utc>, step: chrono::Duration) -> Self { Self { now: std::cell::Cell::new(start), step } }
}
impl Clock for SteppingClock {
    fn now(&self) -> DateTime<Utc> { let t = self.now.get(); self.now.set(t + self.step); t }
}

/// One line to stdout, UTC-timestamped: `docker logs` is the engine's console. Under DELTABADGER_LOG_FILE, to that file (crate::logger).
pub fn log(line: &str) { crate::logger::out(&format!("{} {line}", Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ"))); }

#[derive(Debug)]
pub enum EngineError {
    /// The tick's captured run was stopped, restarted or claimed by another tick. No failure writes.
    RunFenced,
    /// A venue answer belongs to credentials replaced while its request ran.
    CredentialsChanged,
    Arithmetic(crate::codec::CodecError),
    Sqlite(rusqlite::Error),
    /// A stored value this build cannot read the way 2.x wrote it.
    Data(String),
    Ineligible(Vec<String>),
    /// What a start could not set aside (set_aside::apply), in C6's words: nothing was written.
    HardStop(String),
    /// Bots whose order the venue could not yet account for (handback refuses while any exist).
    Unresolved(Vec<i64>),
    /// A webhook call still valid until the time given (engine::signal::expires_at): the handback waits for it to expire.
    SignalCallsWaiting(DateTime<Utc>),
    /// A Merge or Split moved the order row to the bot given while a poll ran (polling::require_owner). Nothing was written; the
    /// poll obligation stays, under that bot.
    OwnerChanged(i64),
    /// A requested stop (SIGTERM/SIGINT): the tick in hand finished and nothing new started.
    Stopped,
    Lease(crate::lease::LeaseError),
    Store(crate::store::StoreError),
}
impl EngineError {
    /// What went wrong, in words fit for a log: the kind alone, never a venue's or a row's text.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::RunFenced => "run fenced", Self::CredentialsChanged => "credentials changed", Self::Arithmetic(_) => "arithmetic error",
            Self::Sqlite(_) => "database error", Self::Data(_) => "unreadable data", Self::Ineligible(_) => "ineligible",
            Self::HardStop(_) => "hard stop", Self::Unresolved(_) => "unresolved orders", Self::SignalCallsWaiting(_) => "signal calls waiting",
            Self::OwnerChanged(_) => "owner changed", Self::Stopped => "stopped", Self::Lease(_) => "lease error", Self::Store(_) => "store error",
        }
    }
}
impl From<rusqlite::Error> for EngineError { fn from(e: rusqlite::Error) -> Self { Self::Sqlite(e) } }
impl From<crate::lease::LeaseError> for EngineError { fn from(e: crate::lease::LeaseError) -> Self { Self::Lease(e) } }
impl From<crate::store::StoreError> for EngineError { fn from(e: crate::store::StoreError) -> Self { Self::Store(e) } }
pub mod schedule;
pub mod model;
pub mod eligibility;
pub mod events;
pub mod staleness;
pub mod amount;
pub mod basket;
pub mod placement;
pub mod provider;
pub mod polling;
pub mod venue_rules;
pub mod tick;
pub mod handover;
pub mod notice;
pub mod run;

pub mod clock;

pub mod splits;

pub mod index;

pub mod accounting;
pub mod amount_limit;
pub mod rebalance;
pub mod signal;
pub mod api_orders;
pub mod wash;

pub mod retired;
pub mod reversal;
pub mod reconcile;
pub mod conditions;
pub mod candles;

pub mod composition;
pub mod liquidation;
pub mod redeploy;
pub mod technical;

pub mod rules;
pub mod set_aside;
pub mod single_asset;
pub mod index_bot;
pub mod withdrawal;
pub mod v2_unrecorded;
