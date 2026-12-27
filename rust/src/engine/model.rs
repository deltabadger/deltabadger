//! The engine's rows, read and written exactly as 2.x reads and writes them.
use super::schedule::Interval;
use super::EngineError;
use super::conditions::{Rule, Support};
use crate::codec::{format_time, parse_time};
use crate::crypto::{Cipher, Credentials};
use crate::enums::{BotStatus, BOT_WORKING};
use crate::v2::{from_sql, BigDec, Num};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct Bot {
    pub id: i64, pub user_id: i64, pub exchange_id: i64, pub status: BotStatus, pub bot_type: String,
    pub settings: Value, pub transient: Value,
    started_at: Option<String>, settings_changed_at: Option<String>, pub restatement_generation: i64,
    /// Bot::LimitOrderable#limit_orders_locked?: a bot on Hyperliquid (spot has no market order) places limits only.
    limit_locked: bool,
    /// A key holder's account (`key_holder`, #710); None on a bot row (its account is its membership's).
    holder: Option<crate::identity::Account>,
}

/// Captured before any intervening tick work, never from the row at claim time. The counters also
/// distinguish resumes and successive jobs at identical timestamps. Rust-only: 2.x #526
/// uses timestamps, which cannot distinguish a same-timestamp restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunIdentity {
    bot_type: String,
    generation: i64,
    tick: i64,
    started: Option<i64>,
    last_action: Option<i64>,
}

impl RunIdentity {
    pub fn to_json(&self) -> Value {
        serde_json::json!({"bot_type":self.bot_type, "generation":self.generation, "tick":self.tick,
            "started":self.started, "last_action":self.last_action})
    }
    /// Persisted Rust order attribution: generation, tick, and UTC timestamps.
    pub fn order_json(&self) -> Value {
        let time = |us: Option<i64>| us.and_then(DateTime::<Utc>::from_timestamp_micros)
            .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true));
        serde_json::json!([self.generation, self.tick, time(self.started), time(self.last_action)])
    }
    pub fn from_json(v: &Value) -> Option<Self> {
        let time = |key: &str| { let value = v.get(key)?; if value.is_null() { Some(None) } else { value.as_i64().map(Some) } };
        Some(Self { bot_type:v.get("bot_type")?.as_str()?.into(), generation:v.get("generation")?.as_i64()?,
            tick:v.get("tick")?.as_i64()?, started:time("started")?, last_action:time("last_action")? })
    }
}

impl Bot {
    /// No bot: the user's trading key on `exchange_id`, for what reads a key as a bot on that venue would (the venue
    /// `engine::run::venue_for_key` builds for an API cancel by exchange order id). Never stored, never ticked.
    /// A key holder's account (`key_holder`); None on a bot row.
    pub(crate) fn holder(&self) -> Option<&crate::identity::Account> { self.holder.as_ref() }
    pub(crate) fn key_holder(account: crate::identity::Account) -> Self {
        Self { id: 0, user_id: account.user_id, exchange_id: account.exchange_id, status: BotStatus::Stopped, bot_type: String::new(), settings: Value::Null, transient: Value::Null,
               started_at: None, settings_changed_at: None, restatement_generation: 0, limit_locked: false, holder: Some(account) }
    }
    pub fn run_generation(&self) -> i64 { self.transient["run_generation"].as_i64().unwrap_or(0) }
    /// Bumped by a web write that adds to the bot's order history (web::bot::csv's import), never by a stop or a start: an
    /// operation leg sized from the holdings before it is fenced (placement::begin_checked).
    pub fn history_generation(&self) -> i64 { self.transient[HISTORY_GENERATION].as_i64().unwrap_or(0) }
    pub fn tick_generation(&self) -> i64 { self.transient["tick_generation"].as_i64().unwrap_or(0) }
    pub fn run_identity(&self) -> Result<RunIdentity, EngineError> {
        Ok(RunIdentity { bot_type: self.bot_type.clone(), generation: self.run_generation(),
            tick: self.tick_generation(), started: self.started_at_us()?, last_action: self.last_action_job_at_us()? })
    }
}

/// transient_data's history counter (Bot::history_generation). Rust-only.
pub const HISTORY_GENERATION: &str = "rust_history_generation";

