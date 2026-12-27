//! One tick of an eligible bot: Bot::ActionJob#perform around DcaMultiAsset#execute_action (with the
//! Fundable and LimitOrderable decorators), and the failure handling of ActionJob's rescues.
use crate::venue::Attributed;
use super::amount::{self, RowKind, Sizing};
use super::venue_rules::VenueRules;
use super::model::{self, Level};
use super::notice;
use super::{splits, index};
use super::clock::{self as market, Gate};
use super::placement::{self, Recovery, Sent};
use super::polling::{self, PollFailure};
use super::{basket, staleness, Clock, EngineError};
use chrono::{DateTime, Utc};
use crate::codec::format_time;
use crate::enums::BotStatus;
use crate::v2::{iso8601_ms, to_sentence, BigDec};
use crate::venue::{PriceSide, Venue, VenueError};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::time::Duration;

pub const MAX_ATTEMPTS: u32 = 4;
const BLOCKING_KINDS: [&str; 3] = ["invalid_key", "permission_denied", "restricted"];
/// The marker that makes the out-of-funds mail durable: transient_data.rust_funds_mail_pending, written with the stamp.
pub const FUNDS_MAIL_PENDING: &str = "rust_funds_mail_pending";

/// The out-of-funds budget stamp and the mail it owes, in ONE statement: both land or neither does. `touch`:
/// Bot::Fundable stamps through `update!` (updated_at moves), Bot::Failable through `update_column` (it does not).
fn stamp_funds_low(c: &model::FencedTransaction<'_>, bot: &model::Bot, now: chrono::DateTime<chrono::Utc>, touch: bool) -> Result<(), EngineError> {
    let marker = json!({ "quote_asset": bot.quote_asset_id(), "stamped_at": iso8601_ms(now) }).to_string();
    let updated_at = if touch { ", updated_at = ?1" } else { "" };
    c.execute(&format!("UPDATE bots SET last_end_of_funds_notification = ?1{updated_at}, \
                        transient_data = json_set(transient_data, '$.{FUNDS_MAIL_PENDING}', json(?3)) WHERE id = ?2"),
              params![format_time(now), bot.id, marker])?;
    Ok(())
}

/// ActiveJob's exception_executions, one counter per retry_on handler.
#[derive(Debug, Default, Clone, Copy)]
pub struct Attempts { pub transient: u32, pub rate: u32, pub open: u32 }

#[derive(Debug)]
pub enum TickOutcome {
    /// The market is closed (Bot::ActionJob's closed path): `waiting_for_market_open` and `market_closed` were written, nothing
    /// else. The bot stays due and `run` holds it until `until` (the clock's next_open).
    MarketClosed { until: DateTime<Utc>, producer: Option<model::CredentialVersion> },

    Skipped, Done { placed: bool }, RetryAfter(Duration), Rescheduled, Stopped, AwaitingReconciliation,
    /// The price rule paused the bot: `waiting`, checked at the end of the minute (conditions::check).
    Paused,
    /// A trigger committed its reversal and next checkpoint; the Fundable tail completed.
    Flipped,
    /// Reference data only a 2.x job refreshes is past its bound (staleness.rs): nothing was read from the venue, nothing
    /// written, and the bot stays due.
    Stale { source: &'static str, message: String },
}

/// `:polynomially_longer` with retry_jitter 0 (executions**4 + 2 s), or BotJob::RATE_LIMIT_WAIT (15 s × executions).
pub fn retry_wait(executions: u32, rate_limited: bool) -> Duration {
    Duration::from_secs(if rate_limited { 15 * executions as u64 } else { (executions as u64).pow(4) + 2 })
}

/// stop_message_key of the amount-limit stop (rust/locales/bot.en.yml: "The whole amount has been invested.").
pub const AMOUNT_SPENT: &str = "bot.settings.extra_amount_limit.amount_spent";

/// Bot::ActionJob#stop_for_blocking_failure: only a still-working bot is stopped.
pub fn stop(c: &Connection, bot_id: i64, stop_message_key: &str, now: DateTime<Utc>) -> Result<(), EngineError> {
    stop_owing_mail(c, bot_id, stop_message_key, None, now).map(|_| ())
}

/// `stop`, and in the same statement the marker of the mail 2.x sends with this stop (engine::notice): the mail is owed
/// only if this call is the one that stopped the bot. Returns whether it was (false: a stop, archive or delete got there first).
/// The stop (with its marker) and its activity-log row are one transaction on every path: the caller's when it has one,
/// else this call's own. A log row that cannot be written leaves the bot working and nothing owed, so a retry writes all three.
pub fn stop_owing_mail(c: &Connection, bot_id: i64, stop_message_key: &str, mail: Option<(&str, Value)>, now: DateTime<Utc>) -> Result<bool, EngineError> {
    stop_if(c, bot_id, Some(stop_message_key), mail, None, &format!("status IN ({})", model::working_list()), now)
}

/// `stop_owing_mail` for a bot a takeover sets aside (PLAN-B2 R3, r1.12): in the same statement `transient_data.<key>` =
/// `aside` (its reasons, kept until the bot's next start), and the `stopped` line carries `reason` beside its key.
pub fn stop_setting_aside(c: &Connection, bot_id: i64, stop_message_key: &str, mail: (&str, Value), aside: (&str, Value), reason: &str, now: DateTime<Utc>) -> Result<bool, EngineError> {
    stop_if(c, bot_id, Some(stop_message_key), Some(mail), Some((aside, reason)), &format!("status IN ({})", model::working_list()), now)
}

/// The one stop write: status, stopped_at, stop_message_key and the optional mail marker where `condition` holds, then its
/// `stopped` log, in one transaction. Returns whether it stopped the bot.
fn stop_if(c: &Connection, bot_id: i64, stop_message_key: Option<&str>, mail: Option<(&str, Value)>, aside: Option<((&str, Value), &str)>,
           condition: &str, now: DateTime<Utc>) -> Result<bool, EngineError> {
    if c.is_autocommit() {
        let tx = model::immediate_retry_busy(c)?;
        let stopped = stop_if(&tx, bot_id, stop_message_key, mail, aside, condition, now)?;
        tx.commit()?;
        return Ok(stopped);
    }
    let (path, marker) = match &mail { Some((key, marker)) => (format!("$.{key}"), marker.to_string()), None => ("$".into(), String::new()) };
    let (aside_path, aside_value) = match &aside { Some(((key, value), _)) => (format!("$.{key}"), value.to_string()), None => ("$".into(), String::new()) };
    model::locked(c, |c| {
        // STOP invalidates even a same-timestamp run; preserve every unrelated transient key.
        let n = c.execute(&format!("UPDATE bots SET status = ?1, stopped_at = ?2, stop_message_key = ?3, updated_at = ?2, \
                                    transient_data = json_set(CASE WHEN ?7 = '$' THEN (CASE WHEN ?5 = '$' THEN transient_data ELSE json_set(transient_data, ?5, json(?6)) END) \
                                    ELSE json_set(CASE WHEN ?5 = '$' THEN transient_data ELSE json_set(transient_data, ?5, json(?6)) END, ?7, json(?8)) END, \
                                    '$.run_generation', coalesce(json_extract(transient_data, '$.run_generation'),0)+1) \
                                    WHERE id = ?4 AND {condition}"),
                  params![BotStatus::Stopped as i64, format_time(now), stop_message_key, bot_id, path, marker, aside_path, aside_value])?;
        if n == 0 { return Ok(false); }
        let details = match &aside { Some((_, reason)) => json!({ "stop_message_key": stop_message_key, "reason": reason }), None => json!({ "stop_message_key": stop_message_key }) };
        model::log_activity(c, bot_id, "stopped", Level::Info, details, now)?;
        Ok(true)
    })
}

/// The stop Bot::QuoteAmountLimitable#handle_quote_amount_limit_update enqueues (Bot::StopJob → Bot::Lifecycle#stop):
/// every status but archived and deleted, so a stopped bot is stopped again (a new stopped_at and a
/// `stopped` log). It owes no mail itself: 2.x mails stopped_by_amount_limit from the fill callback, whatever the stop then
/// does, so the marker (notice::LIMIT) is written where the stop is counted (polling::apply_committed).
/// The base cap's (Bot::BaseAmountLimitable#handle_base_amount_limit_update) is the same stop with `amount_sold`.
pub fn stop_for_amount_limit(c: &Connection, bot_id: i64, cap: super::amount_limit::Cap, now: DateTime<Utc>) -> Result<(), EngineError> {
    stop_if(c, bot_id, Some(cap.stop_message_key()), None, None, &format!("status NOT IN ({}, {})", BotStatus::Deleted as i64, BotStatus::Archived as i64), now).map(|_| ())
}

/// A Bot::StopJob 2.x left queued (PLAN-B2 r1.3): the same stop, now, with the key the job carries (none: 2.x's `stop`
/// without one). In the caller's transaction.
pub fn stop_for_v2_job(c: &Connection, bot_id: i64, stop_message_key: Option<&str>, now: DateTime<Utc>) -> Result<bool, EngineError> {
    stop_if(c, bot_id, stop_message_key, None, None, &format!("status NOT IN ({}, {})", BotStatus::Deleted as i64, BotStatus::Archived as i64), now)
}

/// The amount-limit stops a sweep counted (polling::apply_committed), one per qualifying fill callback, as 2.x runs one
/// Bot::StopJob per callback: Bot::Lifecycle#stop writes a `stopped` log every time it succeeds, a stopped bot included
///. Each stop consumes one count in its own transaction, so a crash replays exactly the rest: at the end
/// of the tick that swept, at the next start (run::step), or at the handback.
/// A count that no longer applies (Bot::pending_amount_limit_stops) is discarded and logged, never run.
pub fn run_pending_amount_limit_stops(c: &Connection, bot_id: i64, now: DateTime<Utc>) -> Result<(), EngineError> {
    drain_amount_limit_stops(c, bot_id, now, None)
}

fn drain_amount_limit_stops(c: &Connection, bot_id: i64, now: DateTime<Utc>, owner: Option<&model::Bot>) -> Result<(), EngineError> {
    let mut stopped_here = false;
    let mut expected_run = owner.map(model::Bot::run_identity).transpose()?;
    loop {
        let tx = model::immediate(c)?;
        if let Some(expected_run) = &expected_run {
            let current = model::load_bot(&tx, bot_id)?;
            if &current.run_identity()? != expected_run
                || (!stopped_here && !crate::enums::BOT_WORKING.contains(&current.status)) { return Ok(()); }
        }
        let pending = model::load_bot(&tx, bot_id)?;
        let Some((n, current)) = pending.pending_amount_limit_stops()? else { return Ok(()) };
        let remove = "UPDATE bots SET transient_data = json_remove(transient_data, '$.rust_amount_limit_stops_pending') WHERE id = ?1";
        if !current || n <= 0 {
            // Counted before the bot was started (afresh or continued) or its limit changed: 2.x's Bot::StopJob ran before either.
            tx.execute(remove, [bot_id])?;
            tx.commit()?;
            if !current { super::log(&format!("[engine] bot {bot_id}: {n} amount-limit stop(s) counted before a start or a limit change; discarded")); }
            return Ok(());
        }
        stop_for_amount_limit(&tx, bot_id, pending.pending_amount_limit_cap(), now)?;
        stopped_here = true;
        // Our own STOP advances the generation. Continue only from that identity, so a
        // concurrent restart still fences the remaining callbacks between transactions.
        if expected_run.is_some() { expected_run = Some(model::load_bot(&tx, bot_id)?.run_identity()?); }
        if n == 1 {
            tx.execute(remove, [bot_id])?;
        } else {
            tx.execute("UPDATE bots SET transient_data = json_set(transient_data, '$.rust_amount_limit_stops_pending.count', ?1) WHERE id = ?2", params![n - 1, bot_id])?;
        }
        tx.commit()?;
    }
}

enum Fail {
    Preflight(String),
    CredentialsChanged,
    Transient(String),
    RateLimited(String),
    General { message: String, errors: Vec<String>, failed_row: bool },
    PlacementSafe(String),
    Ambiguous(String),
    /// A transport failure after a committed order or flip: wait for the next checkpoint instead of replaying it.
    TransientAfterAction,
    /// D-KUCOIN-HF-RETENTION: (transaction, why) an HF row this bot cannot tell holds its spending; nothing is written.
    Unreconciled(i64, String),
}

type PriceKey = (i64, i64, PriceSide);

/// Exchange#get_{ask,last}_price's cache entry: kept
/// 5 s from when it was written, keyed by exchange, ticker and side; only a usable (non-zero) price is stored. It lives
/// in the engine (and across a parity scenario's retries), never in a venue instance, so it survives venue recreation.
type CachedPrice = (chrono::DateTime<chrono::Utc>, model::Produced<BigDec>);
/// Each entry beside the identity of the ticker it was asked for (`ticker_identity`).
#[derive(Default)]
pub struct PriceCache(std::cell::RefCell<std::collections::HashMap<PriceKey, (CachedPrice, String)>>, ConditionCaches);
type ConditionCaches = std::cell::RefCell<Vec<(Option<model::CredentialVersion>, std::rc::Rc<super::technical::Cache>)>>;

/// What a price request is asked under (Codex 2b r2): the venue symbol and codes, the assets and the crypto/stock route. A
/// ticker row corrected since an entry was read never answers from the old symbol's quote.
fn ticker_identity(t: &model::Ticker) -> String {
    format!("{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}", t.ticker, t.base_code, t.quote_code, t.base_asset_id, t.quote_asset_id, t.crypto)
}

impl PriceCache {
    pub fn technical(&self, origin: &Option<model::CredentialVersion>) -> std::rc::Rc<super::technical::Cache> {
        let mut caches = self.1.borrow_mut();
        if let Some((_, cache)) = caches.iter().find(|(v, _)| v == origin) { return cache.clone(); }
        let cache = std::rc::Rc::new(super::technical::Cache::default());
        caches.push((origin.clone(), cache.clone()));
        cache
    }

    /// The fresh price cached for `key`, asked for this `ticker` as it now reads.
    pub fn get_for(&self, key: PriceKey, ticker: &model::Ticker, now: chrono::DateTime<chrono::Utc>, version: &Option<model::CredentialVersion>) -> Option<BigDec> {
        let identity = ticker_identity(ticker);
        let mut entries=self.0.borrow_mut();
        let stale=entries.get(&key).is_some_and(|((at,price),asked)|
            now>=*at+chrono::Duration::seconds(5) || !price.current_for(version).is_fresh() || *asked != identity);
        if stale { entries.remove(&key); }
        entries.get(&key).map(|((_,price),_)|price.value.clone())
    }
    pub fn put_result(&self, key: PriceKey, ticker: &model::Ticker, now: DateTime<Utc>, price: model::Produced<BigDec>) {
        self.0.borrow_mut().insert(key, ((now, price), ticker_identity(ticker)));
    }

    /// Whether anything fresh is cached for `key`, whatever ticker it was asked for (tests).
    #[doc(hidden)]
    pub fn get(&self, key: PriceKey, now: chrono::DateTime<chrono::Utc>, version: &Option<model::CredentialVersion>) -> Option<BigDec> {
        let entries=self.0.borrow();
        entries.get(&key).filter(|((at,price),_)| now<*at+chrono::Duration::seconds(5) && price.current_for(version).is_fresh()).map(|((_,price),_)|price.value.clone())
    }
}

/// What a tick borrows from the engine that runs it.
pub struct TickContext<'a> {
    pub credential_version: Option<model::CredentialVersion>,
    pub prices: &'a PriceCache,
    pub below_minimum: &'a dyn Fn(i64, Vec<i64>),
    /// The tick moved the bot to `executing`; called once that write has committed.
    pub claimed: &'a dyn Fn(i64),
    /// When this process started: Alpaca absence is trusted only a full margin (20 min) after it (placement::recover_since).
    pub process_start: chrono::DateTime<chrono::Utc>,
    /// A stop was requested (the engine's Shutdown); checked between recovery and execution.
    pub stopping: &'a dyn Fn() -> bool,
}

fn record_failure(c: &model::FencedTransaction<'_>, bot_id: i64, kind: Option<&str>) -> Result<(), EngineError> {
    model::record_failure_origin(c,bot_id)?;
    model::merge_transient_compact(c, bot_id, &[("last_failure_kind", kind.map_or(Value::Null,Value::from))])
}

/// Which of Bot::ActionJob's failing exits is recording the failure: it decides the mail.
#[derive(Clone, Copy, PartialEq)]
enum Exit {
    /// `rescue StandardError`, not blocking: notify_recoverable (end_of_funds for a buy refused for funds, else notify_about_error).
    Recoverable,
    /// `rescue StandardError`, the second blocking failure in a row: always notifies; the mail is stopped_by_error, owed by the stop itself.
    Blocking,
    /// EXHAUSTION_HANDLER after a rate limit: notify_about_error whatever the kind.
    Exhausted,
}

/// Bot::Failable#notify_about_failure? and #record_failure!(kind, notified:), with the marker of the mail 2.x then sends
/// (engine::notice), written with the budget it spends.
/// - A buy refused for funds shares Bot::Fundable's budget: one mail a day per user and quote asset, stamped on
///   bots.last_end_of_funds_notification with update_column (updated_at does not move). The engine only buys.
/// - Every other kind has its own day in transient_data.failure_notifications[kind] (`unknown` for no kind): an ISO 8601
///   time without fraction, never cleared by a success.
fn record_notified_failure(c: &model::FencedTransaction<'_>, bot_id: i64, kind: Option<&str>, error: &str, exit: Exit, clock: &dyn Clock) -> Result<(), EngineError> {
    let now = clock.now();
    let bot = model::load_bot(c, bot_id)?;
    // Bot::Failable#shares_end_of_funds_budget?: never while selling, whose "insufficient" is base, not quote: the error
    // mail on the kind's own budget (Bot::ActionJob#notify_recoverable).
    let shared = kind == Some("insufficient_funds") && !bot.selling();
    let key = kind.unwrap_or("unknown");
    let budget = bot.transient.get("failure_notifications").and_then(Value::as_object).cloned().unwrap_or_default();
    let notify = exit == Exit::Blocking || if shared {
        !notified_in_last_day(c, &bot, clock)?
    } else {
        // `notified_at.blank? || Time.zone.parse(notified_at) < 1.day.ago`. A value this cannot read counts as open:
        // one mail too many, never one too few.
        match budget.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
            Some(at) => crate::codec::parse_time(at).map_err(|_|EngineError::Data("unreadable stored timestamp".into()))? < now - chrono::Duration::days(1),
            None => true,
        }
    };
    let mut values = vec![("last_failure_kind", kind.map_or(Value::Null,Value::from))];
    if notify && shared && exit == Exit::Recoverable {
        stamp_funds_low(c, &bot, now, false)?;
    } else if notify && shared {
        c.execute("UPDATE bots SET last_end_of_funds_notification = ?1 WHERE id = ?2", params![format_time(now), bot_id])?;
    } else if notify {
        let mut budget = budget;
        budget.insert(key.to_string(), json!(now.format("%Y-%m-%dT%H:%M:%SZ").to_string()));
        values.push(("failure_notifications", Value::Object(budget)));
    }
    if notify && (exit == Exit::Exhausted || (exit == Exit::Recoverable && !shared)) {
        values.push((notice::ERROR, notice::error_marker(bot.transient.get(notice::ERROR), key, error, now)));
    }
    model::record_failure_origin(c,bot_id)?;
    model::merge_transient_compact(c, bot_id, &values)
}

pub async fn tick<V: Venue>(c: &Connection, venue: &V, bot_id: i64, clock: &dyn Clock, attempts: &mut Attempts) -> Result<TickOutcome, EngineError> {
    let mut bot = model::load_bot(c, bot_id)?;
    let prices = PriceCache::default();
    let cx = TickContext { credential_version: model::credential_version(c, &bot)?, prices: &prices, process_start: chrono::DateTime::<chrono::Utc>::MIN_UTC, stopping: &|| false, below_minimum: &|_, _| {}, claimed: &|_| {} };
    tick_recovering_for_run(c, venue, &mut bot, clock, attempts, &mut None, &cx).await
}

/// `tick`, also reporting the transaction a persisted intent was settled into this tick (its row carries the intent's
/// earlier `created_at`, so the caller cannot find it by time and must queue its follow-up poll itself).
pub async fn tick_recovering<V: Venue>(c: &Connection, venue: &V, bot_id: i64, clock: &dyn Clock, attempts: &mut Attempts, recovered: &mut Option<i64>, cx: &TickContext<'_>) -> Result<TickOutcome, EngineError> {
    let mut bot = model::load_bot(c, bot_id)?;
    tick_recovering_for_run(c, venue, &mut bot, clock, attempts, recovered, cx).await
}

/// The engine passes the snapshot it selected BEFORE constructing the venue or doing other work.
/// Only our own timestamp/counter write advances this snapshot; it never adopts a restarted row.
#[allow(clippy::too_many_arguments)]
pub async fn tick_recovering_for_run<V: Venue>(c: &Connection, venue: &V, bot: &mut model::Bot, clock: &dyn Clock, attempts: &mut Attempts, recovered: &mut Option<i64>, cx: &TickContext<'_>) -> Result<TickOutcome, EngineError> {
    let bot_id = bot.id;
    bot.validate_times()?;
    crate::figures::fill::validate_row_times(c,bot_id).map_err(|e|EngineError::Data(format!("{e:?}")))?;
    let handle=crate::venue::Handle::new(venue,cx.credential_version.clone());
    let venue=&handle;
    drain_amount_limit_stops(c, bot_id, clock.now(), Some(bot))?;
    let outcome = match tick_inner(c, venue, bot, clock, attempts, recovered, cx).await {
        Err(EngineError::CredentialsChanged) => retry_credentials(c, bot, clock.now(), attempts),
        other => other,
    };
    let outcome = match outcome {
        Err(EngineError::RunFenced) => { *attempts = Attempts::default(); return Ok(TickOutcome::Skipped); }
        other => other,
    };
    if let Err(EngineError::Lease(_) | EngineError::Store(_)) = outcome { return outcome; }
    let drain = drain_amount_limit_stops(c, bot_id, clock.now(), Some(bot));
    finish_run(bot_id, outcome, drain)
}

/// The Bot::StopJobs a tick's sweep enqueued run after the run, whatever its outcome (polling::apply_committed counted
/// them), unless the engine itself can no longer write. When the tick and the stops both fail, both errors are reported:
/// an error that ends the engine wins, and the other is logged.
pub fn end_of_tick(c: &Connection, bot_id: i64, now: DateTime<Utc>, outcome: Result<TickOutcome, EngineError>) -> Result<TickOutcome, EngineError> {
    end_of_run(c, bot_id, now, outcome)
}

/// Drain swept stops after a tick or command, preserving the run's error unless the drain ends the engine.
pub(crate) fn end_of_run<T>(c: &Connection, bot_id: i64, now: DateTime<Utc>, outcome: Result<T, EngineError>) -> Result<T, EngineError> {
    if let Err(EngineError::Lease(_) | EngineError::Store(_)) = outcome { return outcome; }
    finish_run(bot_id, outcome, run_pending_amount_limit_stops(c, bot_id, now))
}

fn finish_run<T>(bot_id: i64, outcome: Result<T, EngineError>, drain: Result<(), EngineError>) -> Result<T, EngineError> {
    match (outcome, drain) {
        (outcome, Ok(())) => outcome,
        (Ok(_), Err(drain)) => Err(drain),
        (Err(run), Err(drain @ (EngineError::Lease(_) | EngineError::Store(_)))) => {
            super::log(&format!("[engine] bot {bot_id}: the run failed: {run:?}"));
            Err(drain)
        }
        (Err(run), Err(drain)) => {
            super::log(&format!("[engine] bot {bot_id}: the amount-limit stops after a failed run also failed: {drain:?}"));
            Err(run)
        }
    }
}