pub fn owns_identity(c: &Connection, id: i64, identity: &RunIdentity) -> Result<bool, EngineError> {
    let current = load_bot(c, id)?;
    Ok(BOT_WORKING.contains(&current.status) && current.run_identity()? == *identity)
}
pub fn require_run(c: &Connection, bot: &Bot) -> Result<(), EngineError> {
    if owns_identity(c, bot.id, &bot.run_identity()?)? { Ok(()) } else { Err(EngineError::RunFenced) }
}
pub fn run_write<T>(c: &Connection, bot: &Bot, work: impl FnOnce(&Connection) -> Result<T, EngineError>) -> Result<T, EngineError> {
    locked(c, |tx| { require_run(tx, bot)?; work(tx) })
}
pub fn run_credential_write<T>(c: &Connection, bot: &Bot, version: &Option<CredentialVersion>, work: impl FnOnce(&FencedTransaction<'_>) -> Result<T, EngineError>) -> Result<T, EngineError> {
    credential_write(c, version, |tx| { require_run(tx, bot)?; work(tx) })
}

pub fn transition_owned(c: &Connection, bot: &Bot, status: BotStatus, now: DateTime<Utc>) -> Result<(), EngineError> {
    run_write(c, bot, |tx| {
        if status == BotStatus::Executing && !matches!(load_bot(tx, bot.id)?.status, BotStatus::Scheduled | BotStatus::Retrying) {
            return Err(EngineError::RunFenced);
        }
        transition_working(tx, bot.id, status, now)?;
        Ok(())
    })
}

fn data(e: impl std::fmt::Debug) -> EngineError { EngineError::Data(format!("{e:?}")) }
fn us(s: Option<&str>) -> Result<Option<i64>, EngineError> {
    s.map(|s| parse_time(s).map(|t| t.timestamp_micros()).map_err(data)).transpose()
}
fn json_col(s: String) -> Result<Value, EngineError> { serde_json::from_str(&s).map_err(data) }
pub fn working_list() -> String { BOT_WORKING.iter().map(|s| (*s as i64).to_string()).collect::<Vec<_>>().join(",") }

pub fn load_bot(c: &Connection, id: i64) -> Result<Bot, EngineError> {
    let row = c.query_row(
        "SELECT id, user_id, exchange_id, status, type, settings, transient_data, started_at, settings_changed_at, restatement_generation,
                EXISTS(SELECT 1 FROM exchanges e WHERE e.id = bots.exchange_id AND e.type = 'Exchanges::Hyperliquid') FROM bots WHERE id = ?1",
        [id],
        |r| Ok(((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, i64>(3)?, r.get::<_, Option<String>>(4)?,
                r.get::<_, String>(5)?, r.get::<_, String>(6)?, r.get::<_, Option<String>>(7)?, r.get::<_, Option<String>>(8)?, r.get::<_, i64>(9)?), r.get::<_, bool>(10)?)),
    )?;
    let ((id, user, exchange, status, ty, settings, transient, started, changed, restated), limit_locked) = row;
    let settings=json_col(settings)?; let transient=json_col(transient)?;
    Ok(Bot {
        id, user_id: user.unwrap_or(0), exchange_id: exchange.unwrap_or(0),
        status: BotStatus::from_i64(status).ok_or_else(|| EngineError::Data(format!("bot {id}: status {status}")))?,
        bot_type: ty.unwrap_or_default(), settings, transient,
        started_at: started, settings_changed_at: changed, restatement_generation: restated, limit_locked, holder: None,
    })
}

impl Bot {
    /// R9c: loading preserves damaged data; money/schedule accessors parse on use.
    pub fn started_at_us(&self) -> Result<Option<i64>, EngineError> { us(self.started_at.as_deref()) }
    pub fn settings_changed_at_us(&self) -> Result<Option<i64>, EngineError> { us(self.settings_changed_at.as_deref()) }
    pub fn validate_times(&self) -> Result<(), EngineError> {
        self.started_at_us()?;
        self.settings_changed_at_us()?;
        crate::codec::validate_bot_times(&self.settings, &self.transient).map_err(data)
    }

    /// Bots::DcaIndex settings, read by the one codec (composition.rs).
    pub fn index_type(&self) -> Option<&str> { super::composition::index_type(self.settings.as_object()) }
    pub fn index_category_id(&self) -> Option<&str> { super::composition::index_category_id(self.settings.as_object()) }
    pub fn index_external_id(&self) -> &str { super::composition::external_id(self.settings.as_object()) }
    pub fn num_coins(&self) -> Option<i64> { super::composition::num_coins(self.settings.as_object()) }
    pub fn hold_all(&self) -> bool { super::composition::hold_all(self.settings.as_object()) }
    pub fn allocation_flattening(&self) -> Option<f64> { super::composition::flattening(self.settings.as_object()) }

    pub fn interval(&self) -> Option<Interval> { self.settings.get("interval")?.as_str().and_then(Interval::parse) }
    // Float views below are for 2.x's explicitly floating interval-duration calculations.
    pub fn quote_amount(&self) -> Option<f64> { self.settings.get("quote_amount")?.as_f64() }
    pub fn quote_amount_num(&self) -> Result<Num, EngineError> {
        super::accounting::setting_num(self.settings.get("quote_amount").ok_or_else(||data("quote_amount missing"))?)
    }
    pub fn effective_quote_amount_num(&self) -> Result<Num, EngineError> {
        if self.settings.get("smart_intervaled") == Some(&Value::Bool(true)) {
            if let Some(value) = self.settings.get("smart_interval_quote_amount").filter(|v|v.is_number()) {
                return super::accounting::setting_num(value);
            }
        }
        self.quote_amount_num()
    }
    /// Bot::SmartIntervalable: `smart_intervaled?` is `== true`; the split amount must be a JSON number. A string
    /// makes 2.x's `effective_quote_amount * intervals` raise TypeError, so eligibility refuses it (never traded).
    pub fn smart_quote_amount(&self) -> Option<f64> {
        if self.settings.get("smart_intervaled") != Some(&Value::Bool(true)) || self.quote_amount().is_none() { return None; }
        self.settings.get("smart_interval_quote_amount")?.as_f64()
    }
    /// Bot::LimitOrderable#limit_ordered?: `limit_orders_locked? || limit_ordered == true`.
    pub fn limit_ordered(&self) -> bool { self.limit_locked || self.settings.get("limit_ordered") == Some(&Value::Bool(true)) }
    /// Bot::LimitOrderable: `limit_ordered?` as above; #limit_order_pcnt_distance_decimal is 0.001 for a blank
    /// value, else `.to_d`. None on a limit bot = a shape this build does not read as a number: eligibility refuses it.
    pub fn limit_distance(&self) -> Option<BigDec> {
        if !self.limit_ordered() { return None; }
        match self.settings.get("limit_order_pcnt_distance") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => BigDec::parse("0.001").ok(),
            Some(Value::String(s)) if s.trim().is_empty() => BigDec::parse("0.001").ok(),
            Some(Value::Array(a)) if a.is_empty() => BigDec::parse("0.001").ok(),
            Some(Value::Object(o)) if o.is_empty() => BigDec::parse("0.001").ok(),
            Some(Value::Number(n)) => match n.as_i64() { Some(i) => Some(BigDec::from_i64(i)), None => BigDec::from_f64(n.as_f64()?).ok() },
            Some(Value::String(s)) => BigDec::parse(s).ok(),
            Some(_) => None,
        }
    }
    pub fn asset_ids(&self) -> Vec<i64> {
        // Bots::Signal has one pair, settings.base_asset_id (its #ticker is the one ticker set_tickers wrote).
        if self.bot_type == SIGNAL_TYPE { return self.settings.get("base_asset_id").and_then(Value::as_i64).into_iter().collect(); }
        self.settings.get("allocations").and_then(Value::as_object).map(|m| m.keys().filter_map(|k| k.parse().ok()).collect()).unwrap_or_default()
    }
    pub fn quote_asset_id(&self) -> Option<i64> { self.settings.get("quote_asset_id")?.as_i64() }
    /// settings.allocations as Bots::DcaMultiAsset#derive_composition reads it: (asset id, weight) in the stored order (the
    /// JSON column keeps it). None when a key is not an id or a weight is not a JSON number (2.x's sliders store Floats):
    /// eligibility refuses it.
    pub fn allocations(&self) -> Option<Vec<(i64, f64)>> { super::composition::allocations(self.settings.as_object()) }
    /// Bots::DcaMultiAsset#weighting: `super.presence || 'manual'`. A non-string is returned as its JSON, never "manual".
    pub fn weighting(&self) -> String { super::composition::weighting(self.settings.as_object()) }
    /// Bot::Reversible#selling?: `direction` reads "buying" when absent or blank.
    pub fn selling(&self) -> bool { self.settings.get("direction").and_then(Value::as_str) == Some("selling") }
    pub fn kind(&self) -> crate::web::bot::Kind { crate::web::bot::Kind::of(&self.bot_type) }
    /// What this build does with the bot's `rule` on that side, as its settings hold it (conditions::support).
    pub fn support(&self, rule: Rule, selling: bool) -> Support { super::conditions::stored_support(&self.bot_type, &self.settings, rule, selling) }
    /// What a selling bot's tick sells (Bots::DcaMultiAsset#execute_action while selling): `Some(base)` for "sell N base"
    /// (Bot::Reversible#sell_base_amount_per_tick: the Smart Intervals split while it applies, else sell_amount, else 0), or
    /// `None` and the quote to sell for ("sell for N quote": sell_quote_amount, else 0). Never the frozen buy carry.
    pub fn sell_amounts(&self) -> (Option<BigDec>, BigDec) {
        let s = self.settings.as_object().cloned().unwrap_or_default();
        let read = |k: &str| s.get(k).filter(|v| !v.is_null() && v.as_str().is_none_or(|t| !t.trim().is_empty())).and_then(super::schedule::to_d);
        let base = super::schedule::one_asset(&s) && s.get("sell_denomination").and_then(Value::as_str).filter(|d| !d.trim().is_empty()) == Some("base");
        if !base { return (None, read("sell_quote_amount").unwrap_or_else(BigDec::zero)); }
        let amount = read("sell_amount");
        let split = (self.settings.get("smart_intervaled") == Some(&Value::Bool(true)) && amount.as_ref().is_some_and(BigDec::is_positive))
            .then(|| read("smart_interval_base_amount")).flatten();
        (Some(split.or(amount).unwrap_or_else(BigDec::zero)), BigDec::zero())
    }
    /// effective_interval_duration whichever way the bot trades: the sell cadence while selling (schedule::sell_effective),
    /// else the buy interval and its quote split. None without the settings a schedule needs (no interval; a buyer with no
    /// amount). Every scheduling path reads this one function.
    pub fn effective(&self) -> Option<super::schedule::Effective> {
        if let Some(sell) = self.settings.as_object().and_then(super::schedule::sell_effective) { return Some(sell); }
        Some(super::schedule::effective(self.interval()?, self.quote_amount()?, self.smart_quote_amount()))
    }
    /// Bot::QuoteAmountLimitable#quote_amount_limited?: `== true`, on a kind this build runs the cap for (conditions::support;
    /// D-IDX-CAP: an index bot too, where 2.x's DcaIndex lacks the concern).
    pub fn quote_amount_limited(&self) -> bool { self.support(Rule::Cap, false) == Support::Implemented && self.settings.get("quote_amount_limited") == Some(&Value::Bool(true)) }
    /// The cap as #quote_amount_available_before_limit_reached reads it, as the 2.x Integer or Float the settings JSON holds;
    /// None when the limit is off. A stored nil or false reads as Integer 1000 (after_initialize: `quote_amount_limit ||= 1000`).
    /// Err for anything else that is not a JSON number (a blank string is Float::INFINITY in 2.x, other strings raise there):
    /// eligibility refuses it.
    pub fn quote_amount_limit(&self) -> Result<Option<Num>, String> {
        if !self.quote_amount_limited() { return Ok(None); }
        match self.settings.get("quote_amount_limit") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(Some(Num::Int(1000))),
            Some(Value::Number(n)) => match (n.as_i64(), n.as_f64()) {
                (Some(i), _) => Ok(Some(Num::Int(i))),
                (None, Some(f)) if f.is_finite() => Ok(Some(Num::Float(f))),
                _ => Err(format!("quote_amount_limit {n} is not a number")),
            },
            Some(other) => Err(format!("quote_amount_limit {other} is not a number")),
        }
    }
    /// transient_data.quote_amount_limit_enabled_at (`Time.zone.parse` of what Time#as_json wrote), in µs. None when unset:
    /// 2.x's `created_at >= NULL` then counts nothing, and the whole cap is available.
    pub fn quote_amount_limit_enabled_at_us(&self) -> Result<Option<i64>, String> {
        crate::codec::optional_time(self.transient.get("quote_amount_limit_enabled_at"))
            .map(|at|at.map(|at|at.timestamp_micros())).map_err(|e|format!("quote_amount_limit_enabled_at: {e:?}"))
    }
    /// Bot::BaseAmountLimitable#base_amount_limited? as Bots::DcaMultiAsset gates it (`one_asset? && super`): `== true`, on a
    /// one-asset bot that sells, on a kind this build runs the cap's sell side for (conditions::support: not an index bot).
    pub fn base_amount_limited(&self) -> bool {
        self.support(Rule::Cap, true) == Support::Implemented && self.selling()
            && self.settings.as_object().is_some_and(super::schedule::one_asset) && self.settings.get("base_amount_limited") == Some(&Value::Bool(true))
    }
    /// The base cap as #base_amount_available_before_limit_reached reads it, the settings JSON's Integer or Float; None when it
    /// is off or blank (Float::INFINITY: nil, false, an empty or blank value). Err for any other value (a string 2.x would
    /// read through String#to_d): refused.
    pub fn base_amount_limit(&self) -> Result<Option<Num>, String> {
        if !self.base_amount_limited() { return Ok(None); }
        match self.settings.get("base_amount_limit") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(None),
            Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
            Some(Value::Array(a)) if a.is_empty() => Ok(None),
            Some(Value::Object(o)) if o.is_empty() => Ok(None),
            Some(Value::Number(n)) => match (n.as_i64(), n.as_f64()) {
                (Some(i), _) => Ok(Some(Num::Int(i))),
                (None, Some(f)) if f.is_finite() => Ok(Some(Num::Float(f))),
                _ => Err(format!("base_amount_limit {n} is not a number")),
            },
            Some(other) => Err(format!("base_amount_limit {other} is not a number")),
        }
    }
    /// transient_data.base_amount_limit_enabled_at, in µs; None when unset (`created_at >= NULL` counts nothing).
    pub fn base_amount_limit_enabled_at_us(&self) -> Result<Option<i64>, String> {
        crate::codec::optional_time(self.transient.get("base_amount_limit_enabled_at"))
            .map(|at|at.map(|at|at.timestamp_micros())).map_err(|e|format!("base_amount_limit_enabled_at: {e:?}"))
    }
    /// Bot::Composition::OrderSetter::MERGED_HISTORY_KEY: a merge left inherited rows (Bot::Merge).
    /// Bot::Accountable#missed_quote_amount: `value.present? ? value.to_d : 0`.
    pub fn missed_quote_amount(&self) -> Result<BigDec, EngineError> {
        match self.transient.get("missed_quote_amount") {
            None | Some(Value::Null) => Ok(BigDec::zero()),
            Some(Value::String(s)) if s.trim().is_empty() => Ok(BigDec::zero()),
            Some(Value::String(s)) => BigDec::parse(s).map_err(data),
            Some(Value::Number(n)) => match n.as_i64() {
                Some(i) => Ok(BigDec::from_i64(i)),
                None => BigDec::from_f64(n.as_f64().unwrap()).map_err(data),
            },
            Some(other) => Err(EngineError::Data(format!("missed_quote_amount {other}"))),
        }
    }
    /// transient_data.rust_defer_until (placement::defer_to_next_checkpoint): `{"until": RFC 3339, "schedule": schedule_key}`,
    /// no tick before `until` (in µs) while the bot's schedule is still `schedule`.
    pub fn rust_defer(&self) -> Result<Option<(i64, String)>, EngineError> {
        match self.transient.get("rust_defer_until") {
            None => Ok(None),
            // No writer stores a null marker (placement::remove_wait removes the key): null is damage, never absence.
            Some(Value::Null) => Err(data("null defer marker")),
            Some(v) => {
                let at=crate::codec::optional_time(v.get("until")).map_err(data)?.ok_or_else(||data("missing defer timestamp"))?;
                let schedule=v["schedule"].as_str().ok_or_else(||data("missing defer schedule"))?;
                Ok(Some((at.timestamp_micros(),schedule.to_string())))
            }
        }
    }
    /// Tests only: `rust_defer`'s time.
    pub fn rust_defer_until_us(&self) -> Result<Option<i64>, EngineError> { Ok(self.rust_defer()?.map(|(t, _)| t)) }
    /// What the bot's checkpoints are computed from: its start (a fresh start moves it) and its effective interval.
    pub fn schedule_key(&self) -> Result<Option<String>, EngineError> {
        let (Some(anchor), Some(eff)) = (self.started_at_us()?, self.effective()) else { return Ok(None) };
        let key = format!("{anchor}/{eff:?}");
        // Preserve legacy waits until an actual Start changes their generation.
        Ok(Some(if self.run_generation() == 0 { key } else { format!("{}/{key}", self.run_generation()) }))
    }
    /// What an amount-limit stop is counted under: the bot's start (a fresh start moves it) and its limit settings. A count
    /// whose key no longer matches lost its cause (the user started the bot afresh, or changed or switched off the limit).
    pub fn amount_limit_key(&self) -> Result<String, EngineError> {
        Ok(serde_json::json!([self.started_at_us()?, self.settings.get("quote_amount_limited"), self.settings.get("quote_amount_limit")]).to_string())
    }
    /// `amount_limit_key` for the base cap (slice 6d): its start, its switch, its limit and when it was switched on, so editing
    /// the cap, or switching it off and on, is a new cause. Also D-6D-2's mail dedupe (`amount_limit::STOP_MAILED`).
    pub fn base_amount_limit_key(&self) -> Result<String, EngineError> {
        Ok(serde_json::json!([self.started_at_us()?, self.settings.get("base_amount_limited"), self.settings.get("base_amount_limit"),
                              self.transient.get("base_amount_limit_enabled_at")]).to_string())
    }
    /// The key a cap's stops are counted under.
    pub fn cap_key(&self, cap: super::amount_limit::Cap) -> Result<String, EngineError> {
        match cap { super::amount_limit::Cap::Quote => self.amount_limit_key(), super::amount_limit::Cap::Base => self.base_amount_limit_key() }
    }
    /// Which cap a pending count is for: its `kind`, a legacy count (no kind) the quote cap's.
    pub fn pending_amount_limit_cap(&self) -> super::amount_limit::Cap {
        let kind = self.transient.get("rust_amount_limit_stops_pending").and_then(|v| v.get("kind")).and_then(Value::as_str);
        if kind == Some("base") { super::amount_limit::Cap::Base } else { super::amount_limit::Cap::Quote }
    }
    /// transient_data.rust_amount_limit_stops_pending: its count, and whether it still applies: counted under this bot's current
    /// key, and no continue start pending (`rust_continue_start`): the user's resume overrides a stop counted before it, which
    /// 2.x would already have run, and a plain resume keeps the key. A count that raced the resume inside one tick is
    /// discarded too (the safe direction for a resume the user asked for).
    pub fn pending_amount_limit_stops(&self) -> Result<Option<(i64, bool)>, EngineError> {
        let Some(v) = self.transient.get("rust_amount_limit_stops_pending").filter(|v| !v.is_null()) else { return Ok(None) };
        let continued = self.transient.get("rust_continue_start").is_some();
        Ok(Some((v["count"].as_i64().unwrap_or(0), !continued && v["key"].as_str() == Some(self.cap_key(self.pending_amount_limit_cap())?.as_str()))))
    }
    /// transient_data.rust_signal_calls: the webhook calls waiting for this engine, oldest first (the hook appends). Absent is
    /// none; anything but an array of `{source, signal_id, triggered_at}` is refused, never read as none.
    pub fn signal_calls(&self) -> Result<Vec<SignalCall>, EngineError> {
        let Some(v) = self.transient.get(SIGNAL_CALLS_KEY) else { return Ok(vec![]) };
        let bad = || EngineError::Data(format!("bot {}: unreadable {SIGNAL_CALLS_KEY}", self.id));
        v.as_array().ok_or_else(bad)?.iter().map(|c| Ok(SignalCall {
            source: c.get("source").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or_else(bad)?.to_string(),
            signal_id: c.get("signal_id").and_then(Value::as_i64).ok_or_else(bad)?,
            triggered_at: crate::codec::optional_time(c.get("triggered_at")).map_err(|_| bad())?.ok_or_else(bad)?,
        })).collect()
    }
    pub fn rust_placement(&self) -> Option<Value> { self.transient.get("rust_placement").filter(|v| !v.is_null()).cloned() }
    pub fn last_failure_kind(&self) -> Option<String> { self.transient.get("last_failure_kind")?.as_str().map(str::to_string) }
    pub fn last_action_job_at_us(&self) -> Result<Option<i64>, EngineError> {
        crate::codec::optional_time(self.transient.get("last_action_job_at"))
            .map(|at|at.map(|at|at.timestamp_micros())).map_err(data)
    }
    /// Bot::Accountable#carry_window_marks.compact.max, with the started_at Bot::PriceLimitable decorates (condition_started_us).
    pub fn calc_since_us(&self) -> Result<Option<i64>, EngineError> {
        Ok([self.condition_started_us()?, self.settings_changed_at_us()?].into_iter().flatten().max())
    }
    /// Bot::PriceLimitable's (and its three siblings') `started_at` decorator on the active side (accounting::condition_started_at).
    /// The schedule's grid keeps the raw started_at.
    pub fn condition_started_us(&self) -> Result<Option<i64>, EngineError> {
        let settings = self.settings.as_object().cloned().unwrap_or_default();
        let transient = self.transient.as_object().cloned().unwrap_or_default();
        super::accounting::condition_started_at(self.kind(), &settings, &transient, self.started_at_us()?, self.selling())
    }
    /// The active side's price rule (Bot::PriceLimitable#active_price_limited?), None when it is off or not one this build
    /// runs on the bot's kind (conditions::support: eligibility refuses those it does not implement). Err: a stored value
    /// 2.x would raise on (eligibility refuses it).
    pub fn price_rule(&self, selling: bool) -> Result<Option<PriceRule>, String> {
        if self.support(Rule::Price, selling) != Support::Implemented { return Ok(None); }
        let prefix = if selling { "sell_price_limit" } else { "price_limit" };
        let get = |k: &str| self.settings.get(format!("{prefix}{k}").as_str()).filter(|v| !v.is_null());
        if get("ed") != Some(&Value::Bool(true)) { return Ok(None); }
        // The buy side's defaults are `||=` (after_initialize: nil and false take them); the sell side's `nil?` read-time fallbacks.
        let unset = |v: Option<&Value>| v.is_none() || (!selling && v == Some(&Value::Bool(false)));
        let num = |k: &str, default: i64| -> Result<Num, String> {
            let v = get(k);
            if unset(v) { return Ok(Num::Int(default)); }
            match v {
                Some(Value::Number(n)) => match n.as_i64() { Some(i) => Ok(Num::Int(i)), None => n.as_f64().filter(|f| f.is_finite()).map(Num::Float).ok_or_else(|| format!("{prefix}{k} {n} is not a number")) },
                Some(other) => Err(format!("{prefix}{k} {other} is not a number")),
                None => Ok(Num::Int(default)),
            }
        };
        let text = |k: &str, default: &str| -> Option<String> { let v = get(k); if unset(v) { Some(default.into()) } else { v.and_then(Value::as_str).map(str::to_string) } };
        let action = super::conditions::action(&self.settings, prefix);
        // `find_by(id:)` casts the stored id: a JSON integer, or a string ActiveRecord reads as one (else no ticker: id 0).
        let ticker_id = match get("_in_ticker_id") {
            None | Some(Value::Bool(false)) => None,
            Some(Value::String(s)) if s.trim().is_empty() => None,
            Some(Value::Number(n)) => Some(n.as_i64().unwrap_or(0)),
            Some(Value::String(s)) => Some(s.trim().parse().unwrap_or(0)),
            Some(_) => Some(0),
        };
        let met_at = crate::codec::optional_time(self.transient.get(format!("{prefix}_condition_met_at").as_str()))
            .map_err(|e| format!("{prefix}_condition_met_at: {e:?}"))?.map(|t| t.timestamp_micros());
        Ok(Some(PriceRule {
            prefix, limit: num("", 1_000_000)?, lower: num("_range_lower_bound", 0)?, upper: num("_range_upper_bound", 1_000_000)?,
            after: text("_timing_condition", "while").as_deref() == Some("after"),
            value_condition: text("_value_condition", if selling { "above" } else { "below" }),
            ticker_id, action, met_at_us: met_at,
        }))
    }
    /// One implemented trigger, with 2.x's side-specific defaults and validated values.
    pub fn condition_rule(&self, kind: Rule, selling: bool) -> Result<Option<super::conditions::ConditionRule>, String> {
        super::conditions::read_rule(self, kind, selling)
    }
}

pub const SIGNAL_TYPE: &str = "Bots::Signal";
/// The trigger rules' switches, both sides.
pub const CONDITION_FLAGS: [&str; 8] = ["price_limited", "price_drop_limited", "moving_average_limited", "indicator_limited",
    "sell_price_limited", "sell_price_drop_limited", "sell_moving_average_limited", "sell_indicator_limited"];
/// A Rust-only key (outside the parity snapshots, written with json_set, updated_at left alone, like rust_placement).
pub const SIGNAL_CALLS_KEY: &str = "rust_signal_calls";

/// One webhook call a signal bot's hook accepted (the arguments of Bot::SignalJob): which rule, and when it arrived. `source`
/// names it once: "hook:<uuid>" for a call the hook took, "v2:<active_job_id>" for a job imported at takeover.
#[derive(Debug, Clone, PartialEq)]
pub struct SignalCall { pub source: String, pub signal_id: i64, pub triggered_at: DateTime<Utc> }

impl SignalCall {
    pub fn to_json(&self) -> Value {
        serde_json::json!({ "source": self.source, "signal_id": self.signal_id,
                            "triggered_at": self.triggered_at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true) })
    }
}

/// Appends `call` to the bot's waiting calls (the hook's write, and the tests'). In the caller's transaction, else its own.
pub fn append_signal_call(c: &Connection, bot_id: i64, call: &SignalCall) -> Result<(), EngineError> {
    locked(c, |c| {
        let mut calls: Vec<Value> = load_bot(c, bot_id)?.signal_calls()?.iter().map(SignalCall::to_json).collect();
        calls.push(call.to_json());
        set_signal_calls(c, bot_id, &calls)
    })
}

/// Removes the call named `source`, the key itself with the last one. In the caller's transaction (the one that commits the
/// call's intent, its row or its line).
pub fn remove_signal_call(c: &Connection, bot_id: i64, source: &str) -> Result<(), EngineError> {
    let calls: Vec<Value> = load_bot(c, bot_id)?.signal_calls()?.iter().filter(|x| x.source != source).map(SignalCall::to_json).collect();
    set_signal_calls(c, bot_id, &calls)
}

fn set_signal_calls(c: &Connection, bot_id: i64, calls: &[Value]) -> Result<(), EngineError> {
    let path = format!("$.{SIGNAL_CALLS_KEY}");
    if calls.is_empty() {
        c.execute("UPDATE bots SET transient_data = json_remove(transient_data, ?1) WHERE id = ?2", params![path, bot_id])?;
    } else {
        c.execute("UPDATE bots SET transient_data = json_set(transient_data, ?1, json(?2)) WHERE id = ?3", params![path, Value::Array(calls.to_vec()).to_string(), bot_id])?;
    }
    Ok(())
}