async fn tick_inner<V: Venue + Attributed>(c: &Connection, venue: &V, bot: &mut model::Bot, clock: &dyn Clock, attempts: &mut Attempts, recovered: &mut Option<i64>, cx: &TickContext<'_>) -> Result<TickOutcome, EngineError> {
    let bot_id = bot.id;
    model::require_run(c, bot)?;
    // Bot::ActionJob: a key IBKR has not activated yet never reaches the venue. Nothing is written or logged; the bot waits
    // as for stale reference data, and ticks once the activation job has marked the key correct (D-IBKR-ACTIVATION: the
    // checkpoint missed meanwhile runs then, where 2.x reschedules to the next one).
    if model::key_pending(c, bot)? { return Ok(TickOutcome::Stale { source: "api_key_pending_activation", message: "waiting for IBKR activation".into() }); }
    // #710 7a: a key whose identity read names another account reaches no venue for this account; the bot waits.
    if model::key_fenced(c, bot)? { return Ok(TickOutcome::Stale { source: "api_key_contradicted", message: "waiting for a key that reads this account".into() }); }
    // An intent is settled whatever the status: a bot stopped after an ambiguous send still owns that order.
    let checkpoint_after_recovery = placement::pending_requires_checkpoint(bot)?;
    let settled = match placement::recover_since(c, venue, bot, clock, cx.process_start).await? {
        Recovery::Pending => {
            if let Some(kind) = bot.rust_placement().and_then(|v| v["transaction_type"].as_str().and_then(super::amount::TxKind::parse)) {
                placement::halt_unknown(c, bot_id, kind, venue.rules(), clock.now())?;
            }
            return Ok(TickOutcome::AwaitingReconciliation);
        },
        Recovery::Recorded(tx) => { *recovered = Some(tx); true }
        Recovery::NotPlaced => true,
        Recovery::NoIntent => false,
    };
    // A stop requested while the venue answered the lookup: the intent is settled; nothing new starts.
    if (cx.stopping)() { return Ok(TickOutcome::Skipped); }
    model::require_run(c, bot)?;
    if !matches!(bot.status, BotStatus::Scheduled | BotStatus::Retrying) { return Ok(TickOutcome::Skipped); }
    // The settled intent was a failed run's order, and Bot::ActionJob runs the next order of a failed run at
    // next_interval_checkpoint_at. So the tick ends here, for Placed and NotPlaced alike,
    // one asset or a basket's leg k: what was not bought is owed again at the next checkpoint, as in 2.x.
    if settled {
        *attempts = Attempts::default();
        return Ok(if checkpoint_after_recovery { TickOutcome::Rescheduled } else { TickOutcome::Skipped });
    }
    // A reversal's cancel not recorded yet (run::run_reversals failed this pass): the run is not claimed, so the bot stays due
    // and trades on the engine's next pass once the cancels are recorded, on schedule as 2.x would.
    if super::reversal::barred(bot) {
        super::log(&format!("[engine] bot {bot_id}: waits for a reversal's cancels to be recorded; ticks on the next pass"));
        return Ok(TickOutcome::Skipped);
    }
    // Decide nothing from reference data past its bound.
    if let Some(s) = staleness::stale(c, bot, clock.now())? { return Ok(TickOutcome::Stale { source: s.source, message: s.message }); }

    // Bot::ActionJob#perform asks the market before it writes anything: on a venue with market hours,
    // for a bot that is not all crypto (Exchanges::Alpaca#market_open?). The clock fails closed (clock.rs).
    if venue.rules().market_hours && !model::all_crypto(c, bot)? {
        let clock_result=venue.clock_result().await;
        let clock_origin=clock_result.origin().clone();
        match market::gate(clock_result.value, &model::exchange_name(c, bot)?, clock.now()) {
            Gate::Open => {}
            Gate::Closed { next_open, details } => { *attempts = Attempts::default(); return model::run_credential_write(c, bot, &clock_origin, |tx| park(tx, bot, next_open, details, clock.now())); }
            Gate::Retry(m) => return handle_failure(c, bot, Fail::Transient(m), clock, attempts, venue.rules(), &cx.credential_version),
            Gate::InvalidKey(m) => {
                let fail = Fail::General { errors: vec![m.clone()], message: m, failed_row: false };
                return handle_failure(c, bot, fail, clock, attempts, venue.rules(), &cx.credential_version);
            }
        }
    }

    let now = clock.now();
    let next_tick = bot.tick_generation().checked_add(1).ok_or_else(||EngineError::Data("tick generation overflow".into()))?;
    // What the claim replaces, so a tick that must wait for a ledger refresh can hand the checkpoint back (unclaim).
    let claimed_over = model::run_credential_write(c, bot, &cx.credential_version, |tx| {
        let prior = model::load_bot(tx, bot_id)?;
        if bot.transient.get("waiting_for_market_open").is_some_and(|v| !v.is_null() && *v != Value::Bool(false)) {
            model::merge_transient_compact(tx, bot_id, &[("waiting_for_market_open", Value::Null)])?;
        }
        let writes = vec![("last_action_job_at", json!(iso8601_ms(now))), ("tick_generation", json!(next_tick))];
        placement::remove_wait(tx, Some(bot_id))?;
        model::update_transient(tx, bot_id, &writes, now)?;
        Ok(Claimed { status: prior.status, last_action_job_at: prior.transient.get("last_action_job_at").cloned(), defer: prior.transient.get("rust_defer_until").cloned() })
    })?;
    bot.transient["last_action_job_at"] = json!(iso8601_ms(now));
    bot.transient["tick_generation"] = json!(next_tick);

    // Anything that goes wrong inside execute_action fails this bot's tick the way a StandardError does in
    // 2.x (retrying, execution_failed, next checkpoint) — it never leaves the bot `executing`.
    let selling_before = bot.selling();
    let executed = match execute(c, venue, bot, clock, cx).await {
        Ok(r) => r,
        Err(e @ (EngineError::Lease(_) | EngineError::Store(_) | EngineError::CredentialsChanged | EngineError::RunFenced)) => return Err(e),
        Err(e) => Err(Fail::General { message: format!("{e:?}"), errors: vec![], failed_row: false }),
    };
    let outcome = match executed {
        Ok(Ran { fenced: true, .. }) => { *attempts = Attempts::default(); TickOutcome::Skipped }
        Ok(Ran { ledger_stale: Some(stale), .. }) => unclaim(c, bot, claimed_over, *stale, clock.now(), &cx.credential_version)?,
        // `break_reschedule`: a clean run (clear_failure_state!, disable_starting_time!) that logs reschedule_disabled and
        // leaves a pause waiting for its check or a flip on its own checkpoint.
        Ok(Ran { paused: true, .. } | Ran { flipped: true, .. }) => {
            let flipped = matches!(executed, Ok(Ran { flipped: true, .. }));
            if bot.status == BotStatus::Stopped { return Ok(TickOutcome::Stopped); }
            *attempts = Attempts::default();
            model::run_credential_write(c, bot, &cx.credential_version, |tx| {
                if model::load_bot(tx, bot_id)?.last_failure_kind().is_some() { record_failure(tx, bot_id, None)?; }
                amount::disable_starting_time(tx, bot_id, clock.now())?;
                model::log_activity(tx, bot_id, "reschedule_disabled", Level::Info, json!({}), clock.now())?;
                Ok(if flipped { TickOutcome::Flipped } else { TickOutcome::Paused })
            })?
        }
        Ok(Ran { placed, .. }) => {
            *attempts = Attempts::default();
            // clear_failure_state!, then back to scheduled unless stopped meanwhile.
            model::run_credential_write(c, bot, &cx.credential_version, |tx| {
                if model::load_bot(tx, bot_id)?.last_failure_kind().is_some() { record_failure(tx, bot_id, None)?; }
                // The starting time only places the first run; it turns off before the transition, as in 2.x's Bot::ActionJob.
                amount::disable_starting_time(tx, bot_id, clock.now())?;
                Ok(if model::transition_working(tx, bot_id, BotStatus::Scheduled, clock.now())? { TickOutcome::Done { placed } } else { TickOutcome::Skipped })
            })?
        }
        Err(fail) => {
            if bot.selling() != selling_before {
                // The committed flip already owns a local deferral. Record Fundable's failure without replacing it.
                model::run_credential_write(c, bot, &cx.credential_version, |tx|
                    handle_failure_inner(tx, bot_id, fail, clock, attempts, venue.rules()))?
            } else {
                handle_failure(c, bot, fail, clock, attempts, venue.rules(), &cx.credential_version)?
            }
        }
    };
    Ok(outcome)
}