/// A BotSignal row (bot_signals): one rule of a signal bot.
#[derive(Debug, Clone, PartialEq)]
pub struct SignalRule {
    pub id: i64, pub bot_id: i64, pub side: crate::venue::Side,
    /// amount_type :percentage (else :fixed, in quote).
    pub percentage: bool,
    pub amount: BigDec, pub enabled: bool, pub last_triggered_at: Option<String>,
}

const SIGNAL_SELECT: &str = "SELECT id, bot_id, direction, amount_type, amount, enabled, last_triggered_at FROM bot_signals";

fn signal_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Result<SignalRule, EngineError>> {
    let id: i64 = r.get(0)?;
    let bad = |what: &str| EngineError::Data(format!("bot_signals {id}: {what}"));
    let side = match r.get::<_, i64>(2)? { 0 => Ok(crate::venue::Side::Buy), 1 => Ok(crate::venue::Side::Sell), n => Err(bad(&format!("direction {n}"))) };
    let percentage = match r.get::<_, i64>(3)? { 0 => Ok(false), 1 => Ok(true), n => Err(bad(&format!("amount_type {n}"))) };
    let amount = from_sql(r.get_ref(4)?).map_err(|e| bad(&format!("amount {e:?}"))).and_then(|a| a.ok_or_else(|| bad("amount missing")));
    Ok((|| Ok(SignalRule { id, bot_id: r.get(1).map_err(EngineError::from)?, side: side?, percentage: percentage?, amount: amount?,
                            enabled: r.get(5).map_err(EngineError::from)?, last_triggered_at: r.get(6).map_err(EngineError::from)? }))())
}

/// The bot's rules in id order (Bots::Signal#bot_signals). An unknown enum or an unreadable amount is an `Err`.
pub fn signals(c: &Connection, bot_id: i64) -> Result<Vec<SignalRule>, EngineError> {
    let mut s = c.prepare(&format!("{SIGNAL_SELECT} WHERE bot_id = ?1 ORDER BY id"))?;
    let rows = s.query_map([bot_id], signal_row)?.collect::<Result<Vec<_>, _>>()?;
    rows.into_iter().collect()
}

/// One rule by its id, None when it is gone.
pub fn signal(c: &Connection, id: i64) -> Result<Option<SignalRule>, EngineError> {
    c.query_row(&format!("{SIGNAL_SELECT} WHERE id = ?1"), [id], signal_row).optional()?.transpose()
}

/// One side's price rule as Bot::PriceLimitable reads it (after_initialize).
#[derive(Debug, Clone)]
pub struct PriceRule {
    /// "price_limit" or "sell_price_limit": the keys' prefix.
    pub prefix: &'static str,
    pub limit: Num, pub lower: Num, pub upper: Num,
    /// `timing_condition == 'after'`: once met, the rule stays met until it is switched off.
    pub after: bool,
    pub value_condition: Option<String>,
    /// The stored `*_in_ticker_id`; None: the member that sorts first by its venue code.
    pub ticker_id: Option<i64>,
    pub action: String,
    pub met_at_us: Option<i64>,
}

/// Bot::LimitCheckable#live_limit_check_type: the limit type the bot is paused on now (its newest `limit_paused` log, at or
/// after last_action_job_at), whatever its status.
pub fn condition_paused(c: &Connection, bot: &Bot) -> Result<Option<String>, EngineError> {
    let log: Option<(String, String)> = c.query_row(
        "SELECT created_at, details FROM bot_activity_logs WHERE bot_id = ?1 AND event = 'limit_paused' ORDER BY created_at DESC, id DESC LIMIT 1",
        [bot.id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    let Some((at, details)) = log else { return Ok(None) };
    let at = parse_time(&at).map_err(data)?.timestamp_micros();
    if bot.last_action_job_at_us()?.is_some_and(|last| at < last) { return Ok(None); }
    let details: Value = serde_json::from_str(&details).unwrap_or(Value::Null);
    Ok(details.get("limit_type").and_then(Value::as_str).map(str::to_string))
}

/// A waiting bot's live pause, if this engine implements that rule on its active side.
pub fn condition_paused_type(c: &Connection, bot: &Bot) -> Result<Option<Rule>, EngineError> {
    if bot.status != BotStatus::Waiting { return Ok(None); }
    Ok(condition_paused(c, bot)?.and_then(|name| super::conditions::TRIGGERS.iter().find(|(r, _)| r.limit_type() == name)
        .map(|(r, _)| *r)).filter(|r| bot.support(*r, bot.selling()) == Support::Implemented))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Ticker {
    pub id: i64, pub ticker: String,
    /// tickers.base: the venue's own code for the base (Kraken "XBT", Alpaca "BTC").
    pub base_code: String, pub quote_code: String, pub base_symbol: String, pub quote_symbol: String, pub exchange_name: String,
    pub base_asset_id: i64, pub quote_asset_id: i64, pub base_decimals: i64, pub quote_decimals: i64, pub price_decimals: i64,
    pub minimum_base_size: BigDec, pub minimum_quote_size: BigDec, pub trading_enabled: bool, pub available: bool, pub crypto: bool,
}

impl Ticker {
    /// Base, quote and price decimals as rounding scales (`v2::scale`). Out of range is a data problem eligibility refuses.
    pub fn scales(&self) -> Result<(u8, u8, u8), String> {
        let one = |name: &str, v: i64| crate::v2::scale(v).map_err(|_| format!("ticker {name} {v} (only 0..={})", crate::v2::MAX_SCALE));
        Ok((one("base_decimals", self.base_decimals)?, one("quote_decimals", self.quote_decimals)?, one("price_decimals", self.price_decimals)?))
    }
}

const TICKER_SELECT: &str = "SELECT t.id, t.ticker, b.symbol, q.symbol, e.name, t.base_asset_id, t.quote_asset_id, t.base_decimals, \
    t.quote_decimals, t.price_decimals, t.minimum_base_size, t.minimum_quote_size, t.trading_enabled, t.available, t.base, t.quote, b.category \
    FROM tickers t JOIN assets b ON b.id = t.base_asset_id JOIN assets q ON q.id = t.quote_asset_id JOIN exchanges e ON e.id = t.exchange_id";

fn ticker_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Ticker> {
    let dec = |i: usize| from_sql(r.get_ref(i)?).map_err(|e| rusqlite::Error::InvalidColumnName(format!("{e:?}")));
    Ok(Ticker {
        id: r.get(0)?, ticker: r.get(1)?, base_code: r.get(14)?, quote_code: r.get(15)?, base_symbol: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
        quote_symbol: r.get::<_, Option<String>>(3)?.unwrap_or_default(), exchange_name: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
        base_asset_id: r.get(5)?, quote_asset_id: r.get(6)?, base_decimals: r.get(7)?, quote_decimals: r.get(8)?, price_decimals: r.get(9)?,
        minimum_base_size: dec(10)?.unwrap_or_else(BigDec::zero), minimum_quote_size: dec(11)?.unwrap_or_else(BigDec::zero),
        // Ticker#available? on a NULL column is false, exactly as the placement guard reads it.
        trading_enabled: r.get::<_, Option<bool>>(12)?.unwrap_or(false), available: r.get::<_, Option<bool>>(13)?.unwrap_or(false), crypto: r.get::<_, Option<String>>(16)?.as_deref() == Some("Cryptocurrency"),
    })
}

fn one_ticker(c: &Connection, filter: &str, p: impl rusqlite::Params) -> Result<Option<Ticker>, EngineError> {
    // Cached: eligibility asks once per member of every bot, on every pass and every guarded write.
    Ok(c.prepare_cached(&format!("{TICKER_SELECT} WHERE {filter}"))?.query_row(p, ticker_row).optional()?)
}

/// The first allocation's ticker: this venue, that asset, the bot's quote asset (Bots::DcaMultiAsset#set_tickers).
pub fn ticker_for(c: &Connection, bot: &Bot) -> Result<Option<Ticker>, EngineError> {
    let Some(&base) = bot.asset_ids().first() else { return Ok(None) };
    ticker_for_asset(c, bot, base)
}

/// A member's ticker on the bot's venue at its quote asset, whatever its availability.
pub fn ticker_for_asset(c: &Connection, bot: &Bot, asset_id: i64) -> Result<Option<Ticker>, EngineError> {
    let Some(quote) = bot.quote_asset_id() else { return Ok(None) };
    one_ticker(c, "t.exchange_id = ?1 AND t.base_asset_id = ?2 AND t.quote_asset_id = ?3", params![bot.exchange_id, asset_id, quote])
}

/// The ticker with this id, on this venue only (bot_index_assets.ticker_id, a placement intent's ticker_id).
pub fn ticker_by_id(c: &Connection, exchange_id: i64, id: i64) -> Result<Option<Ticker>, EngineError> {
    one_ticker(c, "t.id = ?1 AND t.exchange_id = ?2", params![id, exchange_id])
}

/// The venue's ticker for a pair as the venue names it (`tickers.find_by(ticker:)` in Exchanges::*#parse_order_data).
pub fn ticker_for_pair(c: &Connection, exchange_id: i64, pair: &str) -> Result<Option<Ticker>, EngineError> {
    one_ticker(c, "t.exchange_id = ?1 AND t.ticker = ?2", params![exchange_id, pair])
}

/// Identity for Alpaca venue data with no stored asset ids. Unavailable tombstones remain identities.
pub fn alpaca_order_ticker(c: &Connection, exchange_id: i64, symbol: Option<&str>, class: Option<&str>) -> Result<Option<Ticker>, EngineError> {
    let category = match class { Some("crypto") => "Cryptocurrency", Some("us_equity") => "Stock", _ => return Ok(None) };
    let Some(symbol) = symbol else { return Ok(None) };
    let mut statement = c.prepare("SELECT t.id,t.ticker FROM tickers t JOIN assets a ON a.id=t.base_asset_id WHERE t.exchange_id=?1 AND a.category=?2")?;
    let mut found = None;
    for row in statement.query_map(params![exchange_id,category], |r| Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?)))? {
        let (id,native) = row?;
        let native = crate::sync::balances::position_spelling(&native);
        if native == symbol || (category == "Cryptocurrency" && native.replace('/', "") == symbol) {
            if found.is_some() { return Ok(None); }
            found = Some(id);
        }
    }
    found.map(|id| ticker_by_id(c,exchange_id,id)).transpose().map(Option::flatten)
}

/// The bot's venue, named by its account (#710 slice 6: `Kraken 2` while the exchange has two live accounts).
pub fn exchange_name(c: &Connection, bot: &Bot) -> Result<String, EngineError> {
    let name: Option<String> = crate::identity::with_bot_account("b", |account| c.query_row(&format!("SELECT {} FROM exchanges e LEFT JOIN bots b ON b.id = ?2 WHERE e.id = ?1",
        crate::identity::plain_label_sql("e.name", account)), [bot.exchange_id, bot.id], |r| r.get(0)).optional())?.flatten();
    Ok(name.unwrap_or_default())
}

/// The bot's exchanges.type (Exchanges::Kraken, Exchanges::Alpaca): it picks the venue and its VenueRules.
pub fn exchange_type(c: &Connection, bot: &Bot) -> Result<String, EngineError> {
    let t: Option<String> = c.query_row("SELECT type FROM exchanges WHERE id = ?1", [bot.exchange_id], |r| r.get(0)).optional()?.flatten();
    Ok(t.unwrap_or_default())
}

/// Bot#api_key: any status, trading slot. P versions stored ciphertext, never metadata.
/// `account` (#710, PLAN-710-6 §6.4): the account the key belonged to when the version was captured, checked again at the
/// result's commit (`check_credential_result`), so a result whose key moved to another account (Merge), or whose account
/// was removed, is discarded. Not part of the comparison or the stamp: a stored stamp decodes with none.
#[derive(Clone)]
pub struct CredentialVersion { pub id: i64, digest: [u8; 32], account: Option<i64> }
impl PartialEq for CredentialVersion {
    fn eq(&self,other:&Self)->bool { self.same_credentials(other) }
}
impl Eq for CredentialVersion {}
impl std::fmt::Debug for CredentialVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialVersion").field("id", &self.id).finish_non_exhaustive()
    }
}
impl CredentialVersion {
    pub(crate) fn same_credentials(&self, other:&Self)->bool { current_for(Some(self),Some(other)).is_fresh() }
    /// R's opaque cache provenance, stored only in Rust-owned state. Never log it.
    pub(crate) fn cache_stamp(&self) -> Value {
        serde_json::json!({"key_id": self.id, "ciphertext_digest": hex::encode(self.digest)})
    }
    pub(crate) fn from_stamp(stamp:&Value)->Option<Self> {
        let bytes=hex::decode(stamp["ciphertext_digest"].as_str()?).ok()?;
        Some(Self{id:stamp["key_id"].as_i64()?,digest:bytes.try_into().ok()?,account:None})
    }
    /// The stamp a sync records (`cache_stamp`), for a test that writes what a sync leaves.
    #[doc(hidden)]
    pub fn test_stamp(&self) -> Value { self.cache_stamp() }
    /// This version as captured on account `account` (None: a number 1 with no row yet, which no Merge touches).
    pub fn with_account(mut self, account: Option<i64>) -> Self { self.account = account; self }
    /// #710 7b (branch r1 #6): an IBKR key's `ibkr_realm` is part of its material though stored in plain text: a stamp of a
    /// row with one covers it (a realm-only change is another credential). None (every other venue's row) leaves the stamp
    /// as it was.
    pub fn with_realm(mut self, realm: Option<&str>) -> Self {
        use sha2::{Digest, Sha256};
        let Some(realm) = realm else { return self };
        let mut hash = Sha256::new();
        hash.update(b"deltabadger.credentials.realm.v1");
        hash.update(self.digest);
        hash.update((realm.len() as u64).to_be_bytes());
        hash.update(realm.as_bytes());
        self.digest = hash.finalize().into();
        self
    }
    /// PLAN-okx-eea D4: an OKX key's host is part of its stamp as `with_realm`'s realm is: Global leaves the stamp as it was,
    /// EEA flips it by a fixed mask, so a host-only change (a revalidation that moved the key) is another credential.
    pub fn with_okx_region(self, region: crate::venue::okx::OkxRegion) -> Self {
        self.with_okx_region_moved(crate::venue::okx::OkxRegion::Global, region)
    }
    /// This version of a key whose OKX host moved from `from` to `to` and nothing else: the version that move leaves, with no
    /// read (the mask is its own inverse).
    pub fn with_okx_region_moved(mut self, from: crate::venue::okx::OkxRegion, to: crate::venue::okx::OkxRegion) -> Self {
        use sha2::{Digest, Sha256};
        if from == to { return self }
        let mask: [u8; 32] = Sha256::digest(b"deltabadger.credentials.okx_eea.v1").into();
        for (d, m) in self.digest.iter_mut().zip(mask) { *d ^= m; }
        self
    }
    pub fn account(&self) -> Option<i64> { self.account }

}
/// The only credential-provenance comparison. Missing or malformed producers are stale.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Freshness { Fresh, Stale(&'static str) }
impl Freshness { pub fn is_fresh(self)->bool { matches!(self,Self::Fresh) } }
pub fn current_for(state_digest:Option<&CredentialVersion>,current_credential_digest:Option<&CredentialVersion>)->Freshness {
    use subtle::ConstantTimeEq;
    match (state_digest,current_credential_digest) {
        (Some(state),Some(current)) if state.id==current.id && bool::from(state.digest.ct_eq(&current.digest))=>Freshness::Fresh,
        _=>Freshness::Stale("credential provenance missing or changed"),
    }
}

pub fn stamp_current_for(state:&Value,current:&Value)->Freshness {
    current_for(CredentialVersion::from_stamp(state).as_ref(),CredentialVersion::from_stamp(current).as_ref())
}
/// Identity-set adapter; every member delegates to the one digest comparison.
pub fn stamp_set_current_for(state:&Value,current:&Value)->bool {
    match (state.as_array(),current.as_array()) {
        (Some(state),Some(current)) if state.len()==current.len()=>state.iter().zip(current).all(|(a,b)|stamp_current_for(a,b).is_fresh()),
        _=>false,
    }
}
/// The figures' identity of an account without a usable Alpaca key: `[user, NO_ALPACA_IDENTITY, the unreadable key's stamp or
/// null, the IBKR key's stamp or null]`; with one, `[user, its stamp, the IBKR key's stamp or null]`.
pub const NO_ALPACA_IDENTITY:&str="no-alpaca";
pub fn identity_current_for(state:&str,current:&str)->Freshness {
    let state=serde_json::from_str::<Value>(state).ok();
    let current=serde_json::from_str::<Value>(current).ok();
    // The IBKR key's stamp (null: none), after the Alpaca part: the same on both, or none on both.
    let ibkr=|v:&Value|v[if v[1]==NO_ALPACA_IDENTITY {3} else {2}].clone();
    let same_ibkr=|a:&Value,b:&Value|{ let (x,y)=(ibkr(a),ibkr(b)); (x.is_null()&&y.is_null()) || stamp_current_for(&x,&y).is_fresh() };
    match (state,current) {
        (Some(a),Some(b)) if a[0]!=b[0] || !same_ibkr(&a,&b)=>Freshness::Stale("credential provenance missing or changed"),
        // An account without a usable Alpaca key (the figures' `[user, "no-alpaca", …]`) is current for itself alone.
        (Some(a),Some(b)) if a[1]==NO_ALPACA_IDENTITY && b[1]==NO_ALPACA_IDENTITY && a[2]==b[2]=>Freshness::Fresh,
        (Some(a),Some(b))=>stamp_current_for(&a[1],&b[1]),
        _=>Freshness::Stale("credential provenance missing or changed"),
    }
}
/// A venue-derived value keeps its immutable handle producer through maps and across awaits.
#[derive(Clone,Debug)]
pub struct Produced<T> { pub value:T, origin:Option<CredentialVersion>, complete:bool }
impl<T> Produced<T> {
    pub(crate) fn new(value:T,origin:Option<CredentialVersion>)->Self { Self{value,origin,complete:true} }
    pub fn origin(&self)->&Option<CredentialVersion> { &self.origin }
    pub fn map<U>(self,f:impl FnOnce(T)->U)->Produced<U> { Produced{value:f(self.value),origin:self.origin,complete:self.complete} }
    pub(crate) fn with_completion(mut self,complete:bool)->Self {self.complete=complete;self}
    pub fn current_for(&self,current:&Option<CredentialVersion>)->Freshness {
        if !self.complete {return Freshness::Stale("incomplete venue-derived set")}
        current_for(self.origin.as_ref(),current.as_ref())
    }
}
/// Fixed column order; tagged, length-prefixed values distinguish NULL and empty values.
/// Hash the exact stored encryption envelopes. Never decrypt or log this digest.
fn ciphertext_version(id: i64, columns: &[Option<String>; 7]) -> CredentialVersion {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(b"deltabadger.credentials.v1");
    for value in columns {
        match value {
            None => hash.update([0]),
            Some(value) => {
                hash.update([1]);
                hash.update((value.len() as u64).to_be_bytes());
                hash.update(value.as_bytes());
            }
        }
    }
    CredentialVersion { id, digest: hash.finalize().into(), account: None }
}
/// A submitted validation handle owns these exact encryption envelopes before HTTP.
/// Zero is a private pending slot; it is never used to label persisted account state.
#[doc(hidden)]
pub fn prepared_credential_version(id:i64,columns:&[Option<String>;7])->CredentialVersion {
    ciphertext_version(id,columns)
}
fn stored_columns(r: &rusqlite::Row<'_>) -> rusqlite::Result<[Option<String>; 7]> {
    Ok([r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?])
}
pub const CREDENTIALS_CHANGED: &str = "credentials changed; venue result discarded";

pub fn credential_version_by_id(c: &Connection, id: i64) -> Result<Option<CredentialVersion>, EngineError> {
    // The key's columns and its OKX host in one snapshot (PLAN-okx-eea D4).
    if c.is_autocommit(){let tx=c.unchecked_transaction()?;let result=credential_version_by_id(&tx,id)?;tx.commit()?;return Ok(result);}
    let row = crate::identity::with_key_account("k", |account| c.query_row(&format!("SELECT key,secret,passphrase,access_token,rsa_signature_key,rsa_encryption_key,dh_param,{account},k.ibkr_realm,(SELECT type FROM exchanges WHERE id=k.exchange_id) FROM api_keys k WHERE id=?1"),
        [id], |r| Ok((ciphertext_version(id, &stored_columns(r)?).with_account(r.get(7)?).with_realm(r.get::<_, Option<String>>(8)?.as_deref()), r.get::<_, Option<String>>(9)?))).optional())?;
    row.map(|(version, ty)| Ok(version.with_okx_region(crate::venue::okx::stored_region(c, id, ty.as_deref())?))).transpose()
}

/// #710 (PLAN-710-6 §6.4): whether `version`'s key is still on the account it was captured on, and that account live. A
/// version with no account (a decoded stamp, a number 1 with no row) passes, as before. A pending slot (id 0, a key not
/// saved yet) has only its account to check.
pub fn account_is_current(c: &Connection, version: &CredentialVersion) -> Result<bool, EngineError> {
    let Some(account) = version.account else { return Ok(true) };
    if version.id != 0 && crate::identity::account_of_key(c, version.id)? != Some(account) { return Ok(false); }
    Ok(c.query_row("SELECT removed_at IS NULL FROM exchange_accounts WHERE id = ?1", [account], |r| r.get::<_, bool>(0)).optional()?.unwrap_or(false))
}