/// DcaMultiAsset#execute_action with the sweep in front and Fundable behind. Ok(placed) = success.
async fn execute<V: Venue + Attributed>(c: &Connection, venue: &V, bot: &mut model::Bot, clock: &dyn Clock, cx: &TickContext<'_>) -> Result<Result<Ran, Fail>, EngineError> {
    let bot_id = bot.id;
    model::require_run(c, bot)?;
    let prepared = super::placement::prepare(c, venue).await?;
    if let Err(e) = prepared { return Ok(Err(Fail::Preflight(e.message()))); }
    // Bot::Rebalanceable's first stand-down: a swap in flight owes its buy the proceeds of its sell, so the DCA leg places
    // nothing, reads nothing and sweeps nothing. Success: the contribution is carried by the interval
    // count.
    if super::rebalance::is_pending(&bot.transient) {
        let now = clock.now();
        model::run_write(c, bot, |tx| model::log_activity(tx, bot_id, "dca_skipped_rebalance_pending", Level::Info, json!({}), now))?;
        return Ok(Ok(Ran { placed: false, fenced: false, ledger_stale: None, paused: false, flipped: false }));
    }
    for kind in [super::amount::TxKind::Liquidation, super::amount::TxKind::Redeploy] {
        super::composition::promote_orphan(c, bot_id, kind, clock.now())?;
        let (blocked, event) = match kind {
            super::amount::TxKind::Liquidation => (super::composition::liquidation_in_flight(c, bot, clock.now())?, "dca_skipped_liquidation_pending"),
            super::amount::TxKind::Redeploy => (super::composition::redeploy_in_flight(c, bot)?, "dca_skipped_redeploy_pending"),
            super::amount::TxKind::Regular | super::amount::TxKind::Rebalance => unreachable!(),
        };
        if blocked {
            model::run_write(c, bot, |tx| model::log_activity(tx, bot_id, event, Level::Info, json!({}), clock.now()))?;
            return Ok(Ok(Ran { placed: false, fenced: false, ledger_stale: None, paused: false, flipped: false }));
        }
    }
    // Bot::Rebalanceable's stand-down, the outermost decorator of execute_action: a restatement the
    // market has not priced yet, or a split the bot cannot size. No sweep, no order, no balance read; success, so the bot goes
    // back to scheduled, and the contribution is carried by the interval count.
    if splits::untrusted(c, bot, clock.now())? {
        let now = clock.now();
        model::run_write(c, bot, |tx| model::log_activity(tx, bot_id, "dca_skipped_restatement", Level::Info, json!({}), now))?;
        return Ok(Ok(Ran { placed: false, fenced: false, ledger_stale: None, paused: false, flipped: false }));
    }
    // Bot::PriceLimitable's decorator, inside Fundable and outside LimitOrderable's sweep: a paused
    // bot sweeps nothing. Met for the first time, the tick sizes from the row the stamp left.
    let mut after = None;
    loop {
        match condition_gate(c, venue, bot, clock, cx, after).await? {
            Gated::Pass(stamped) => { if let Some(stamped) = stamped { *bot = *stamped; } break; }
            Gated::Flip(kind, stamped) => {
                let flipped = model::run_credential_write(c, &stamped, &cx.credential_version, |tx| {
                    let flipped = crate::web::bot::write::flip_in(tx, &stamped, clock.now(), crate::web::bot::write::Target::Toggle)
                        .map_err(|e| match e { crate::web::WebError::Engine(e) => e, other => EngineError::Data(format!("{other:?}")) })?;
                    // The same post-write eligibility check as a manual reversal, under the flip's write lock.
                    // Err rolls back every effect, including carry, cancellations, the anchor and the deferral.
                    let reasons = super::eligibility::bot_reasons(tx, &flipped)?;
                    if !reasons.is_empty() { return Err(EngineError::Ineligible(reasons)); }
                    model::merge_transient_compact(tx, bot_id, &[("rust_flip_refusal", Value::Null)])?;
                    model::load_bot(tx, bot_id)
                });
                match flipped {
                    Ok(flipped) => *bot = flipped,
                    Err(EngineError::Ineligible(reasons)) => {
                        let reason = reasons.join(", ");
                        let first = model::run_credential_write(c, &stamped, &cx.credential_version, |tx| {
                            let current = model::load_bot(tx, bot_id)?;
                            if current.transient["rust_flip_refusal"] == reason { return Ok(false); }
                            model::merge_transient_compact(tx, bot_id, &[("rust_flip_refusal", json!(reason))])?;
                            Ok(true)
                        })?;
                        if first { super::log(&format!("[engine] bot {bot_id}: {reason}")); }
                        *bot = *stamped;
                        after = Some(kind);
                        continue;
                    }
                    Err(e) => return Err(e),
                }
                let ran = Ran { placed: false, fenced: false, ledger_stale: None, paused: false, flipped: true };
                if bot.status == BotStatus::Stopped { return Ok(Ok(ran)); }
                // The flip is already committed: a transient Fundable failure waits for its saved checkpoint.
                return Ok(fundable(c, venue, bot, clock, true).await?.map(|()| ran));
            }
            Gated::Fail(f) => return Ok(Err(f)),
            Gated::Pause(kind) => {
                // transition_working!(:waiting), limit_paused, the check at the end of the minute; Fundable still runs.
                let now = clock.now();
                model::run_write(c, bot, |tx| {
                    model::transition_working(tx, bot_id, BotStatus::Waiting, now)?;
                    model::log_activity(tx, bot_id, "limit_paused", Level::Info, json!({ "limit_type": kind.limit_type() }), now)
                })?;
                return Ok(fundable(c, venue, bot, clock, false).await?.map(|()| Ran { placed: false, fenced: false, ledger_stale: None, paused: true, flipped: false }));
            }
        }
    }

    if let Err(f) = polling::sweep(c, venue, bot, clock.now()).await {
        return Ok(Err(match f {
            PollFailure::CredentialsChanged => Fail::CredentialsChanged,
            PollFailure::RateLimited(m) => Fail::RateLimited(m),
            PollFailure::Transient(m) => Fail::Transient(m),
            PollFailure::General(m) => Fail::General { errors: vec![m.clone()], message: m, failed_row: false },
            PollFailure::AwaitingReconciliation(tx_id, why) => Fail::Unreconciled(tx_id, why),
            // A Merge or Split rewrote this bot's rows mid-sweep: its run is over, with no failure written.
            PollFailure::OwnerChanged(_) => return Err(EngineError::RunFenced),
        }));
    }
    model::require_run(c, bot)?;
    let reconciled = splits::snapshot(c, bot, clock.now())?;
    if let Some(reason) = splits::refusal(c, venue, bot, clock.now()).await? {
        model::run_credential_write(c, bot, &cx.credential_version, |tx| {
            model::merge_transient_compact(tx, bot_id, &[("rust_split_hold", json!({"reason":reason,"at":iso8601_ms(clock.now())}))])?;
            model::log_activity(tx, bot_id, "dca_skipped_restatement", Level::Info, json!({"reason":reason}), clock.now())
        })?;
        super::log(&format!("[engine] bot {bot_id}: split reconciliation required: {reason}; refresh the ledger and correct its split records before restarting; no trade is required"));
        return Ok(Ok(Ran { placed: false, fenced: false, ledger_stale: None, paused: false, flipped: false }));
    }
    if splits::snapshot(c, bot, clock.now())? != reconciled {
        let now = clock.now();
        model::run_write(c, bot, |tx| model::log_activity(tx, bot_id, "dca_skipped_restatement", Level::Info, json!({"reason":"split generation or held assets changed during reconciliation"}), now))?;
        return Ok(Ok(Ran { placed: false, fenced: false, ledger_stale: None, paused: false, flipped: false }));
    }
    model::run_write(c, bot, |tx| { tx.execute("UPDATE bots SET transient_data=json_remove(transient_data,'$.rust_split_hold') WHERE id=?1 AND json_extract(transient_data,'$.rust_split_hold') IS NOT NULL", [bot_id])?; Ok(()) })?;
    // Statusable#transition_working!: every status write of the tick moves only a still-working bot, so a stop that
    // lands meanwhile (during the sweep, or while AddOrder awaits its reply) wins. Stopped before executing, nothing
    // is placed and Fundable is skipped.
    let first_tick = own_rows(c, bot)?.is_empty();
    model::transition_owned(c, bot, BotStatus::Executing, clock.now())?;
    (cx.claimed)(bot_id);
    let mut claimed = bot.clone();
    claimed.status = BotStatus::Executing;
    let bot = &claimed;
    let (mut placed, mut fenced) = (false, false);
    {
        // Bots::DcaMultiAsset#refresh_composition: the members are re-derived and written before anything is sized; with no
        // tradable weighted member the tick fails with no order row.
        // The composition this tick buys: an index bot derives it from data-api's ranking with price probes (index.rs), a basket
        // from its settings (basket.rs). A Failure fails the tick with no order row; a probe's transport failure retries.
        let mut committed = None;
        let refreshed = if bot.has_groups() {
            index::refresh_composition_captured(c, venue, bot, clock, cx.prices, &cx.credential_version).await?
                .map(|written| { if bot.stored_groups() { committed = Some(written); } })
        } else {
            let now = clock.now();
            model::run_write(c, bot, |tx| basket::refresh_composition(tx, bot, now))?.map_err(index::Refusal::Failure)
        };
        match refreshed {
            Ok(()) => {}
            Err(index::Refusal::Failure(m)) => return Ok(Err(Fail::General { message: m, errors: vec![], failed_row: false })),
            Err(index::Refusal::Transient(m)) => return Ok(Err(Fail::Transient(m))),
        }
        // Selling: what the sell sentence says, never pending_quote_amount (the frozen buy carry would place a buy).
        let sale = bot.selling().then(|| bot.sell_amounts());
        let mut x = match &sale {
            Some((base, quote)) => base.clone().unwrap_or_else(|| quote.clone()),
            None => amount::pending_quote_amount(c, bot, clock.now().timestamp_micros())?,
        };
        // validate_orders_amount!: a negative amount raises a plain StandardError.
        if x < BigDec::zero() { let m = "Orders quote_amount must be positive".to_string(); return Ok(Err(Fail::General { errors: vec![m.clone()], message: m, failed_row: false })); }
        // Bot::QuoteAmountLimitable decorates pending_quote_amount: `[super, available].min`. The cap applies to the carry,
        // so the last order is cut to what is left, never skipped for exceeding it; nothing left is no order, no row, no log.
        // `capped`: the cap binds, so x is all that is left of it (D-CAP-REMAINDER-STOP).
        let mut capped = false;
        if sale.is_none() { if let Some(available) = amount::quote_amount_available(c, bot)? { if available <= x { x = available; capped = true; } } }
        if !x.is_zero() {
            let mut legs = Legs { claim: committed, ..Legs::default() };
            let bought = match sale {
                Some((base, quote)) => sell(c, venue, bot, base, &quote, clock, cx, &mut legs, &reconciled).await,
                None => buy(c, venue, bot, &x, capped, clock, cx, &mut legs, &reconciled).await,
            };
            // set_orders' `ensure record_skipped_orders!`: on every way out of the loop, a raise included.
            let bought = match bought {
                Err(e @ (EngineError::CredentialsChanged | EngineError::RunFenced)) => return Err(e),
                other => other,
            };
            // A tick that waits for a ledger refresh sizes every leg again, so its below-minimum legs are reported then.
            if legs.ledger_stale.is_some() && !legs.fenced {
                return Ok(Ok(Ran { placed: legs.placed, fenced: false, ledger_stale: legs.ledger_stale, paused: false, flipped: false }));
            }
            if !legs.skipped.is_empty() {
                model::run_credential_write(c, bot, &cx.credential_version, |tx| {
                    if !claim_holds(tx, bot, &legs.claim)? { return Ok(()); }
                    record_skipped(tx, bot, &legs.skipped, legs.placed, clock.now())
                })?;
            }
            (placed, fenced) = (legs.placed, legs.fenced);
            if let Err(f) = bought? { return Ok(Err(f)); }
            // A fill this tick's sweep applied already owes 2.x's own stop (polling::apply_committed), run at the tick's end.
            let owed = model::load_bot(c, bot_id)?.pending_amount_limit_stops()?.is_some_and(|(n, current)| current && n > 0);
            if legs.cap_spent && !fenced && !owed { cap_spent(c, bot, &x, clock, cx, &legs.claim)?; }
        }
        // A stop that landed while AddOrder awaited its reply stays; the orders already sent stand and are still polled.
        // Fenced, the run is no longer this tick's: no :waiting over a restarted run's claim, no below-minimum notice.
        if fenced { return Err(EngineError::RunFenced); }
        model::transition_owned(c, bot, BotStatus::Waiting, clock.now())?;
        if first_tick && !fenced {
            model::run_write(c, bot, |tx| {
                let rows = own_rows(tx, bot)?;
                if !rows.is_empty() && rows.iter().all(|(_, status)| *status == 2) {
                    (cx.below_minimum)(bot_id, rows.into_iter().map(|(id, _)| id).collect());
                }
                Ok(())
            })?;
        }
    }
    Ok(fundable(c, venue, bot, clock, placed).await?.map(|()| Ran { placed, fenced, ledger_stale: None, paused: false, flipped: false }))
}

/// Bot::PriceLimitable#execute_action's decision: pass to the rest of the tick, pause, or fail the tick (a rejected key raises
/// out of limit_condition_met?; an in-app client raises a transport failure into retry_on). Any
/// other failed pause read pauses; conditions::gate has already passed through failed flip reads.
enum Gated { Pass(Option<Box<model::Bot>>), Flip(super::conditions::Rule, Box<model::Bot>), Pause(super::conditions::Rule), Fail(Fail) }
async fn condition_gate<V: Venue + Attributed>(c: &Connection, venue: &V, bot: &model::Bot, clock: &dyn Clock, cx: &TickContext<'_>, after: Option<super::conditions::Rule>) -> Result<Gated, EngineError> {
    use super::conditions::{self, Evaluated};
    // The shared gate reads only rules and actions this build implements (conditions::support).
    let rules = venue.rules();
    let (kind, evaluated) = conditions::gate_after(c, venue, bot, bot.selling(), clock, cx.prices, &cx.credential_version, after).await?;
    Ok(match evaluated {
        Evaluated::Off => Gated::Pass(None),
        Evaluated::Flip(bot) => Gated::Flip(kind, bot),
        Evaluated::Met { refreshed } => Gated::Pass(refreshed),
        Evaluated::Unmet | Evaluated::Unavailable => Gated::Pause(kind),
        Evaluated::Failed(e) if conditions::raised(&e).is_some() => {
            let m = conditions::raised(&e).unwrap_or_default();
            Gated::Fail(Fail::General { message: m, errors: vec![], failed_row: false })
        }
        // Bot::LimitCheckable#limit_condition_met? → Exchange#invalid_key_error?: a 401 alone is a rejected key, as its text is.
        Evaluated::Failed(VenueError::Unauthorized(e)) => {
            Gated::Fail(Fail::General { message: format!("{} rejected the API key: {}", rules.name, to_sentence(&e)), errors: vec![], failed_row: false })
        }
        Evaluated::Failed(VenueError::Rejected(e) | VenueError::Coded { errors: e, .. }) if rules.failure_kind(&e) == Some("invalid_key") => {
            Gated::Fail(Fail::General { message: format!("{} rejected the API key: {}", rules.name, to_sentence(&e)), errors: vec![], failed_row: false })
        }
        Evaluated::Failed(VenueError::Transient(m)) if rules.transport_raises => Gated::Fail(Fail::Transient(m)),
        Evaluated::Failed(_) => Gated::Pause(kind),
    })
}