/// Shared Q check. Call only inside the transaction that writes the venue result.
/// A deleted row is a mismatch too. The digest and ciphertext never enter logs.
/// Compare cache/presentation provenance without decrypting or exposing credential material.
pub fn credential_is_current(c: &Connection, version: &CredentialVersion) -> Result<bool, EngineError> {
    produced_is_current(c,&Produced::new((),Some(version.clone())))
}
/// Completeness and immutable producer are compared in the transaction consuming the set.
pub fn produced_is_current<T>(c:&Connection,value:&Produced<T>)->Result<bool,EngineError>{
    if c.is_autocommit(){let tx=c.unchecked_transaction()?;let fresh=produced_is_current(&tx,value)?;tx.commit()?;return Ok(fresh)}
    let current=match value.origin(){Some(version)=>credential_version_by_id(c,version.id)?,None=>None};
    Ok(value.current_for(&current).is_fresh())
}

/// Durable waits are explicit local decisions or results from a producing venue handle.
/// Legacy rows without either label or producer fail the common freshness check.
pub fn wait_is_current(c:&Connection,wait:&Value)->Result<bool,EngineError>{
    match wait["origin"].as_str(){
        Some("local") if wait["producer"].is_null()=>Ok(true),
        Some("venue") | None=>{
            let produced=Produced::new((),CredentialVersion::from_stamp(&wait["producer"]));
            produced_is_current(c,&produced)
        }
        _=>Ok(false),
    }
}

pub struct FencedTransaction<'a> { connection: &'a Connection, versions: Vec<CredentialVersion> }
impl FencedTransaction<'_> {
    pub(crate) fn producer_version(&self)->Option<CredentialVersion> { self.versions.first().cloned() }
    pub(crate) fn producer_stamp(&self)->Value { Value::Array(self.versions.iter().map(CredentialVersion::cache_stamp).collect()) }
}
/// Shared writer for a failure decision's immutable producer; also used by explicit fixtures.
pub fn record_failure_origin(c:&FencedTransaction<'_>,bot_id:i64)->Result<(),EngineError>{
    let stamp=c.producer_version().map_or(Value::Null,|producer|producer.cache_stamp());
    let changed=c.execute("UPDATE bots SET transient_data=json_set(transient_data,'$.rust_failure_origin',json(?2)) WHERE id=?1 AND json_type(transient_data)='object'",params![bot_id,stamp.to_string()])?;
    if changed==0{return Err(not_an_object(bot_id))}
    Ok(())
}
impl std::ops::Deref for FencedTransaction<'_> {
    type Target=Connection;
    fn deref(&self)->&Connection { self.connection }
}
/// The final check of a write of money or venue data under several versions (ledger rows, balances, repair batches): each
/// passes `check_credential_result`, so a key found to open another account commits none of it (#710 7a rule F2).
pub fn fence_versions<'a>(tx: &'a rusqlite::Transaction<'_>, versions: &[CredentialVersion]) -> Result<FencedTransaction<'a>, EngineError> {
    for version in versions { check_credential_result(tx,&Some(version.clone()))?; }
    Ok(FencedTransaction{connection:tx,versions:versions.to_vec()})
}
/// `fence_versions` for figures read from stored rows only (the tracker cache's publication): a fenced key's rows stay and
/// are read (`check_credential_record`). Never for anything a venue read produced.
pub fn read_versions<'a>(tx: &'a rusqlite::Transaction<'_>, versions: &[CredentialVersion]) -> Result<FencedTransaction<'a>, EngineError> {
    for version in versions { check_credential_record(tx,&Some(version.clone()))?; }
    Ok(FencedTransaction{connection:tx,versions:versions.to_vec()})
}
/// #710 7a: whether `version`'s key still reads its account: no identity read of it names another account than its
/// account's (`identity::fenced_sql`). A pending slot (id 0) has no read yet.
pub fn key_reads_its_account(c: &Connection, version: &CredentialVersion) -> Result<bool, EngineError> {
    let fenced = crate::identity::fenced_sql(c, "k")?;
    if version.id == 0 || fenced == "0" { return Ok(true); }
    Ok(!c.query_row(&format!("SELECT {fenced} FROM api_keys k WHERE k.id = ?1"), [version.id], |r| r.get::<_, bool>(0)).optional()?.unwrap_or(false))
}
/// The final check of every venue result, claim and send under `version`: the same credential, on the account it was
/// captured on, and still reading that account (#710 7a §9.1: a key found to open another account is as changed).
pub fn key_is_current(c: &Connection, version: &CredentialVersion) -> Result<bool, EngineError> {
    Ok(credential_is_current(c, version)? && account_is_current(c, version)? && key_reads_its_account(c, version)?)
}
pub fn check_credential_result<'a>(c: &'a rusqlite::Transaction<'_>, version: &Option<CredentialVersion>) -> Result<FencedTransaction<'a>, EngineError> {
    checked(c, version, true)
}
/// `check_credential_result` without the identity fence, ONLY for rows about the key itself: its validation status and
/// identity read, a job's run record (and `read_versions`' figures from stored rows). Never money or venue data.
pub fn check_credential_record<'a>(c: &'a rusqlite::Transaction<'_>, version: &Option<CredentialVersion>) -> Result<FencedTransaction<'a>, EngineError> {
    checked(c, version, false)
}
fn checked<'a>(c: &'a rusqlite::Transaction<'_>, version: &Option<CredentialVersion>, fence: bool) -> Result<FencedTransaction<'a>, EngineError> {
    if c.is_autocommit() { return Err(EngineError::Data("credential result check requires a write transaction".into())); }
    if let Some(version) = version {
        let current = if fence { key_is_current(c, version)? } else { credential_is_current(c, version)? && account_is_current(c, version)? };
        if !current {
            super::log(CREDENTIALS_CHANGED);
            return Err(EngineError::CredentialsChanged);
        }
    }
    Ok(FencedTransaction{connection:c,versions:version.iter().cloned().collect()})
}