/// Bot::Fundable's tail, after a successful execute_action, a pause included.
async fn fundable<V: Venue + Attributed>(c: &Connection, venue: &V, bot: &model::Bot, clock: &dyn Clock, committed: bool) -> Result<Result<(), Fail>, EngineError> {
    // Bot::Fundable#funds_are_low?: the quote asset's balance, whatever the member tickers (an index bot has no allocations),
    // spent as Exchanges::Alpaca#spendable_balance picks it. A failed balance Result means "not low"; only a transport
    // failure raises.
    // While selling the user spends base, not quote: no quote-buffer check and no balance read.
    if bot.selling() { return Ok(Ok(())); }
    model::require_run(c, bot)?;
    let funds=venue.balance_result(&model::quote_symbol(c, bot)?, model::all_crypto(c, bot)?).await;
    model::require_run(c, bot)?;
    let funds_origin=funds.origin().clone();
    match funds.value {
        Ok(free) => {
            let buffer = super::accounting::funds_buffer(bot.quote_amount().unwrap_or_default(), bot.interval().map(|i| i.as_str()),
                                                         super::accounting::funds_cap_left(c, bot)?)?;
            if free < buffer && !notified_in_last_day(c, bot, clock)? {
                // `update!(last_end_of_funds_notification:)` then notify_end_of_funds.
                model::run_credential_write(c, bot, &funds_origin, |tx| stamp_funds_low(tx, bot, clock.now(), true))?;
            }
        }
        // Clients::Alpaca raises a transport failure out of Bot::Fundable's balance read. Bot::ActionJob then refuses to
        // replay a run that already placed an order (retrying, rescheduled). A committed flip also keeps its checkpoint.
        Err(VenueError::Transient(m)) if venue.rules().transport_raises => {
            return Ok(Err(if committed { Fail::TransientAfterAction } else { Fail::Transient(m) }));
        }
        // 2.x's with_rescue turns a network failure into a Failure result: "not low", the tick succeeds.
        Err(VenueError::Rejected(_) | VenueError::Unauthorized(_) | VenueError::Coded { errors: _, .. } | VenueError::Transient(_)) => {}
        // An unreadable body raises a plain StandardError in 2.x: execution_failed, no retry.
        Err(VenueError::Ambiguous(m)) => return Ok(Err(Fail::General { errors: vec![m.clone()], message: m, failed_row: false })),
    }
    Ok(Ok(()))
}

/// What a tick's execute_action did. A fenced tick skips Fundable and all completion writes. `ledger_stale`: a leg was
/// refused because the account ledger stopped being fresh after it was sized; the tick hands its checkpoint back (unclaim).
/// `paused`: the price rule paused the bot (`break_reschedule`): it stays `waiting` for its check.
struct Ran { placed: bool, fenced: bool, ledger_stale: Option<Box<staleness::Stale>>, paused: bool, flipped: bool }

/// What a basket buy did before it returned, for the skipped-leg report that runs on every way out. `cap_spent`: the cap bound
/// and no leg of its whole remainder could be placed (D-CAP-REMAINDER-STOP).
#[derive(Default)]
struct Legs { placed: bool, fenced: bool, skipped: Vec<amount::OrderPlan>, ledger_stale: Option<Box<staleness::Stale>>, cap_spent: bool,
              /// A grouped bot's sizing claim: the composition its refresh committed (PLAN index-as-ingredient §3.4).
              claim: Option<serde_json::Value> }

/// The grouped claim still holds in this write (none: not a grouped bot).
fn claim_holds(tx: &Connection, bot: &model::Bot, claim: &Option<serde_json::Value>) -> Result<bool, EngineError> {
    let Some(claim) = claim else { return Ok(true) };
    Ok(placement::composition_snapshot(tx, &model::load_bot(tx, bot.id)?)? == *claim)
}

/// D-CAP-REMAINDER-STOP (basket and index): a spending cap whose whole remainder, split and sized as this tick sizes it, has
/// no leg the venue takes is reached. 2.x would skip the legs at every checkpoint forever (its reached test is the pair's
/// precision floor); the bot stops with the amount-limit stop, its `stopped` line and its mail. The stop fences the run, so
/// the tick ends there (Skipped), with nothing after it (no Fundable, no below-minimum notice).
/// `x`: the remainder the legs were sized from. A settings write while the prices were read (the cap raised or switched off,
/// its start moved) does not move the run, so the stop's transaction re-reads the cap and the counted spend and stops only
/// while the cap still binds at that same remainder: then the legs sized at the prices already read are still the legs.
/// Otherwise it writes nothing and the tick goes on as one that placed nothing; the next one decides.
fn cap_spent(c: &Connection, bot: &model::Bot, x: &BigDec, clock: &dyn Clock, cx: &TickContext<'_>, claim: &Option<serde_json::Value>) -> Result<(), EngineError> {
    let now = clock.now();
    let stopped = model::run_credential_write(c, bot, &cx.credential_version, |tx| {
        if !claim_holds(tx, bot, claim)? { return Ok(false); }
        let fresh = model::load_bot(tx, bot.id)?;
        let Some(available) = amount::quote_amount_available(tx, &fresh)? else { return Ok(false) };
        if available != *x || amount::pending_quote_amount(tx, &fresh, now.timestamp_micros())? < available { return Ok(false); }
        stop_owing_mail(tx, bot.id, AMOUNT_SPENT, Some((notice::LIMIT, notice::limit_marker(now))), now)
    })?;
    if stopped { Err(EngineError::RunFenced) } else { Ok(()) }
}

/// The values a tick's claim replaced.
struct Claimed { status: BotStatus, last_action_job_at: Option<Value>, defer: Option<Value> }

/// A leg was refused because the account ledger needs a complete refresh after the basket was sized: typically another bot's
/// order on the same key woke `ledger_sync` while this tick was running (sync::jobs::LedgerSync::wants). 2.x has no such
/// fence and would have bought, so this tick must not consume the checkpoint: last_action_job_at and the wait go back to what
/// the claim found, the bot goes back to the status it had, and the outcome is `Stale`, as when the tick-start check
/// refuses. The bot stays due. The scheduler wakes the engine when a ledger sync records a success (jobs::Scheduler::record),
/// and the next tick re-sizes from the refreshed ledger; what this tick placed counts as spent in pending_quote_amount, so
/// nothing is bought twice. While the sync is still running, or if it failed, the tick-start check refuses (Stale) and
/// rechecks every run::STALE_RECHECK_US, until a sync completes.
fn unclaim(c: &Connection, bot: &mut model::Bot, claimed: Claimed, stale: staleness::Stale, now: DateTime<Utc>, version: &Option<model::CredentialVersion>) -> Result<TickOutcome, EngineError> {
    let back = model::run_credential_write(c, bot, version, |tx| {
        for (key, value) in [("last_action_job_at", &claimed.last_action_job_at), ("rust_defer_until", &claimed.defer)] {
            let path = format!("$.{key}");
            match value {
                Some(v) => tx.execute("UPDATE bots SET transient_data = json_set(transient_data, ?1, json(?2)) WHERE id = ?3", params![path, v.to_string(), bot.id])?,
                None => tx.execute("UPDATE bots SET transient_data = json_remove(transient_data, ?1) WHERE id = ?2", params![path, bot.id])?,
            };
        }
        model::transition_working(tx, bot.id, claimed.status, now)
    })?;
    match &claimed.last_action_job_at { Some(v) => bot.transient["last_action_job_at"] = v.clone(), None => { bot.transient.as_object_mut().map(|t| t.remove("last_action_job_at")); } }
    Ok(if back { TickOutcome::Stale { source: stale.source, message: stale.message } } else { TickOutcome::Skipped })
}

/// Bot::Composition::OrderSetter#set_orders(side: :buy) over get_orders_data: holdings, every member's price before any
/// order (Step 1), the split, then the legs in member order. Each leg is settled (row written, intent cleared) before the next
/// is sent, and the first leg that is not accepted ends the loop; legs never sent stay owed through
/// pending_quote_amount. A price failure can only come before the first leg.
#[allow(clippy::too_many_arguments)]
async fn buy<V: Venue + Attributed>(c: &Connection, venue: &V, bot: &model::Bot, x: &BigDec, capped: bool, clock: &dyn Clock, cx: &TickContext<'_>, legs: &mut Legs, reconciled: &splits::Snapshot) -> Result<Result<(), Fail>, EngineError> {
    let composition = match &legs.claim { Some(claim) => claim.clone(), None => placement::composition_snapshot(c, bot)? };
    let locked = super::wash::locked(c, bot.user_id, clock)?;
    let members = basket::members(c, bot, &locked)?;
    if members.is_empty() {
        let any: bool = !locked.is_empty() && c.query_row("SELECT EXISTS (SELECT 1 FROM bot_index_assets WHERE bot_id = ?1 AND in_index = 1)", [bot.id], |r| r.get(0))?;
        if any {
            // Every member sits out a wash-sale window: nothing to buy is no failure, and the contribution stays owed.
            super::log(&format!("[engine] bot {}: get_orders_data composition event=all_members_wash_sale_locked", bot.id));
            return Ok(Ok(()));
        }
        let m = "No assets in composition".to_string();
        return Ok(Err(Fail::General { errors: vec![m.clone()], message: m, failed_row: false }));
    }
    let holdings = model::locked(c, |tx| {
        if splits::snapshot(tx, bot, clock.now())? != *reconciled { return Ok(None); }
        Ok(Some(basket::walk(tx, bot, clock.now())?.amounts))
    })?;
    let Some(holdings) = holdings else { return Ok(Ok(())); };
    let reserved = basket::reserved(c, bot)?;
    // Bot::OrderSetter#reference_price: the last trade for a limit buy, the ask for a market buy.
    let side = if bot.limit_distance().is_some() { PriceSide::Last } else { PriceSide::Ask };
    let mut priced = vec![];
    for member in members {
        let reference = match reference(venue, bot, &member.ticker, side, &member.ticker.base_symbol, clock, cx).await {
            Ok(p) => p,
            Err(f) => return Ok(Err(f)),
        };
        let price = amount::order_price(bot, &member.ticker, &reference, venue.rules())?;
        priced.push(basket::Priced { member, reference, price });
    }
    let split = match basket::split(&priced, &holdings, &reserved, x) {
        Ok(split) => split,
        Err(decimals) => {
            let m = format!("limit price rounds to zero at {decimals} decimals");
            return Ok(Err(Fail::General { errors: vec![m.clone()], message: m, failed_row: false }));
        }
    };
    let tickers: Vec<_> = priced.iter().map(|p| &p.member.ticker).collect();
    let rules = venue.rules();
    // D-679 (plan VB §1.5): on a venue that crosses the book (Gemini, Hyperliquid), a market buy leg's quote budget is sized
    // at the price it is sent at, Exchange#market_price_for's crossed ask (the same read, crossed: no second price read),
    // never at the raw ask 2.x sizes it at (so a fill at the cross could spend over the budget). The split above stays
    // at the raw ask, as 2.x values the basket.
    let crossed = rules.cross.is_some() && bot.limit_distance().is_none();
    let mut sized = vec![];
    for leg in split {
        let sizing = if crossed { rules.market_price(&leg.reference, &leg.ticker, crate::venue::Side::Buy).map_err(EngineError::Data)? } else { leg.reference.clone() };
        sized.push(amount::size(bot, &leg.ticker, &leg.quote, &sizing, rules)?);
    }
    // D-CAP-REMAINDER-STOP: the whole remainder of a binding cap was just sized; with no leg to place, the cap is reached.
    legs.cap_spent = capped && !sized.iter().any(|s| matches!(s, Sizing::Place(_)));
    for sizing in sized {
        match sizing {
            Sizing::Nothing => {}
            Sizing::Ignored(plan) => { let now = clock.now(); model::run_write(c, bot, |tx| model::log_activity(tx, bot.id, "order_ignored", Level::Info, plan.log_details(), now))?; }
            Sizing::BelowMinimum(plan) => legs.skipped.push(plan), // reported once, at the end (record_skipped)
            Sizing::ZeroPrice { decimals } => {
                let m = format!("limit price rounds to zero at {decimals} decimals");
                return Ok(Err(Fail::General { errors: vec![m.clone()], message: m, failed_row: false }));
            }
            Sizing::Place(plan) => {
                let price = plan.price.clone();
                match place(c, venue, bot, &plan.with_wire_price(rules, &price, true)?, &tickers, &composition, reconciled, clock, cx, legs).await? {
                    Placed::Next => {}
                    Placed::Stop => break,
                    Placed::Failed(f) => return Ok(Err(f)),
                }
            }
        }
    }
    Ok(Ok(()))
}

/// What placing one sized order did to the leg loop.
enum Placed { Next, Stop, Failed(Fail) }