pub fn credential_write<T>(c: &Connection, version: &Option<CredentialVersion>, work: impl FnOnce(&FencedTransaction<'_>) -> Result<T, EngineError>) -> Result<T, EngineError> {
    let tx=immediate(c)?;
    let out=work(&check_credential_result(&tx,version)?)?;
    tx.commit()?;Ok(out)
}
/// SQL condition on api key row `k`: a key of `bot`'s account (#710). A key holder (`Bot::key_holder`, id 0: a standalone
/// order's or a recovery's account on an exchange) names no bot row; its account is the one it holds.
pub(crate) fn bot_keys(c: &Connection, bot: &Bot) -> rusqlite::Result<String> {
    if bot.id == 0 { return Ok(match bot.holder { Some(account) => account.keys("k"), None => crate::identity::Account::first(c, bot.user_id, bot.exchange_id)?.keys("k") }); }
    crate::identity::bot_keys(c, bot.id, "k")
}
/// `bot.api_key&.pending_activation?`: the bot's trading key, registered but not yet activated (IBKR's). Every job that
/// would reach the venue for the bot asks first (Bot::ActionJob, SignalJob, RebalanceJob, BotApi orders).
pub fn key_pending(c: &Connection, bot: &Bot) -> Result<bool, EngineError> {
    let status: Option<i64> = c.query_row(&format!("SELECT status FROM api_keys k WHERE {} AND key_type = 0 ORDER BY id LIMIT 1", bot_keys(c, bot)?),
                                          [], |r| r.get(0)).optional()?;
    Ok(status == Some(crate::enums::ApiKeyStatus::PendingActivation as i64))
}
/// Whether `bot`'s trading key is fenced (`identity::fenced_sql`): every job that would place for the bot asks first, as
/// for `key_pending`.
pub fn key_fenced(c: &Connection, bot: &Bot) -> Result<bool, EngineError> {
    let fenced = crate::identity::fenced_sql(c, "k")?;
    if fenced == "0" { return Ok(false); }
    let row: Option<bool> = c.query_row(&format!("SELECT {fenced} FROM api_keys k WHERE {} AND k.key_type = 0 ORDER BY k.id LIMIT 1", bot_keys(c, bot)?), [], |r| r.get(0)).optional()?;
    Ok(row == Some(true))
}
pub fn credential_version(c: &Connection, bot: &Bot) -> Result<Option<CredentialVersion>, EngineError> {
    if c.is_autocommit(){let tx=c.unchecked_transaction()?;let result=credential_version(&tx,bot)?;tx.commit()?;return Ok(result);}
    let keys = bot_keys(c, bot)?;
    let row = crate::identity::with_key_account("k", |account| c.query_row(&format!("SELECT key,secret,passphrase,access_token,rsa_signature_key,rsa_encryption_key,dh_param,id,{account},k.ibkr_realm,(SELECT type FROM exchanges WHERE id=k.exchange_id) FROM api_keys k WHERE {keys} AND key_type=0 ORDER BY id LIMIT 1"),
        [], |r| Ok((ciphertext_version(r.get(7)?, &stored_columns(r)?).with_account(r.get(8)?).with_realm(r.get::<_, Option<String>>(9)?.as_deref()), r.get::<_, Option<String>>(10)?))).optional())?;
    row.map(|(version, ty)| { let id = version.id; Ok(version.with_okx_region(crate::venue::okx::stored_region(c, id, ty.as_deref())?)) }).transpose()
}
pub fn credentials_for(c: &Connection, cipher: &Cipher, bot: &Bot) -> Result<Option<Credentials>, EngineError> {
    Ok(credentials_with_version(c,cipher,bot)?.0)
}
/// ONE read captures the encrypted version alongside the values used to build the venue.
pub fn credentials_with_version(c: &Connection, cipher: &Cipher, bot: &Bot) -> Result<(Option<Credentials>, Option<CredentialVersion>), EngineError> {
    let (credentials,version,_)=credentials_with_redaction(c,cipher,bot)?;
    Ok((credentials,version))
}

/// Diagnostic material comes from the same row snapshot as the credential digest.
pub type CredentialsWithRedaction=(Option<Credentials>,Option<CredentialVersion>,Vec<String>);
pub fn credentials_with_redaction(c:&Connection,cipher:&Cipher,bot:&Bot)->Result<CredentialsWithRedaction,EngineError>{
    // The columns and the OKX host in one snapshot: a key replaced between two reads never pairs one's secret with the other's host.
    if c.is_autocommit(){let tx=c.unchecked_transaction()?;let result=credentials_with_redaction(&tx,cipher,bot)?;tx.commit()?;return Ok(result);}
    type KeyRow = ([Option<String>;7], Option<String>, i64, Option<i64>, Option<String>);
    let keys = bot_keys(c,bot)?;
    // The ciphertext and its owner in one statement (#710 §6.4).
    let row: Option<KeyRow> = crate::identity::with_key_account("k", |account| c.query_row(
        &format!("SELECT k.key,k.secret,k.passphrase,k.access_token,k.rsa_signature_key,k.rsa_encryption_key,k.dh_param,e.type,k.id,{account},k.ibkr_realm FROM api_keys k JOIN exchanges e ON e.id=k.exchange_id WHERE {keys} AND k.key_type=0 ORDER BY k.id LIMIT 1"),
        [], |r| Ok((stored_columns(r)?,r.get(7)?,r.get(8)?,r.get(9)?,r.get(10)?))).optional())?;
    let Some((columns,exchange_type,id,owner,stored_realm)) = row else { return Ok((None,None,Vec::new())) };
    let okx_region = crate::venue::okx::stored_region(c, id, exchange_type.as_deref())?;
    let version = ciphertext_version(id,&columns).with_account(owner).with_realm(stored_realm.as_deref()).with_okx_region(okx_region);
    let open = |v: &Option<String>| v.as_ref().map(|v| cipher.decrypt(v).map_err(|_| EngineError::Data(format!("api key unreadable for bot {}", bot.id)))).transpose();
    // ApiKey#passphrase where the venue's client takes it: KuCoin signs with it, Alpaca reads its mode from it. Others never
    // read the field, so an unreadable leftover there does not stop their key.
    let passphrase = if exchange_type.as_deref().and_then(crate::venue::registry::row).is_some_and(|r| r.passphrase) {open(&columns[2])?} else {None};
    let credentials = match (open(&columns[0])?,open(&columns[1])?) { (Some(key),Some(secret))=>Some(Credentials { redaction_values:vec![],key,secret,passphrase,ibkr:None,okx_region}), _=>None };
    // Session#initialize's reads: access_token, the two RSA keys and the DH params, and ibkr_realm (stored plain).
    let credentials = match credentials {
        Some(mut cr) if exchange_type.as_deref()==Some(crate::venue::ibkr::IBKR) => {
            if let [Some(access_token),Some(signature_key),Some(encryption_key),Some(dh_param)] = [open(&columns[3])?,open(&columns[4])?,open(&columns[5])?,open(&columns[6])?] {
                let realm=stored_realm.clone();
                cr.ibkr=Some(Box::new(crate::venue::signers::ibkr::Material{consumer_key:cr.key.clone(),access_token,access_token_secret:cr.secret.clone(),
                    signature_key,encryption_key,dh_param,realm:realm.unwrap_or_default()}));
            }
            Some(cr)
        }
        other => other,
    };
    let mut sensitive=Vec::new();
    for value in columns.iter().flatten() {
        // An unused unreadable field remains unavailable; its stored envelope is still redacted.
        let plain=match cipher.decrypt(value){Ok(plain)=>plain,Err(_)=>value.clone()};
        sensitive.push(plain);
    }
    let credentials=credentials.map(|mut credentials|{credentials.redaction_values=sensitive.clone();credentials});
    Ok((credentials,Some(version),sensitive))
}

/// The withdrawal key `account`'s rules withdraw with: its lowest correct withdrawal key. The one selection, which Merge's
/// guard reads too (#710).
pub fn withdrawal_key_id(c:&Connection,account:&crate::identity::Account)->rusqlite::Result<Option<i64>>{
    // A fenced key withdraws nothing (#710 7a).
    c.query_row(&format!("SELECT k.id FROM api_keys k WHERE {} AND k.key_type=1 AND k.status=1 AND NOT {} ORDER BY k.id LIMIT 1",account.keys("k"),crate::identity::fenced_sql(c,"k")?),[],|r|r.get(0)).optional()
}

/// Withdrawal credentials and provenance from the same SQLite snapshot. Unlike trading,
/// an absent, invalid or undecryptable key is never replaced by an empty signing key.
/// `account`'s correct withdrawal key (#710: a rule withdraws with its own account's).
pub fn withdrawal_credentials(c:&Connection,cipher:&Cipher,account:&crate::identity::Account)->Result<Option<(Credentials,CredentialVersion)>,EngineError>{
    if c.is_autocommit(){let tx=c.unchecked_transaction()?;let result=withdrawal_credentials(&tx,cipher,account)?;tx.commit()?;return Ok(result);}
    let Some(id)=withdrawal_key_id(c,account)? else{return Ok(None)};
    // The columns, the key's id, its realm and its exchange's type.
    type Row=([Option<String>;7],i64,Option<String>,Option<String>);
    let row:Option<Row>=c.query_row(
        "SELECT k.key,k.secret,k.passphrase,k.access_token,k.rsa_signature_key,k.rsa_encryption_key,k.dh_param,k.id,k.ibkr_realm,(SELECT type FROM exchanges WHERE id=k.exchange_id) FROM api_keys k WHERE k.id=?1",
        [id],|r|Ok((stored_columns(r)?,r.get(7)?,r.get::<_,Option<String>>(8)?,r.get::<_,Option<String>>(9)?))).optional()?;
    let Some((columns,id,realm,ty))=row else{return Ok(None)};
    let okx_region=crate::venue::okx::stored_region(c,id,ty.as_deref())?;
    let open=|v:&Option<String>|v.as_ref().and_then(|v|cipher.decrypt(v).ok());
    let (Some(key),Some(secret))=(open(&columns[0]),open(&columns[1])) else{return Ok(None)};
    if key.is_empty()||secret.is_empty(){return Ok(None);}
    let version=ciphertext_version(id,&columns).with_account(account.id).with_realm(realm.as_deref()).with_okx_region(okx_region);
    // #710 7a rule R1: every withdrawal read and send takes its key here; a key found to open another account is none.
    if !key_reads_its_account(c,&version)? {return Ok(None);}
    Ok(Some((Credentials{redaction_values:columns.iter().filter_map(open).collect(),key,secret,passphrase:open(&columns[2]),ibkr:None,okx_region},version)))
}

#[derive(Debug, Clone, Copy)]
pub enum Level { Info = 0, Warning = 1, Error = 2 }

/// `update!(status:)`: updated_at moves.
pub fn update_status(c: &Connection, bot_id: i64, status: BotStatus, now: DateTime<Utc>) -> Result<(), EngineError> {
    c.execute("UPDATE bots SET status = ?1, updated_at = ?2 WHERE id = ?3", params![status as i64, format_time(now), bot_id])?;
    Ok(())
}

/// `executing`/`waiting` exist only mid-tick: met outside one, the last run was cut short. Back to scheduled. A bot resting
/// on a price condition is waiting by design (its check re-arms it) and stays.
pub fn unstick(c: &Connection, bot_id: i64, now: DateTime<Utc>) -> Result<bool, EngineError> {
    if condition_paused_type(c, &load_bot(c, bot_id)?)?.is_some() { return Ok(false); }
    let n = c.execute("UPDATE bots SET status = ?1, updated_at = ?2 WHERE id = ?3 AND status IN (?4, ?5)",
                      params![BotStatus::Scheduled as i64, format_time(now), bot_id, BotStatus::Executing as i64, BotStatus::Waiting as i64])?;
    Ok(n == 1)
}

/// Bot::ActionJob.transition_working_bot!: only while the row is still working.
pub fn transition_working(c: &Connection, bot_id: i64, status: BotStatus, now: DateTime<Utc>) -> Result<bool, EngineError> {
    let n = c.execute(&format!("UPDATE bots SET status = ?1, updated_at = ?2 WHERE id = ?3 AND status IN ({})", working_list()),
                      params![status as i64, format_time(now), bot_id])?;
    Ok(n == 1)
}

/// A write transaction that takes SQLite's write lock up front (BEGIN IMMEDIATE), so a read-modify-write can
/// never interleave with another writer. Every multi-statement write in the engine opens one of these.
pub fn immediate(c: &Connection) -> Result<rusqlite::Transaction<'_>, EngineError> {
    Ok(rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?)
}

/// Safety writes retry contention after SQLite's busy timeout. No network work is allowed in
/// the resulting transaction; dispatch never holds this database-wide lock while awaiting I/O.
pub fn immediate_retry_busy(c: &Connection) -> Result<rusqlite::Transaction<'_>, EngineError> {
    loop {
        match rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate) {
            Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == rusqlite::ErrorCode::DatabaseBusy => std::thread::sleep(std::time::Duration::from_millis(10)),
            other => return Ok(other?),
        }
    }
}

/// Runs `f` under the write lock: inside the caller's transaction if there is one, else in its own.
pub fn locked<T>(c: &Connection, f: impl FnOnce(&Connection) -> Result<T, EngineError>) -> Result<T, EngineError> {
    if !c.is_autocommit() { return f(c); }
    let tx = immediate(c)?;
    let out = f(&tx)?;
    tx.commit()?;
    Ok(out)
}

/// `json_set(transient_data, '$."k1"', json(?n), …)` for `pairs`, with its arguments numbered from `?first`. Only the
/// named keys change; every other key keeps its exact text (no whole-object rewrite, so a key another writer set
/// between the engine's read and this write is never lost).
fn set_keys(pairs: &[(&str, Value)], first: usize) -> (String, Vec<rusqlite::types::Value>) {
    let mut expr = String::from("json_set(transient_data");
    let mut args = vec![];
    for (i, (k, v)) in pairs.iter().enumerate() {
        expr.push_str(&format!(", ?{}, json(?{})", first + 2 * i, first + 2 * i + 1));
        args.push(rusqlite::types::Value::Text(format!("$.\"{k}\"")));
        args.push(rusqlite::types::Value::Text(v.to_string()));
    }
    expr.push(')');
    (expr, args)
}

fn not_an_object(bot_id: i64) -> EngineError { EngineError::Data(format!("bot {bot_id}: no such bot, or transient_data is not a JSON object")) }

/// `update!(key: value, …)` through store_accessor: nulls are stored, updated_at moves. One statement, own keys only.
pub fn update_transient(c: &Connection, bot_id: i64, pairs: &[(&str, Value)], now: DateTime<Utc>) -> Result<(), EngineError> {
    let (expr, keys) = set_keys(pairs, 3);
    let mut args = vec![rusqlite::types::Value::Integer(bot_id), rusqlite::types::Value::Text(format_time(now))];
    args.extend(keys);
    let n = c.execute(&format!("UPDATE bots SET transient_data = {expr}, updated_at = ?2 WHERE id = ?1 AND json_type(transient_data) = 'object'"),
                      rusqlite::params_from_iter(args))?;
    if n == 0 { return Err(not_an_object(bot_id)); }
    Ok(())
}