/// One sized order through the intent and the venue: set_orders' create_order and its result handling, for a buy leg or a sell.
#[allow(clippy::too_many_arguments)]
async fn place<V: Venue + Attributed>(c: &Connection, venue: &V, bot: &model::Bot, plan: &amount::OrderPlan, tickers: &[&model::Ticker], composition: &Value, reconciled: &splits::Snapshot, clock: &dyn Clock, cx: &TickContext<'_>, legs: &mut Legs) -> Result<Placed, EngineError> {
    // A stop or a composition edit always wins over a tick in progress: an order already sent stands, and nothing
    // sized before the change is placed (the fence is in the intent's own transaction).
    // set_orders' `sell_at_loss?(order_data)`: the sized order, before the venue rounds it; the claim goes with the intent.
    let loss = plan.side == crate::venue::Side::Sell && super::wash::sell_at_loss(c, bot, &plan.ticker, &plan.amount, &plan.quote_amount, clock.now())?;
    // What the venue checks in the intent's transaction, read under its lock (an IBKR order's account and position); the
    // lock is released once the intent commits, before the send.
    let hold = match venue.placement_hold(&plan.ticker, plan.side).await {
        Ok(hold) => hold,
        Err(VenueError::Transient(m) | VenueError::Ambiguous(m)) => return Ok(Placed::Failed(if legs.placed { Fail::TransientAfterAction } else { Fail::Transient(m) })),
        Err(e) => {
            let errors = e.rejection().map(<[String]>::to_vec).unwrap_or_default();
            return Ok(Placed::Failed(Fail::General { message: to_sentence(&errors), errors, failed_row: false }));
        }
    };
    let begun = placement::begin_with_credentials(c, bot, plan, tickers, composition, reconciled, &cx.credential_version, venue.placement_identity(), loss, hold.as_ref(), clock);
    drop(hold);
    let intent = match begun? {
        placement::Begun::Intent(intent) => intent,
        placement::Begun::Changed => return Ok(Placed::Stop),
        placement::Begun::Fenced => { legs.fenced = true; return Ok(Placed::Stop); }
        placement::Begun::CredentialsChanged => return Ok(Placed::Failed(Fail::CredentialsChanged)),
        placement::Begun::BelowMinimum(skipped) => { legs.skipped.push(*skipped); return Ok(Placed::Next); }
        placement::Begun::LedgerStale(stale) => { legs.ledger_stale = Some(stale); return Ok(Placed::Stop); }
        placement::Begun::Refused(why) => return Ok(Placed::Failed(Fail::General { message: why.clone(), errors: vec![why], failed_row: false })),
        placement::Begun::WashSaleLocked => {
            super::log(&format!("[engine] bot {}: set_orders composition event=order_wash_sale_locked base={}", bot.id, plan.ticker.base_code));
            return Ok(Placed::Next);
        }
    };
    Ok(match placement::send_recorded(c, venue, bot, &intent, clock).await? {
        Sent::Accepted(_) => { legs.placed = true; Placed::Next }
        Sent::Fenced => { legs.fenced = true; Placed::Stop }
        Sent::Rejected(errs) => {
            let row = !placement::safe_rejection(&errs);
            let m = to_sentence(&errs);
            Placed::Failed(if row { Fail::General { message: m, errors: errs, failed_row: true } } else { Fail::PlacementSafe(m) })
        }
        // D-BELOW-MIN-REJECTION: the venue's own "too small" answer to a buy leg is the pre-check's skip (record_skipped): no
        // commitment, so what it would have spent stays in pending_quote_amount for the next checkpoint, and the loop goes on.
        Sent::BelowMinimum(_) => { legs.skipped.push(intent.plan.clone()); Placed::Next }
        Sent::Ambiguous(m) => Placed::Failed(Fail::Ambiguous(m)), // the intent stays; later legs wait for the next checkpoint
        // Nothing reached the venue. After a placed leg, Bot::ActionJob's already-placed guard refuses the replay
        //; before one, retry_on replays the whole tick.
        Sent::NotSent(m) => Placed::Failed(if legs.placed { Fail::TransientAfterAction } else { Fail::Transient(m) }),
    })
}

/// Bot::OrderSetter#reference_price through Exchange's 5-second price cache: the venue's "Wrong … price" (a zero book) and
/// a transport failure both fail the tick as the composition rescues them ("No price for …"); a 401 is a rejected key.
/// `named`: how the failure names the asset (the buy leg its symbol, the sell leg `ticker.base`, the venue's own code).
async fn reference<V: Venue + Attributed>(venue: &V, bot: &model::Bot, ticker: &model::Ticker, side: PriceSide, named: &str, clock: &dyn Clock, cx: &TickContext<'_>) -> Result<BigDec, Fail> {
    let key = (bot.exchange_id, ticker.id, side);
    let fetched = match cx.prices.get_for(key, ticker, clock.now(), &cx.credential_version) {
        Some(hit) => Ok(hit),
        // Only a usable price is stored (the venue returns a zero book as an error).
        None => { let result=venue.price_result(ticker,side).await; if let Ok(price)=&result.value { cx.prices.put_result(key,ticker,clock.now(),result.clone().map(|_|price.clone())); } result.value },
    };
    match fetched {
        Ok(p) => Ok(p),
        // D-PRICE-READ-UNAUTHORIZED: a read's 401 is a rejected key, as the clock, condition and index reads already say it
        // (2.x's Exchange#raise_on_invalid_key!, which its composition never applied: it retried "No price for … HTTP 401" every
        // interval as transient). A failed tick with no retry; its kind is the text's, as for any General failure.
        Err(VenueError::Unauthorized(e)) => Err(Fail::General { message: format!("{} rejected the API key: {}", venue.rules().name, to_sentence(&e)), errors: vec![], failed_row: false }),
        // A zero book is the venue's own "Wrong … price" error, which the composition rescues into "No price for …".
        Err(VenueError::Rejected(e) | VenueError::Coded { errors: e, .. }) => Err(Fail::Transient(format!("No price for {named}: {}", to_sentence(&e)))),
        // An in-app client raises the transport failure itself (Client.network_failure); the composition re-raises it
        // unwrapped, so it reaches retry_on with its own message.
        Err(VenueError::Transient(m)) if venue.rules().transport_raises => Err(Fail::Transient(m)),
        Err(VenueError::Transient(m) | VenueError::Ambiguous(m)) => Err(Fail::Transient(format!("No price for {named}: {m}"))),
    }
}

/// Bot::Rebalancer#live_free_balance(asset_id) for one of `ticker`'s assets: the venue's free balance as #get_balances reads
/// it (the quote is settled cash, the base its free units through the venue's asset identity). A base this bot also bought
/// on another venue (a merge) is capped at #local_units: the venue may sell in its name only what it bought there. `Err`
/// is the venue's failed read, never an empty balance.
/// Exchange#market_price_for(ticker:, side:): the bid for a sell, the ask for a buy, through the same 5-second price cache as
/// every other price read, then the venue's adjusted price, crossed where the venue crosses (`VenueRules::market_price`).
/// None for a failed read or a price that is not positive (Bot::Rebalancer#side_price's nil).
pub(crate) async fn market_price_for<V: Venue + Attributed>(venue: &V, bot: &model::Bot, ticker: &model::Ticker, side: crate::venue::Side, clock: &dyn Clock, cx: &TickContext<'_>) -> Result<Option<BigDec>, EngineError> {
    Ok(market_price_read(venue, bot, ticker, side, clock, cx).await?.ok().filter(BigDec::is_positive))
}

/// Exchange#market_price_for with the venue's failure kept (a signal's failed row names it): the same 5-second cache and the
/// same adjustment as `market_price_for`, and a price that floors to zero handed back as such.
pub(crate) async fn market_price_read<V: Venue + Attributed>(venue: &V, bot: &model::Bot, ticker: &model::Ticker, side: crate::venue::Side, clock: &dyn Clock, cx: &TickContext<'_>) -> Result<Result<BigDec, VenueError>, EngineError> {
    let price_side = if side == crate::venue::Side::Sell { PriceSide::Bid } else { PriceSide::Ask };
    let key = (bot.exchange_id, ticker.id, price_side);
    let fetched = match cx.prices.get_for(key, ticker, clock.now(), &cx.credential_version) {
        Some(hit) => Ok(hit),
        None => { let result = venue.price_result(ticker, price_side).await; if let Ok(price) = &result.value { cx.prices.put_result(key, ticker, clock.now(), result.clone().map(|_| price.clone())); } result.value }
    };
    ticker.scales().map_err(EngineError::Data)?;
    match fetched {
        Ok(touch) => Ok(Ok(venue.rules().market_price(&touch, ticker, side).map_err(EngineError::Data)?)),
        Err(e) => Ok(Err(e)),
    }
}

pub async fn live_free_balance<V: Venue + Attributed>(c: &Connection, venue: &V, bot: &model::Bot, ticker: &model::Ticker, asset_id: i64) -> Result<Result<BigDec, VenueError>, EngineError> {
    free_balance(c, venue, bot, ticker, asset_id, false).await
}

/// `live_free_balance` for a signal sale: the account's own units less what its waiting sells still hold, so a second call
/// never sells units a first one has already put up.
pub async fn sellable_free_balance<V: Venue + Attributed>(c: &Connection, venue: &V, bot: &model::Bot, ticker: &model::Ticker, asset_id: i64) -> Result<Result<BigDec, VenueError>, EngineError> {
    free_balance(c, venue, bot, ticker, asset_id, true).await
}

async fn free_balance<V: Venue + Attributed>(c: &Connection, venue: &V, bot: &model::Bot, ticker: &model::Ticker, asset_id: i64, reserve: bool) -> Result<Result<BigDec, VenueError>, EngineError> {
    let catalog = || crate::sync::balances::catalog_for(c, bot.user_id, bot.exchange_id).map_err(|e| VenueError::Rejected(vec![e.0]));
    let read = if asset_id == ticker.quote_asset_id { venue.settled_quote_result(ticker, catalog).await } else { venue.free_base_result(ticker, catalog).await };
    let free = match read.value { Ok(free) => free, Err(e) => return Ok(Err(e)) };
    if Some(asset_id) == bot.quote_asset_id() || !foreign_rows(c, bot, asset_id)? { return Ok(Ok(free)); }
    let local = units(c, bot, asset_id, reserve)?;
    Ok(Ok(if local < free { local } else { free }))
}

/// Bot::Rebalancer#foreign_rows?: a submitted row of this asset placed on another venue (a merge), or another account of
/// this one (#710: an account change), whose units this account does not hold.
fn foreign_rows(c: &Connection, bot: &model::Bot, asset_id: i64) -> Result<bool, EngineError> {
    Ok(c.query_row(&format!("SELECT EXISTS (SELECT 1 FROM transactions WHERE bot_id = ?1 AND status = 0 AND base_asset_id = ?2 AND NOT coalesce({}, 0))", own_account_rows(c, bot)?),
                   params![bot.id, asset_id], |r| r.get(0))?)
}

/// SQL condition on `transactions`: a row placed on the bot's own account (#710), or, for a bot whose account resolves to
/// none, on its own venue.
fn own_account_rows(c: &Connection, bot: &model::Bot) -> Result<String, EngineError> {
    Ok(match super::polling::orders_of_bot(c, bot.id, "transactions")?.as_str() {
        "0" => format!("transactions.exchange_id = {}", bot.exchange_id),
        mine => mine.to_string(),
    })
}

/// Bot::Rebalancer::UNSPLITTABLE_CATEGORIES: unit counts no corporate action restates.
const UNSPLITTABLE_CATEGORIES: [&str; 4] = ["Cryptocurrency", "Currency", "Fiat", "Stablecoin"];

/// Bot::Rebalancer#local_units: executed buys minus executed sells of the asset on this bot's own account, each read by
/// Transaction.confirmed_exec_amounts (a closed row with no executed figure counts its ordered amount), never below 0. An
/// asset that could have split (a share, a tokenized one) has none: a sum of fills is not what is held.
pub fn local_units(c: &Connection, bot: &model::Bot, asset_id: i64) -> Result<BigDec, EngineError> { units(c, bot, asset_id, false) }

/// `local_units`; with `reserve`, a waiting sell counts its whole amount, filled or not.
fn units(c: &Connection, bot: &model::Bot, asset_id: i64, reserve: bool) -> Result<BigDec, EngineError> {
    let category: Option<String> = c.query_row("SELECT category FROM assets WHERE id = ?1", [asset_id], |r| r.get(0)).optional()?.flatten();
    if !category.is_some_and(|k| UNSPLITTABLE_CATEGORIES.contains(&k.as_str())) { return Ok(BigDec::zero()); }
    let dec = |v: rusqlite::types::ValueRef<'_>| crate::v2::from_sql(v).map_err(|e| EngineError::Data(format!("{e:?}")));
    let mut s = c.prepare(&format!("SELECT side, external_status, amount, amount_exec FROM transactions WHERE bot_id = ?1 AND status = 0 AND base_asset_id = ?2 AND {}", own_account_rows(c, bot)?))?;
    let mut rows = s.query(params![bot.id, asset_id])?;
    let mut net = BigDec::zero();
    while let Some(r) = rows.next()? {
        let (side, external_status): (Option<i64>, Option<i64>) = (r.get(0)?, r.get(1)?);
        let (amount, amount_exec) = (dec(r.get_ref(2)?)?, dec(r.get_ref(3)?)?);
        let resting = reserve && side == Some(1) && matches!(external_status, Some(0) | Some(1));
        let executed = if resting { amount.or(amount_exec) } else if external_status == Some(2) { amount_exec.or(amount) } else { amount_exec }.unwrap_or_else(BigDec::zero);
        net = if side == Some(1) { &net - &executed } else { &net + &executed };
    }
    Ok(net.max(BigDec::zero()))
}

/// A failed live_free_balance as Bot::Rebalancer raises it: throttled, transient, else a plain error.
fn balance_failure<V: Venue>(venue: &V, bot: &model::Bot, e: VenueError) -> Fail {
    match e {
        VenueError::Rejected(e) | VenueError::Unauthorized(e) | VenueError::Coded { errors: e, .. } if venue.rules().is_throttle(&e) => Fail::RateLimited(to_sentence(&e)),
        VenueError::Transient(m) => Fail::Transient(m),
        // Exchange#transient_failure?'s text rules (Kraken's HTTP-200 "EGeneral:Internal error").
        VenueError::Rejected(e) | VenueError::Unauthorized(e) | VenueError::Coded { errors: e, .. } if venue.rules().is_transient(&e) => Fail::Transient(to_sentence(&e)),
        VenueError::Rejected(e) | VenueError::Unauthorized(e) | VenueError::Coded { errors: e, .. } => {
            let m = format!("Failed to read balance for bot {}: {}", bot.id, to_sentence(&e));
            Fail::General { errors: vec![m.clone()], message: m, failed_row: false }
        }
        VenueError::Ambiguous(m) => {
            let m = format!("Failed to read balance for bot {}: {m}", bot.id);
            Fail::General { errors: vec![m.clone()], message: m, failed_row: false }
        }
    }
}

/// Bot::Composition::OrderSetter#one_asset_sell_orders_data, then set_orders for its one order. `base`: "sell N base" (the
/// per-tick base), else `quote` is sold at the order price. Up to the whole free wallet (owner ruling Q2): the venue's free
/// base, never 0 for an unreadable answer. Nothing free is a skip with a log line only (`sell_skipped no_holdings`).
#[allow(clippy::too_many_arguments)]
async fn sell<V: Venue + Attributed>(c: &Connection, venue: &V, bot: &model::Bot, base: Option<BigDec>, quote: &BigDec, clock: &dyn Clock, cx: &TickContext<'_>, legs: &mut Legs, reconciled: &splits::Snapshot) -> Result<Result<(), Fail>, EngineError> {
    let composition = match &legs.claim { Some(claim) => claim.clone(), None => placement::composition_snapshot(c, bot)? };
    // Bots::DcaMultiAsset#one_asset?: the configured members, not the tradeable ones.
    if !bot.settings.as_object().is_some_and(super::schedule::one_asset) {
        // Bots::DcaMultiAsset#sell_denomination is 'quote' for a wider basket (sell_amounts reads it so): base is None here.
        return basket_sell(c, venue, bot, quote, &composition, clock, cx, legs, reconciled).await;
    }
    let Some(member) = basket::members(c, bot, &[])?.into_iter().next() else {
        let m = "No assets in composition".to_string();
        return Ok(Err(Fail::General { errors: vec![m.clone()], message: m, failed_row: false }));
    };
    let ticker = member.ticker;
    // Bot::BaseAmountLimitable (slice 6d): what the base cap leaves, read before any exchange call; nothing left is a logged
    // skip (`return sell_skipped('cap_reached') unless cap.positive?`). Off, it is no bound (Float::INFINITY).
    let cap = super::accounting::base_amount_available_at(c, bot, clock.now())?.map(|left| left.to_dec()).transpose().map_err(|e| EngineError::Data(format!("{e:?}")))?;
    if cap.as_ref().is_some_and(|left| !left.is_positive()) {
        super::log(&format!("[engine] bot {}: set_orders composition event=sell_skipped reason=cap_reached", bot.id));
        return Ok(Ok(()));
    }
    // Bot::OrderSetter#reference_price(ticker, :sell): the last trade for a limit sell, the bid for a market sell.
    let reference = match reference(venue, bot, &ticker, if bot.limit_distance().is_some() { PriceSide::Last } else { PriceSide::Bid }, &ticker.base_code, clock, cx).await {
        Ok(p) => p,
        Err(f) => return Ok(Err(f)),
    };
    let price = amount::side_price(bot, &ticker, &reference, crate::venue::Side::Sell, venue.rules())?;
    let wanted = match base {
        Some(base) => base,
        // `quote / price`: BigDecimal#/ by zero raises ZeroDivisionError, a plain StandardError.
        None => match quote.div(&price) {
            Some(q) => q,
            None => { let m = "divided by 0".to_string(); return Ok(Err(Fail::General { errors: vec![m.clone()], message: m, failed_row: false })); }
        },
    };
    let free = match live_free_balance(c, venue, bot, &ticker, ticker.base_asset_id).await? {
        Ok(free) => free,
        Err(e) => return Ok(Err(balance_failure(venue, bot, e))),
    };
    model::require_run(c, bot)?;
    if !free.is_positive() {
        super::log(&format!("[engine] bot {}: set_orders composition event=sell_skipped reason=no_holdings", bot.id));
        return Ok(Ok(()));
    }
    // `[base || (quote / price), cap].min`, then `[amount, free].min`: the order never sells past the cap (its volume is
    // floored from this amount).
    let wanted = match cap { Some(cap) if cap < wanted => cap, _ => wanted };
    let amount = if free < wanted { free } else { wanted };
    // Bot::OrderSetter: a loss sold while a buy of it rests anywhere on the account is washed when that buy fills. The
    // verdict first, so only a loss sweeps.
    if super::wash::sell_at_loss(c, bot, &ticker, &amount, &(&amount * &price), clock.now())?
        && super::rebalance::waiting_buy_blocks_sell(c, venue, bot, &ticker, clock.now()).await? {
        super::log(&format!("[engine] bot {}: set_orders composition event=sell_skipped reason=wash_sale_resting_buy", bot.id));
        return Ok(Ok(()));
    }
    match amount::size_sell(bot, &ticker, &amount, &price)? {
        Sizing::Nothing => {}
        Sizing::Ignored(plan) => { let now = clock.now(); model::run_write(c, bot, |tx| model::log_activity(tx, bot.id, "order_ignored", Level::Info, plan.log_details(), now))?; }
        Sizing::BelowMinimum(plan) => legs.skipped.push(plan),
        Sizing::ZeroPrice { decimals } => {
            let m = format!("limit price rounds to zero at {decimals} decimals");
            return Ok(Err(Fail::General { errors: vec![m.clone()], message: m, failed_row: false }));
        }
        // A crossing venue sends the base 2.x sizes at the crossed bid it would re-read at placement (plan VB §1.5).
        Sizing::Place(plan) => {
            let plan = plan.with_wire_price(venue.rules(), &reference, false)?;
            if let Placed::Failed(f) = place(c, venue, bot, &plan, &[&ticker], &composition, reconciled, clock, cx, legs).await? { return Ok(Err(f)); }
        }
    }
    Ok(Ok(()))
}

/// Bot::Composition::OrderSetter#get_sell_orders_data(withdrawal), then set_orders over its orders. The withdrawal comes out
/// of the member furthest above its share of what is left after it, valued fresh (composition_targets, force) net of its
/// own resting sells; each order is `min(remaining / price, held net of resting sells)`, under the venue floor it hands
/// over to the next-ranked member, then capped at live_free_balance and floored again. Every order is sized before any is
/// sent. Nothing cleared a floor: the first member's attempt is reported once (a skipped row). No holdings is a logged
/// skip; holdings with no valuation retry before anything is placed.
#[allow(clippy::too_many_arguments)]
async fn basket_sell<V: Venue + Attributed>(c: &Connection, venue: &V, bot: &model::Bot, withdrawal: &BigDec, composition: &Value, clock: &dyn Clock, cx: &TickContext<'_>, legs: &mut Legs, reconciled: &splits::Snapshot) -> Result<Result<(), Fail>, EngineError> {
    let general = |m: String| Fail::General { errors: vec![m.clone()], message: m, failed_row: false };
    let (walked, entries) = match super::rebalance::value(c, venue, bot, clock.now(), &[]).await? {
        Ok(valued) => valued,
        Err(super::rebalance::ValueFail::Transient(m)) => return Ok(Err(Fail::Transient(m))),
        Err(super::rebalance::ValueFail::Raised(m)) => return Ok(Err(general(m))),
    };
    let dec = |n: &crate::figures::num::Num| n.to_d().map_err(|e| EngineError::Data(format!("{e:?}"))).and_then(|d| BigDec::parse(&d.to_s_f()).map_err(|e| EngineError::Data(format!("{e:?}"))));
    // holdings.dig(key_for(asset_id, fresh), :amount).to_d
    let held_of = |asset: i64| -> Result<BigDec, EngineError> {
        match walked.key_for(asset).and_then(|k| walked.asset_breakdown.iter().find(|(x, _)| x == k)) { Some((_, b)) => dec(&b.amount), None => Ok(BigDec::zero()) }
    };
    if !walked.asset_breakdown.iter().any(|(_, b)| b.amount.is_positive()) {
        super::log(&format!("[engine] bot {}: set_orders composition event=sell_skipped reason=no_holdings", bot.id));
        return Ok(Ok(()));
    }
    let Some(mut entries) = entries else { return Ok(Err(Fail::Transient(format!("No valuation for bot {}'s holdings", bot.id)))) };
    let resting = basket::reserved_sells(c, bot)?;
    let (zero, one) = (BigDec::zero(), BigDec::one());
    for e in &mut entries {
        let pending = resting.get(&e.asset_id).unwrap_or(&zero);
        if !(pending.is_positive() && e.amount.is_positive()) { continue; }
        let share = pending.div(&e.amount).expect("the amount is positive");
        e.value = &e.value * &(&one - &(if share < one { share } else { one.clone() }));
    }
    let side = if bot.limit_distance().is_some() { PriceSide::Last } else { PriceSide::Bid };
    let below = |s: Sizing| matches!(s, Sizing::BelowMinimum(_));
    let mut remaining = withdrawal.clone();
    let (mut orders, mut below_floor) = (vec![], None);
    for i in super::rebalance::sell_ranking(&entries, withdrawal) {
        if !remaining.is_positive() { break; }
        let ticker = entries[i].ticker.clone().expect("a ranked entry is tradeable");
        let held = &held_of(ticker.base_asset_id)? - resting.get(&ticker.base_asset_id).unwrap_or(&zero);
        if !held.is_positive() { continue; }
        let reference = match reference(venue, bot, &ticker, side, &ticker.base_code, clock, cx).await { Ok(p) => p, Err(f) => return Ok(Err(f)) };
        let price = amount::side_price(bot, &ticker, &reference, crate::venue::Side::Sell, venue.rules())?;
        // `remaining / price`: BigDecimal#/ by zero raises ZeroDivisionError, a plain StandardError.
        let Some(wanted) = remaining.div(&price) else { return Ok(Err(general("divided by 0".into()))) };
        let amount = if held < wanted { held } else { wanted };
        if below(amount::size_sell(bot, &ticker, &amount, &price)?) { below_floor.get_or_insert((ticker, amount, price)); continue; }
        // Bot::OrderSetter: a loss with a buy of the name resting anywhere on the account is not sold (a gain is).
        if super::wash::sell_at_loss(c, bot, &ticker, &amount, &(&amount * &price), clock.now())?
            && super::rebalance::waiting_buy_blocks_sell(c, venue, bot, &ticker, clock.now()).await? { continue; }
        let free = match live_free_balance(c, venue, bot, &ticker, ticker.base_asset_id).await? { Ok(free) => free, Err(e) => return Ok(Err(balance_failure(venue, bot, e))) };
        model::require_run(c, bot)?;
        if !free.is_positive() { continue; }
        let amount = if free < amount { free } else { amount };
        if below(amount::size_sell(bot, &ticker, &amount, &price)?) { below_floor.get_or_insert((ticker, amount, price)); continue; }
        remaining = &remaining - &(&amount * &price);
        orders.push((ticker, amount, price));
    }
    if orders.is_empty() { orders.extend(below_floor); }
    let tickers: Vec<&model::Ticker> = entries.iter().filter_map(|e| e.ticker.as_ref()).collect();
    for (ticker, amount, price) in orders {
        match amount::size_sell(bot, &ticker, &amount, &price)? {
            Sizing::Nothing => {}
            Sizing::Ignored(plan) => { let now = clock.now(); model::run_write(c, bot, |tx| model::log_activity(tx, bot.id, "order_ignored", Level::Info, plan.log_details(), now))?; }
            Sizing::BelowMinimum(plan) => legs.skipped.push(plan),
            Sizing::ZeroPrice { decimals } => return Ok(Err(general(format!("limit price rounds to zero at {decimals} decimals")))),
            Sizing::Place(plan) => match place(c, venue, bot, &plan.with_wire_price(venue.rules(), &price, false)?, &tickers, composition, reconciled, clock, cx, legs).await? {
                Placed::Next => {}
                Placed::Stop => break,
                Placed::Failed(f) => return Ok(Err(f)),
            },
        }
    }
    Ok(Ok(()))
}