/// Bot#merge_transient_data!: `transient_data.merge(values).compact` through update_columns (updated_at stays). Its own
/// keys in one statement, then compact ONLY those keys. R5: never erase unreadable eligibility evidence
/// (including an explicit NULL merge cutoff) or another writer's state during failure bookkeeping.
pub fn merge_transient_compact(c: &Connection, bot_id: i64, pairs: &[(&str, Value)]) -> Result<(), EngineError> {
    locked(c, |c| {
        let (expr, keys) = set_keys(pairs, 2);
        let mut args = vec![rusqlite::types::Value::Integer(bot_id)];
        args.extend(keys);
        let n = c.execute(&format!("UPDATE bots SET transient_data = {expr} WHERE id = ?1 AND json_type(transient_data) = 'object'"),
                          rusqlite::params_from_iter(args))?;
        if n == 0 { return Err(not_an_object(bot_id)); }
        for (key, value) in pairs {
            if !value.is_null() { continue; }
            let path = format!("$.\"{key}\"");
            c.execute("UPDATE bots SET transient_data = json_remove(transient_data, ?2) WHERE id = ?1 AND json_type(transient_data, ?2) = 'null'",
                      params![bot_id, path])?;
        }
        Ok(())
    })
}

pub fn log_activity(c: &Connection, bot_id: i64, event: &str, level: Level, details: Value, now: DateTime<Utc>) -> Result<(), EngineError> {
    c.execute("INSERT INTO bot_activity_logs (bot_id, event, level, details, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
              params![bot_id, event, level as i64, details.to_string(), format_time(now)])?;
    Ok(())
}

/// The bot's quote asset symbol: Bot::Fundable#funds_are_low? reads `get_balance(asset_id: quote_asset_id)`.
pub fn quote_symbol(c: &Connection, bot: &Bot) -> Result<String, EngineError> {
    let s: Option<Option<String>> = c.query_row("SELECT symbol FROM assets WHERE id = ?1", [bot.quote_asset_id()], |r| r.get(0)).optional()?;
    Ok(s.flatten().unwrap_or_default())
}

/// Exchanges::Alpaca#all_crypto?(bot.tickers), by the composition's asset categories:
/// - an index bot (Bots::DcaIndex#set_tickers: every ticker at its quote on the venue) is all crypto only when every such
///   ticker's base is a cryptocurrency;
/// - a basket (Bots::DcaMultiAsset#set_tickers: its allocations and every bot_index_assets row) only when it has members and
///   every member asset is a cryptocurrency.
///
/// Read from the assets, whatever their tickers' availability: a crypto bot whose ticker went untradable stays all crypto
/// (Plan 2b's `untradable_clock_closed` ruling), where 2.x's empty ticker list is not.
pub fn all_crypto(c: &Connection, bot: &Bot) -> Result<bool, EngineError> {
    if bot.has_groups() {
        // Some listing, and none that is not a cryptocurrency: a stock venue answers at its first listing, not after
        // reading all of them (thousands, on every pass and every guarded write).
        let listed = "FROM tickers t JOIN assets a ON a.id = t.base_asset_id WHERE t.exchange_id = ?1 AND t.quote_asset_id = ?2";
        return Ok(c.query_row(&format!("SELECT EXISTS(SELECT 1 {listed}) AND NOT EXISTS(SELECT 1 {listed} AND a.category IS NOT 'Cryptocurrency')"),
                              params![bot.exchange_id, bot.quote_asset_id()], |r| r.get(0))?);
    }
    let (members, crypto): (i64, i64) = {
        let mut ids = bot.asset_ids();
        let mut s = c.prepare("SELECT asset_id FROM bot_index_assets WHERE bot_id = ?1")?;
        for a in s.query_map([bot.id], |r| r.get::<_, i64>(0))? { let a = a?; if !ids.contains(&a) { ids.push(a); } }
        c.query_row("SELECT count(*), coalesce(sum(category = 'Cryptocurrency'), 0) FROM assets WHERE id IN (SELECT value FROM json_each(?1))",
                    [serde_json::to_string(&ids).map_err(|_| EngineError::Data("unreadable member ids".into()))?], |r| Ok((r.get(0)?, r.get(1)?)))?
    };
    Ok(members > 0 && members == crypto)
}


/// RULING-B2A-R3: one SQL boundary for eligibility, guarded writes and first-own-tick reads.
/// JSON integers and nonempty ASCII digit strings are accepted. Values beyond SQLite's
/// maximum row ID have the same boundary as i64::MAX; saturating here loses no row IDs.
/// An absent key is an ordinary bot. Explicit NULL is valid only with no inherited rows.
pub fn merged_history_cutoff(c: &Connection, bot: &Bot) -> Result<Option<i64>, EngineError> {
    let invalid = || EngineError::Data("unreadable merged history cutoff".into());
    let cutoff = match bot.transient.get("merged_history_until_id") {
        None => return Ok(None),
        Some(Value::Null) => {
            let rows: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM transactions WHERE bot_id=?1)", [bot.id], |r| r.get(0))?;
            if rows { return Err(invalid()); }
            return Ok(None);
        }
        Some(Value::Number(n)) => n.as_u64().ok_or_else(invalid)?.min(i64::MAX as u64) as i64,
        Some(Value::String(s)) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.bytes().fold(0_i64, |n,b| n.saturating_mul(10).saturating_add(i64::from(b - b'0')))
        }
        _ => return Err(invalid()),
    };
    Ok(Some(cutoff))
}

#[cfg(test)]
mod r4_provenance_tests {
    use super::*;
    #[test]
    fn stored_groups_reads_the_stored_array_not_the_decode() {
        use serde_json::json;
        let bot = |bot_type: &str, settings: Value| Bot { id: 1, user_id: 1, exchange_id: 1, status: BotStatus::Stopped, bot_type: bot_type.into(), settings,
            transient: json!({}), started_at: None, settings_changed_at: None, restatement_generation: 0, limit_locked: false, holder: None };
        for groups in [json!([]), json!([null]), json!([{"index_type": "top"}])] {
            assert!(bot("Bots::DcaMultiAsset", json!({"index_groups": groups})).stored_groups(), "{groups}");
        }
        for (class, settings) in [("Bots::DcaMultiAsset", json!({"index_groups": {}})), ("Bots::DcaMultiAsset", json!({"allocations": {"1": 1.0}})),
                                  ("Bots::DcaMultiAsset", Value::Null), ("Bots::DcaIndex", json!({"index_groups": []})), ("Bots::Signal", json!({"index_groups": [{}]}))] {
            assert!(!bot(class, settings.clone()).stored_groups(), "{class} {settings}");
        }
    }
    #[test]
    fn composition_predicates_run_a_dca_index_and_a_basket_stored_with_groups_as_groups() {
        use serde_json::json;
        let bot = |bot_type: &str, settings: Value| Bot { id: 1, user_id: 1, exchange_id: 1, status: BotStatus::Stopped, bot_type: bot_type.into(), settings,
            transient: json!({}), started_at: None, settings_changed_at: None, restatement_generation: 0, limit_locked: false, holder: None };
        let index = bot("Bots::DcaIndex", json!({"index_type": "category", "index_category_id": "layer-1"}));
        assert!(index.has_groups());
        assert_eq!(index.index_external_ids(), vec!["layer-1".to_string()]);
        assert_eq!(index.lone_group().map(|g| (g.external_id, g.weight)), Some(("layer-1".into(), 1.0)));
        assert_eq!(bot("Bots::DcaIndex", Value::Null).index_external_ids(), vec!["top-coins".to_string()]);
        // Slice 2b: a basket stored with index_groups runs as groups; a lone group at weight 1.0 is its lone group.
        let grouped = bot("Bots::DcaMultiAsset", json!({"index_groups": [{"index_type": "top", "weight": 1.0}]}));
        assert!(grouped.has_groups());
        assert_eq!(grouped.index_external_ids(), vec!["top-coins".to_string()]);
        assert_eq!(grouped.lone_group().map(|g| (g.external_id, g.weight)), Some(("top-coins".into(), 1.0)));
        let mixed = bot("Bots::DcaMultiAsset", json!({"allocations": {"1": 0.5}, "index_groups": [{"index_type": "top", "weight": 0.5}]}));
        assert!(mixed.has_groups() && mixed.lone_group().is_none());
        for b in [bot("Bots::DcaMultiAsset", json!({"allocations": {"1": 1.0}})), bot("Bots::Signal", json!({"index_groups": [{}]}))] {
            assert!(!b.has_groups() && b.lone_group().is_none() && b.index_external_ids().is_empty(), "{}", b.bot_type);
        }
    }
    #[test]
    fn r4_current_for_rejects_missing_and_malformed_producers_and_map_keeps_origin(){
        let a=CredentialVersion{id:1,digest:[1;32],account:None};let b=CredentialVersion{id:1,digest:[2;32],account:None};
        assert!(current_for(Some(&a),Some(&a)).is_fresh());
        for (state,current) in [(None,None),(Some(&a),None),(None,Some(&a)),(Some(&a),Some(&b))]{assert!(!current_for(state,current).is_fresh(),"R4 absent or changed producer is stale");}
        assert!(!stamp_current_for(&serde_json::json!({"key_id":1,"ciphertext_digest":"bad"}),&a.cache_stamp()).is_fresh());
        let value=Produced::new(100,Some(a.clone())).map(|n|n*2);
        assert_eq!(value.value,200);assert!(value.current_for(&Some(a)).is_fresh());assert!(!value.current_for(&Some(b)).is_fresh(),"R4 map keeps original producer");
    }
    #[test]
    fn r5_incomplete_produced_values_stay_stale_through_maps(){
        let a=CredentialVersion{id:1,digest:[7;32],account:None};
        let incomplete=Produced::new(10,Some(a.clone())).with_completion(false);
        assert!(!incomplete.current_for(&Some(a.clone())).is_fresh(),"R5 completeness is part of provenance");
        assert!(!incomplete.map(|n|n*2).current_for(&Some(a.clone())).is_fresh(),"R5 transformations cannot complete a partial set");
        assert!(Produced::new(20,Some(a.clone())).current_for(&Some(a)).is_fresh(),"R5 complete same-producer positive control");
    }

    #[test]
    fn r6_wait_origin_matrix_refuses_legacy_unknown_and_conflicting_rows(){
        use serde_json::json;
        let c=rusqlite::Connection::open_in_memory().unwrap();
        for wait in [json!({}),json!({"origin":"venue"}),json!({"origin":"unexpected"}),json!({"origin":"local","producer":{"id":1}})] {
            assert!(!wait_is_current(&c,&wait).unwrap(),"R6 unknown or conflicting wait provenance is stale: {wait}");
        }
        assert!(wait_is_current(&c,&json!({"origin":"local"})).unwrap(),"R6 explicit engine-local positive control");
    }
}