/// Bot::Composition::OrderSetter#record_skipped_orders!: legs under the venue minimum are reported once. If anything was
/// placed, one `orders_below_minimum` line. Otherwise each gets an `order_skipped` warning and a `skipped` row.
fn record_skipped(c: &model::FencedTransaction<'_>, bot: &model::Bot, skipped: &[amount::OrderPlan], placed_any: bool, now: DateTime<Utc>) -> Result<(), EngineError> {
    if skipped.is_empty() { return Ok(()); }
    if placed_any {
        let bases: Vec<&str> = skipped.iter().map(|p| p.ticker.base_code.as_str()).collect();
        return model::log_activity(c, bot.id, "orders_below_minimum", Level::Info, json!({ "count": skipped.len(), "bases": bases.join(", ") }), now);
    }
    for plan in skipped {
        model::log_activity(c, bot.id, "order_skipped", Level::Warning, plan.log_details(), now)?;
        amount::write_order_row(c, bot, plan, RowKind::Skipped, now)?;
    }
    Ok(())
}

/// Bot::Fundable#notified_in_last_day?
fn notified_in_last_day(c: &Connection, bot: &model::Bot, clock: &dyn Clock) -> Result<bool, EngineError> {
    let since = format_time(clock.now() - chrono::Duration::days(1));
    let n: i64 = c.query_row(
        "SELECT count(*) FROM bots WHERE user_id = ?1 AND json_extract(settings, '$.quote_asset_id') = ?2 \
         AND last_end_of_funds_notification IS NOT NULL AND last_end_of_funds_notification > ?3",
        params![bot.user_id, bot.quote_asset_id(), since], |r| r.get(0))?;
    Ok(n > 0)
}

fn retry_credentials(c: &Connection, bot: &model::Bot, now: DateTime<Utc>, attempts: &mut Attempts) -> Result<TickOutcome, EngineError> {
    model::run_write(c, bot, |tx| {
        model::transition_owned(tx, bot, BotStatus::Scheduled, now)?;
        placement::run_now(tx, bot, now)?;
        Ok(())
    })?;
    *attempts = Attempts::default();
    Ok(TickOutcome::Skipped)
}
fn handle_failure(c: &Connection, bot: &model::Bot, fail: Fail, clock: &dyn Clock, attempts: &mut Attempts, rules: &VenueRules, version: &Option<model::CredentialVersion>) -> Result<TickOutcome, EngineError> {
    if matches!(fail, Fail::CredentialsChanged) { return retry_credentials(c, bot, clock.now(), attempts); }
    model::run_credential_write(c, bot, version, |tx| fail_in(tx, bot.id, fail, clock, attempts, rules))
}

fn fail_in(tx: &model::FencedTransaction<'_>, bot_id: i64, fail: Fail, clock: &dyn Clock, attempts: &mut Attempts, rules: &VenueRules) -> Result<TickOutcome, EngineError> {
    let outcome = handle_failure_inner(tx, bot_id, fail, clock, attempts, rules)?;
    if matches!(outcome, TickOutcome::Rescheduled) {
        placement::defer_failure(tx, &model::load_bot(tx, bot_id)?, clock.now())?;
    }
    Ok(outcome)
}

/// D-KUCOIN-ZERO-FILL-FUNDS: a settled order the venue refused with `errors` fails the bot exactly as a placement it rejected
/// with them does (place's Sent::Rejected, whose failed row is already written): retrying with the row's explanation, the
/// kind's mail budget (insufficient_funds shares Bot::Fundable's once-a-day end_of_funds budget), in the caller's transaction.
pub(crate) fn order_refused(tx: &model::FencedTransaction<'_>, bot_id: i64, errors: Vec<String>, rules: &VenueRules, now: DateTime<Utc>) -> Result<(), EngineError> {
    let fail = Fail::General { message: to_sentence(&errors), errors, failed_row: true };
    fail_in(tx, bot_id, fail, &super::FixedClock(now), &mut Attempts::default(), rules).map(|_| ())
}

fn handle_failure_inner(c: &model::FencedTransaction<'_>, bot_id: i64, fail: Fail, clock: &dyn Clock, attempts: &mut Attempts, rules: &VenueRules) -> Result<TickOutcome, EngineError> {
    let now = clock.now();
    if !model::transition_working(c, bot_id, BotStatus::Retrying, now)? { return Ok(TickOutcome::Skipped); }
    match fail {
        Fail::Preflight(message) => {
            *attempts = Attempts::default();
            record_failure(c, bot_id, Some("transient"))?;
            model::log_activity(c, bot_id, "execution_failed", Level::Error, json!({"error": message}), now)?;
            Ok(TickOutcome::Rescheduled)
        }
        Fail::CredentialsChanged => Ok(TickOutcome::Skipped),
        // `rescue TransientNetworkError, RateLimitedError`: :transient is recorded, then retry_on counts per handler.
        Fail::Transient(m) => {
            record_failure(c, bot_id, Some("transient"))?;
            attempts.transient += 1;
            if attempts.transient < MAX_ATTEMPTS { return Ok(TickOutcome::RetryAfter(retry_wait(attempts.transient, false))); }
            *attempts = Attempts::default();
            model::log_activity(c, bot_id, "execution_retrying", Level::Info, json!({ "error": m, "transient_exhausted": true }), now)?;
            Ok(TickOutcome::Rescheduled)
        }
        Fail::RateLimited(m) => {
            record_failure(c, bot_id, Some("transient"))?;
            attempts.rate += 1;
            if attempts.rate < MAX_ATTEMPTS { return Ok(TickOutcome::RetryAfter(retry_wait(attempts.rate, true))); }
            *attempts = Attempts::default();
            let kind = rules.failure_kind(std::slice::from_ref(&m));
            // One transaction: the budget, the mail it owes and the log line, or none of them.
            let tx = c;
            record_notified_failure(tx, bot_id, kind, &m, Exit::Exhausted, clock)?;
            model::log_activity(tx, bot_id, "execution_failed", Level::Error, json!({ "error": m, "kind": kind, "rate_limited_exhausted": true }), now)?;
            Ok(TickOutcome::Rescheduled)
        }
        Fail::PlacementSafe(m) => {
            *attempts = Attempts::default(); // the retry chain ends here: the next run is a fresh job
            record_failure(c, bot_id, Some("transient"))?;
            model::log_activity(c, bot_id, "execution_retrying", Level::Info, json!({ "error": m, "placement_transient": true }), now)?;
            Ok(TickOutcome::Rescheduled)
        }
        // The unresolved-order outcome (an intent's, below): nothing placed, no failure counted, one line per row.
        Fail::Unreconciled(tx_id, why) => {
            placement::log_once(&format!("{}{tx_id}", super::reconcile::UNRESOLVED), &format!(
                "[engine] bot {bot_id}: KuCoin order of transaction {tx_id}: {why}; this bot places nothing until it is settled. \
                 If KuCoin no longer serves it, run `deltabadger reconcile-order {tx_id} --evidence <file>`"));
            Ok(TickOutcome::AwaitingReconciliation)
        }
        Fail::Ambiguous(m) => {
            *attempts = Attempts::default();
            record_failure(c, bot_id, None)?;
            model::log_activity(c, bot_id, "placement_ambiguous", Level::Warning, json!({ "error": m }), now)?;
            Ok(TickOutcome::AwaitingReconciliation)
        }
        Fail::TransientAfterAction => {
            *attempts = Attempts::default();
            record_failure(c, bot_id, Some("transient"))?;
            Ok(TickOutcome::Rescheduled)
        }
        Fail::General { message, errors, failed_row } => {
            *attempts = Attempts::default();
            let kind = rules.failure_kind(if errors.is_empty() { std::slice::from_ref(&message) } else { &errors });
            // One transaction: the budget, the stop where there is one, the mail owed and the log lines, or none of them.
            // A failure in the middle leaves the bot as the tick found it: nothing spent, nothing owed, not stopped.
            let tx = c;
            let prior=model::load_bot(tx,bot_id)?;
            let state=model::Produced::new((),model::CredentialVersion::from_stamp(&prior.transient["rust_failure_origin"]));
            let previous=if state.current_for(&tx.producer_version()).is_fresh(){prior.last_failure_kind()}else{None};
            let blocking = kind.is_some_and(|k| BLOCKING_KINDS.contains(&k) && previous.as_deref() == Some(k));
            record_notified_failure(tx, bot_id, kind, &message, if blocking { Exit::Blocking } else { Exit::Recoverable }, clock)?;
            if !failed_row {
                model::log_activity(tx, bot_id, "execution_failed", Level::Error, json!({ "error": message, "kind": kind }), now)?;
            }
            if let (true, Some(kind)) = (blocking, kind) {
                // stop_for_blocking_failure: Bot::StopJob, then notify_stopped_by_error.
                stop_owing_mail(tx, bot_id, &format!("bot.status.stopped_by_error.{kind}"), Some((notice::STOPPED, notice::stopped_marker(&message, now))), now)?;
                    return Ok(TickOutcome::Stopped);
            }
            Ok(TickOutcome::Rescheduled)
        }
    }
}

/// Bot::ActionJob's closed path: `update!(waiting_for_market_open: true)`, which saves nothing (and
/// moves no updated_at) when the key already holds true; `market_closed` with next_market_open_at; the next run at next_open.
/// No sweep, no last_action_job_at, no status change, no price.
fn park(c: &model::FencedTransaction<'_>, bot: &model::Bot, next_open: DateTime<Utc>, details: String, now: DateTime<Utc>) -> Result<TickOutcome, EngineError> {
    if bot.transient.get("waiting_for_market_open") != Some(&json!(true)) {
        model::update_transient(c, bot.id, &[("waiting_for_market_open", json!(true))], now)?;
    }
    model::log_activity(c, bot.id, "market_closed", Level::Info, json!({ "next_market_open_at": details }), now)?;
    Ok(TickOutcome::MarketClosed { until: next_open, producer:c.producer_version() })
}

/// Bot::Composition::OrderSetter#own_transactions: IDs strictly after the inherited cutoff.
/// Capture emptiness before execution, then require all own rows to be skipped before notifying.
fn own_rows(c: &Connection, bot: &model::Bot) -> Result<Vec<(i64,i64)>, EngineError> {
    let cutoff = model::merged_history_cutoff(c, bot)?;
    let mut s = c.prepare("SELECT id,status FROM transactions WHERE bot_id=?1 AND (?2 IS NULL OR id>?2) ORDER BY id")?;
    let rows = s.query_map(params![bot.id,cutoff], |r|Ok((r.get(0)?,r.get(1)?)))?.collect::<Result<Vec<_>,_>>()?;
    Ok(rows)
}
