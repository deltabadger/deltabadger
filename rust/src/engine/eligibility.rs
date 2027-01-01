//! What the engine may run Anything outside the slice is refused and named.
//! Refusal reads flags by 2.x TRUTHINESS (anything set), not by the `== true` the supported readers
//! use: a flag 2.x might treat as on must never be quietly ignored.
use super::model::{self, Bot};
use super::placement;
use super::conditions::{self, Rule, Support};
use crate::crypto::Cipher;
use super::EngineError;
use crate::enums::{BotStatus, BOT_WORKING};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

/// `unreadable`: bots whose rows this build cannot read. Takeover refuses them; the running engine skips them. `notes`: what
/// `check` and the takeover report without refusing (a reference source with no stamp, staleness::Verdict::Unknown).
/// The same findings by id, typed (PLAN-B2 R3, r1.4), each beside the `problems` line it is part of: `refused`, the working
/// bots and their reasons; `held`, the bots that are not working but carry work (their work, then their reasons);
/// `rules`, the working withdrawal rules on an exchange without withdrawals.
#[derive(Default)]
pub struct Report {
    pub eligible: Vec<i64>, pub problems: Vec<String>, pub unreadable: Vec<(i64, String)>, pub notes: Vec<String>,
    pub refused: Vec<(i64, Vec<Reason>)>, pub held: Vec<(i64, Vec<Reason>)>, pub rules: Vec<i64>,
}

/// One reason a bot is refused: the operator's words (`text`, what `check`, the logs and the guard print) and what kind of
/// problem it is, with the values a sentence for the owner needs (`kind`). Reads as its text wherever a string is expected.
#[derive(Debug, Clone, PartialEq)]
pub struct Reason { pub text: String, pub kind: Kind }

/// What the owner has to do about a reason, by group (b2-5 reason inventory, A and C-K; B is preflight's `Untradable`).
#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    /// The bot's exchange is not one this build trades.
    Exchange,
    /// Something the bot uses that this build does not run on it.
    Feature(Feature),
    /// Its condition (`condition`, the switch's setting key) would turn it to selling (`to_selling`) or buying, and the bot is
    /// refused that way for `inner`.
    Flip { condition: String, to_selling: bool, inner: Box<Reason> },
    /// An asset this bot does not trade on its exchange: a member's or the signal pair's base by id; None for the quote.
    Asset(Option<i64>),
    Allocations(Allocations),
    /// A setting stored in a shape no form saves.
    Settings,
    History(History),
    /// An index bot without the market data it needs.
    IndexData,
    /// The bot's owner row is missing.
    Owner,
    /// Work 2.x left in flight: never set aside (row 26), it keeps refusing a stopped bot.
    Work(Work),
    /// PLAN-A23: a legacy single-asset bot (or a clobbered basket) the start could not convert, and why.
    Legacy(super::single_asset::Skip),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Feature {
    /// A switch, by its setting key.
    Setting(String),
    /// A condition's action, by the switch's key and the action.
    Action { setting: String, action: String },
    /// A condition that needs candles on an exchange that has none here, by the switch's key.
    ConditionCandles(String),
    IndexSelling,
    /// A bot class this build does not run.
    BotType(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Allocations { Unreadable, Empty, TooMany(usize), Negative, Unbalanced(String), Duplicate(i64) }

#[derive(Debug, Clone, PartialEq)]
pub enum History { ImportedOpen, NoAsset, SpecialRows, ForeignSells, IndexAssets }

#[derive(Debug, Clone, PartialEq)]
pub enum Work { UnknownStatus, Pending, Waiting, Abandoned, Rebalancing, Outstanding }

fn why(kind: Kind, text: impl Into<String>) -> Reason { Reason { text: text.into(), kind } }

impl std::ops::Deref for Reason { type Target = str; fn deref(&self) -> &str { &self.text } }
impl std::borrow::Borrow<str> for Reason { fn borrow(&self) -> &str { &self.text } }
impl std::fmt::Display for Reason { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.text) } }

fn texts(reasons: Vec<Reason>) -> Vec<String> { reasons.into_iter().map(|r| r.text).collect() }

const SUPPORTED_FLAGS: [&str; 3] = ["limit_ordered", "smart_intervaled", "quote_amount_limited"];
/// Bots::DcaMultiAsset::MAX_ASSETS.
pub const MAX_ASSETS: usize = 100;
/// Bots::DcaMultiAsset::Allocatable::ALLOCATION_TOLERANCE: 2.x starts a manual basket only this close to 100 %.
const ALLOCATION_TOLERANCE: f64 = 0.001;
/// The reason a basket's sliders are off 100 %. It refuses a working bot, never a rebalance: a stopped bot's sliders may be
/// saved off 100 %, and 2.x's DcaMultiAsset#rebalance_targets then reads no targets (nothing is due) unless a swap is
/// already owed its buy, which still lands.
pub const UNBALANCED: &str = "allocations: weights sum to";

/// Bots::DcaMultiAsset::Allocatable#allocations_balanced?: a market-cap basket does not own its weights; a manual one's
/// slider total (Array#sum) is within the tolerance of one. Not a basket: true.
pub fn allocations_balanced(bot: &Bot) -> bool {
    if bot.bot_type != "Bots::DcaMultiAsset" || bot.weighting() == "market_cap" { return true; }
    let mut weights: Vec<f64> = bot.allocations().unwrap_or_default().into_iter().map(|(_, w)| w).collect();
    // PLAN index-as-ingredient §3.2: Σ allocations + Σ group weights.
    if bot.stored_groups() { weights.extend(bot.composition().into_iter().flat_map(|c| c.groups).map(|g| g.weight)); }
    (crate::v2::float_sum(&weights) - 1.0).abs() <= ALLOCATION_TOLERANCE
}

/// bot_reasons, less UNBALANCED: rebalances, liquidations and redeploys do not require weights summing to 100 %.
pub fn rebalance_reasons(c: &Connection, bot: &Bot) -> Result<Vec<String>, EngineError> {
    Ok(bot_reasons(c, bot)?.into_iter().filter(|r| !r.starts_with(UNBALANCED)).collect())
}
/// Unported operations still refuse admission. Liquidation and redeploy states are admitted and stand trading down inside the engine.
const PENDING_KEYS: [&str; 1] = ["rebalance_pending"];

const UNKNOWN_STATUS: &str = "row(s) with a status 2.x never writes";
const AMBIGUOUS_HALT: &str = "rebalance_pending in phase \"ambiguous\"";
const ABANDONED_REBALANCE: &str = "abandoned REBALANCE order(s) (fill unknown)";

fn halt_reason(reason: &str) -> bool { reason == AMBIGUOUS_HALT || reason.ends_with(ABANDONED_REBALANCE) }

pub(crate) fn set(v: &Value) -> bool { !matches!(v, Value::Null | Value::Bool(false)) && v != "false" && v != 0 && v != "" }

/// Work only 2.x carries out: Bot::LiquidationState#liquidation_in_flight?, Bot::Composition::Redeployable#redeploy_in_flight?,
/// Bot::EvaluateRebalancersJob's candidates. Each rule covers the statuses 2.x handles it for. The pending keys stay on
/// every status: 2.x's automatic legs skip deleted/archived bots, but its halt resolutions (Bots::*ResolutionsController,
/// Bot::Resolve*Job) take any bot, and an archived bot's page offers them.
fn v2_work(c: &Connection, bot: &Bot) -> Result<Vec<Reason>, EngineError> {
    let mut r = vec![];
    // Transaction.statuses is submitted, failed, skipped. Any other status proves neither a fill nor a rejection: the order
    // may still be working at the venue, whatever this bot's own status.
    let unknown: i64 = c.query_row("SELECT count(*) FROM transactions WHERE bot_id = ?1 AND (status IS NULL OR status NOT IN (0, 1, 2))", [bot.id], |r| r.get(0))?;
    if unknown > 0 { r.push(why(Kind::Work(Work::UnknownStatus), format!("{unknown} {UNKNOWN_STATUS}"))); }
    // Slice 6b, plan CB T4: threshold rebalancing runs here for a basket or index bot on every venue (rebalance.rs, run::run_rebalances). Its
    // pending swap is admitted in a phase this engine resumes (selling, buying), or halted ambiguous
    // (idle until the owner resolves it through Resume, including halts inherited from 2.x).
    let rebalances = rebalances_here(bot);
    // Deliberately broader than 2.x's automatic jobs: a false refusal costs one check message, a takeover mid-liquidation costs money.
    for key in PENDING_KEYS {
        if bot.transient.get(key).is_none_or(Value::is_null) { continue; }
        if key == super::rebalance::PENDING_KEY && rebalances {
            match super::rebalance::pending(&bot.transient) {
                Ok(Some(p)) if [super::rebalance::PHASE_SELLING, super::rebalance::PHASE_BUYING].contains(&p.phase.as_str()) => continue,
                Ok(None) => continue,
                Ok(Some(p)) => { r.push(why(Kind::Work(Work::Pending), format!("rebalance_pending in phase {:?}", p.phase))); continue; }
                Err(e) => { r.push(why(Kind::Work(Work::Pending), format!("{e:?}"))); continue; }
            }
        }
        r.push(why(Kind::Work(Work::Pending), key));
    }
    // Bot::EvaluateRebalancersJob#candidates: REBALANCEABLE_TYPES, `.where.not(status: %i[deleted archived])`. A stopped bot still rebalances.
    let rebalanceable = matches!(bot.bot_type.as_str(), "Bots::DcaIndex" | "Bots::DcaMultiAsset") && !matches!(bot.status, BotStatus::Deleted | BotStatus::Archived);
    if rebalanceable && bot.settings.get("rebalance_enabled").is_some_and(set) {
        // Work, not a setting: a stopped basket or index bot still rebalances, so this keeps refusing it after a stop.
        if let Err(e) = super::rebalance::threshold(&bot.settings) { r.push(why(Kind::Work(Work::Rebalancing), format!("{e:?}"))); }
    }
    let non_regular: i64 = c.query_row(
        "SELECT count(*) FROM transactions WHERE bot_id = ?1 AND transaction_type NOT IN ('REGULAR', 'LIQUIDATION', 'REDEPLOY') AND NOT (?2 AND transaction_type = 'REBALANCE') \
         AND status = 0 AND external_status IN (0, 1)",
        params![bot.id, rebalances], |r| r.get(0))?;
    if non_regular > 0 { r.push(why(Kind::Work(Work::Waiting), format!("{non_regular} waiting LIQUIDATION/REDEPLOY/REBALANCE order(s)"))); }
    // An abandoned REBALANCE leg (RULING-B2B-R1 item 1) has an unknown fill and 2.x trades on: the flight cash may already be
    // the asset, and 2.x cannot account for it. Only an otherwise supported ambiguous halt is admitted idle for
    // resolution below; D-A6-ATTESTED records the rows the owner explicitly resolves. An abandoned REDEPLOY
    // is admitted since 6c-4: its spend counts what it asked for, and the engine halts on it.
    let n: i64 = c.query_row("SELECT count(*) FROM transactions WHERE bot_id = ?1 AND transaction_type = 'REBALANCE' AND external_status = 4 AND id NOT IN (SELECT value FROM json_each(COALESCE(json_extract((SELECT transient_data FROM bots WHERE id=?1),'$.rust_rebalance_resolved_orders'),'[]')))",
                             [bot.id], |r| r.get(0))?;
    if n > 0 { r.push(why(Kind::Work(Work::Abandoned), format!("{n} {ABANDONED_REBALANCE}"))); }
    buy_only_work(c, bot, &mut r)?;
    Ok(r)
}

/// The operations a buy-only broker (`registry::Row::sells` false) does not run, whatever the bot's status: rebalancing on or a
/// swap pending, a liquidation or a redeploy asked for.
fn buy_only_work(c: &Connection, bot: &Bot, r: &mut Vec<Reason>) -> Result<(), EngineError> {
    if !buy_only(c, bot)? || matches!(bot.status, BotStatus::Deleted) { return Ok(()); }
    if bot.settings.get("rebalance_enabled").is_some_and(set) { r.push(only_buys("rebalance_enabled")); }
    for key in [super::rebalance::PENDING_KEY, super::liquidation::REQUEST_KEY, super::redeploy::REQUEST_KEY] {
        if bot.transient.get(key).is_some_and(|v| !v.is_null()) { r.push(why(Kind::Work(Work::Pending), format!("{key} on {ONLY_BUYS}"))); }
    }
    Ok(())
}
pub(crate) const ONLY_BUYS: &str = "an exchange this build only buys on";
fn only_buys(setting: &str) -> Reason { why(Kind::Feature(Feature::Setting(setting.into())), format!("{setting} on {ONLY_BUYS}")) }
fn buy_only(c: &Connection, bot: &Bot) -> Result<bool, EngineError> {
    let exchange: Option<String> = c.query_row("SELECT type FROM exchanges WHERE id = ?1", [bot.exchange_id], |r| r.get(0)).optional()?;
    Ok(exchange.as_deref().is_some_and(crate::venue::registry::buy_only))
}

/// Whether this engine rebalances the bot: a basket or index bot (Bot::EvaluateRebalancersJob's REBALANCEABLE_TYPES). Bot::Rebalancer
/// names no venue, and `admission` refuses every venue this engine does not run (plan CB T4).
fn rebalances_here(bot: &Bot) -> bool { matches!(bot.bot_type.as_str(), "Bots::DcaIndex" | "Bots::DcaMultiAsset") }

pub fn bot_reasons(c: &Connection, bot: &Bot) -> Result<Vec<String>, EngineError> {
    bot_reasons_typed(c, bot).map(texts)
}

/// `bot_reasons`, each with its kind.
pub fn bot_reasons_typed(c: &Connection, bot: &Bot) -> Result<Vec<Reason>, EngineError> {
    bot_reasons_with(c, bot)
}

/// Admission checks the opposite direction before accepting an active flip rule. Runtime install checks
/// only require the current direction: the tick refuses an ineligible target without stopping the engine.
/// Deleted and archived bots cannot fire rules; check_install still checks their outstanding work.
fn flip_rule_reasons(c: &Connection, bot: &Bot) -> Result<Vec<Reason>, EngineError> {
    if matches!(bot.status, BotStatus::Deleted | BotStatus::Archived) { return Ok(vec![]); }
    for (kind, _) in conditions::TRIGGERS {
        let prefix = kind.prefix(bot.selling());
        if bot.settings.get(format!("{prefix}ed")) != Some(&Value::Bool(true)) || bot.support(kind, bot.selling()) != Support::Implemented { continue; }
        let action = conditions::action(&bot.settings, prefix);
        if matches!(action.as_str(), "start_selling" | "start_buying") {
            let mut target = bot.clone();
            if bot.settings.get("smart_intervaled") == Some(&Value::Bool(true)) {
                // Match flip_in's split clamp under the current direction, without writing the draft.
                let mut draft = crate::web::bot::draft::Draft::load(c, bot.user_id, bot.id, "en")
                    .map_err(|e| match e { crate::web::WebError::Engine(e) => e, other => EngineError::Data(format!("{other:?}")) })?
                    .ok_or_else(|| EngineError::Data("flip admission bot disappeared".into()))?;
                draft.clamp_smart_interval_splits();
                for key in ["smart_interval_quote_amount", "smart_interval_base_amount"] {
                    if let Some(value) = draft.candidate.settings.get(key) { target.settings[key] = value.clone(); }
                }
            }
            target.settings["direction"] = Value::String(if bot.selling() { "buying" } else { "selling" }.into());
            // Each of the target's reasons keeps its own text; the kind says which switch turns the bot, and which way.
            return Ok(bot_reasons_typed(c, &target)?.into_iter().map(|inner| {
                why(Kind::Flip { condition: format!("{prefix}ed"), to_selling: !bot.selling(), inner: Box::new(inner.clone()) }, inner.text)
            }).collect());
        }
    }
    Ok(vec![])
}

fn bot_reasons_with(c: &Connection, bot: &Bot) -> Result<Vec<Reason>, EngineError> {
    bot.validate_times()?;
    model::merged_history_cutoff(c, bot)?;
    let mut r = v2_work(c, bot)?;
    // Nothing else in such a history can be read (the shared row reader refuses it): name it and stop.
    if r.iter().any(|reason| reason.ends_with(UNKNOWN_STATUS)) { return Ok(r); }
    if bot.bot_type == model::SIGNAL_TYPE { signal_reasons(c, bot, &mut r)?; return Ok(r); }
    // PLAN-A23: what the start's conversion kept is never run. A malformed transaction time stays unreadable first.
    if super::single_asset::legacy(bot) {
        crate::figures::fill::validate_row_times(c, bot.id).map_err(|e| EngineError::Data(format!("{e:?}")))?;
        let skip = super::single_asset::skip(c, bot)?;
        r.push(why(Kind::Legacy(skip.clone()), format!("a single-asset bot not converted ({})", skip.text())));
        return Ok(r);
    }
    let index = bot.bot_type == "Bots::DcaIndex";
    if !index && bot.bot_type != "Bots::DcaMultiAsset" { r.push(why(Kind::Feature(Feature::BotType(bot.bot_type.clone())), format!("type {} (only DCA baskets and index bots)", bot.bot_type))); }
    let exchange: Option<String> = c.query_row("SELECT type FROM exchanges WHERE id = ?1", [bot.exchange_id], |r| r.get(0)).optional()?;
    let broker = exchange.as_deref().is_some_and(crate::venue::registry::stock_type);
    let members = if bot.stored_groups() { grouped_reasons(c, bot, broker, &mut r)? }
                  else if bot.has_groups() { index_reasons(c, bot, broker, &mut r)? } else { composition_reasons(bot, &mut r) };
    let selling = bot.settings.get("direction").is_some_and(|v| v == "selling");
    if let Some(text) = admission(exchange.as_deref(), index, selling) { r.push(why(admission_kind(exchange.as_deref()), text)); }
    match bot.settings.get("direction") {
        None | Some(Value::Null) => {}, Some(v) if v == "buying" => {},
        Some(v) if v == "selling" => sell_reasons(c, bot, broker, &mut r)?,
        Some(d) => r.push(why(Kind::Settings, format!("direction {d}"))),
    }
    let only_buying = buy_only(c, bot)?;
    if only_buying && selling { r.push(only_buys("direction selling")); }
    if only_buying && bot.limit_ordered() { r.push(only_buys("limit_ordered")); }
    if let Some(obj) = bot.settings.as_object() {
        for (k, v) in obj {
            let flag = k.ends_with("_limited") || k.ends_with("_ordered") || k.ends_with("_intervaled");
            if !flag || !set(v) || SUPPORTED_FLAGS.contains(&k.as_str()) { continue; }
            match Rule::of_flag(k) {
                Some((rule, selling)) => r.extend(rule_reason(c, bot, k, v, rule, selling)),
                None => r.push(why(Kind::Feature(Feature::Setting(k.clone())), k.clone())),
            }
        }
    }
    // D-START-ANCHOR-STARTED: a started bot's schedule and carry read started_at only, so no starting-time state is refused.
    if bot.settings.get("smart_intervaled").is_some_and(set) && !bot.smart_quote_amount().is_some_and(|a| a > 0.0) {
        r.push(why(Kind::Settings, "smart interval amount missing, not a JSON number, or not positive"));
    }
    if bot.limit_ordered() && bot.limit_distance().is_none() { r.push(why(Kind::Settings, "limit_order_pcnt_distance is not a number")); }
    if BOT_WORKING.contains(&bot.status) && bot.started_at_us()?.is_none() { r.push(why(Kind::Settings, "started_at missing (never ticks)")); }
    if bot.interval().is_none() { r.push(why(Kind::Settings, "interval")); }
    if !bot.quote_amount().is_some_and(|q| q > 0.0) { r.push(why(Kind::Settings, "quote_amount")); }
    // The wash-sale rule is enforced by the legs themselves (engine::wash), so it is no reason.
    if c.query_row("SELECT 1 FROM users WHERE id = ?1", [bot.user_id], |_| Ok(())).optional()?.is_none() { r.push(why(Kind::Owner, "user not found")); }
    if bot.quote_amount_limited() {
        if let Err(e) = bot.quote_amount_limit() { r.push(why(Kind::Settings, e)); }
        if let Err(e) = bot.quote_amount_limit_enabled_at_us() { r.push(why(Kind::Settings, e)); }
    }
    if bot.base_amount_limited() {
        if let Err(e) = bot.base_amount_limit() { r.push(why(Kind::Settings, e)); }
        if let Err(e) = bot.base_amount_limit_enabled_at_us() { r.push(why(Kind::Settings, e)); }
    }
    history_reasons(c, bot, &mut r)?;
    member_reasons(c, bot, broker, &members, &mut r)?;
    // AUDIT #6: a readable halt and its abandoned rows can be served for owner resolution. The
    // pending state still bars both DCA and rebalancing. Every other eligibility check must pass,
    // with the usual allocation exception for a basket that does not tick.
    if rebalances_here(bot)
        && super::rebalance::pending(&bot.transient).is_ok_and(|p| p.is_some_and(|p| p.phase == super::rebalance::PHASE_AMBIGUOUS))
        && r.iter().all(|reason| halt_reason(reason) || (!BOT_WORKING.contains(&bot.status) && reason.starts_with(UNBALANCED))) {
        r.retain(|reason| !halt_reason(reason));
    }
    // The walk must read; every recorded split applied (the last instant the figures represent), so no clock is read here.
    let sold: bool = c.query_row("SELECT EXISTS (SELECT 1 FROM transactions WHERE bot_id = ?1 AND side = 1)", [bot.id], |r| r.get(0))?;
    if (broker || sold) && r.is_empty() {
        if let Err(e) = super::basket::walk(c, bot, DateTime::from_timestamp_nanos(i64::MAX)) {
            // A swap whose pending sell or buy closed before its figures are known: admitted awaiting them. The DCA tick stands
            // down while it is pending; the rebalance fire re-reads that row before anything else is decided.
            if !super::rebalance::awaiting_figures(c, bot)? { return Err(e); }
            return Ok(r);
        }
    }
    if r.is_empty() { super::accounting::validate_stored_amounts(&bot.settings, &bot.transient)?; super::accounting::quote_amount_available_num(c, bot)?; }
    Ok(r)
}

/// A rule's switch that is set (`key`, `value`), by what this build does with it on the bot's kind (conditions::support):
/// inapplicable is inert (an index bot's sell side and flips, a signal bot's flips); unsupported actions are refused by name.
/// Implemented rules run with values 2.x compares. A trigger switch set to
/// anything but `true` (which 2.x reads as off) is refused, as every flag outside the slice. The cap's own checks follow.
fn rule_reason(c: &Connection, bot: &Bot, key: &str, value: &Value, rule: Rule, selling: bool) -> Option<Reason> {
    let support = bot.support(rule, selling);
    if support == Support::Inapplicable { return None; }
    if rule == Rule::Cap { return (support == Support::NotImplemented).then(|| why(Kind::Feature(Feature::Setting(key.into())), key)); }
    if value != &Value::Bool(true) { return Some(why(Kind::Settings, key)); }
    let action = conditions::action(&bot.settings, key.strip_suffix("ed").unwrap_or(key));
    match support {
        Support::NotImplemented if action != "pause" => Some(why(Kind::Feature(Feature::Action { setting: key.into(), action: action.clone() }), format!("{key} with the {action} action (unsupported action)"))),
        Support::NotImplemented => Some(why(Kind::Feature(Feature::Setting(key.into())), key)),
        _ => {
            if rule != Rule::Price {
                let exchange = c.query_row("SELECT type FROM exchanges WHERE id = ?1", [bot.exchange_id], |r| r.get::<_, String>(0)).ok();
                if !exchange.as_deref().and_then(crate::venue::registry::row).is_some_and(|r| r.condition_candles) {
                    return Some(why(Kind::Feature(Feature::ConditionCandles(key.into())), format!("{key}: condition candles are not supported on this exchange")));
                }
            }
            bot.condition_rule(rule, selling).err().map(|e| why(Kind::Settings, e))
        },
    }
}

/// Which bots this build runs, by venue, class and member count: the one rule the engine's guard and the bot pages
/// (web::bot::refusal) both apply, so a page is never served for a bot the engine refuses. Kraken, Binance, Binance.US, KuCoin, Bitvavo, Gemini, Bitget, MEXC, Hyperliquid, Bybit, Bitrue, Coinbase and BingX take
/// buying baskets and index bots of any size (P1-T0, plan CI, plan K O6); an index bot never sells (Bots::DcaIndex is not
/// Bot::Reversible); a basket of any size sells on every venue (6a, 6b, plan CB T3: the ranked DCA-out is venue-neutral).
/// What else a bot needs (its amount limit on Kraken/Binance, market-cap weights) is each side's own named reason.
pub fn admission(exchange: Option<&str>, index: bool, selling: bool) -> Option<&'static str> {
    // The text names the venues whose registry rows trade; a venue's slice extends it with its row.
    if exchange.is_none_or(|e| crate::venue::registry::trading_rules(e).is_none()) { return Some("a bot on an exchange other than Alpaca, Kraken, Binance, Binance.US, KuCoin, Bitvavo, Gemini, Bitget, MEXC, Hyperliquid, Bybit, Bitrue, Coinbase and BingX") }
    if selling && index { Some("an index bot that sells") } else { None }
}

/// Which of `admission`'s refusals it is, for a bot it refuses: the exchange, or an index bot that sells.
fn admission_kind(exchange: Option<&str>) -> Kind {
    if exchange.is_none_or(|e| crate::venue::registry::trading_rules(e).is_none()) { Kind::Exchange } else { Kind::Feature(Feature::IndexSelling) }
}

/// Which signal bots this build runs, by venue: the one rule the engine's guard and the signal bot's pages
/// (web::bot::signal::refusal) both apply. Every venue whose registry row trades runs them (plan A5: the recorded decision grids
/// grid-signal records each); any other venue is named.
pub fn signal_admission(exchange: Option<&str>) -> Option<&'static str> {
    if exchange.is_some_and(|e| crate::venue::registry::trading_rules(e).is_some()) { return None; }
    Some("a signal bot on an exchange other than Alpaca, Kraken, Binance, Binance.US, KuCoin, Bitvavo, Gemini, Bitget, MEXC, Hyperliquid, Bybit, Bitrue, Coinbase and BingX")
}

/// Bots::Signal (plan 8d T1): one pair, traded by its webhook rules (engine::signal), never ticked. Refused, by name: a
/// venue `signal_admission` refuses; a setting, a rule or a waiting call this build does not read; no ticker for the pair,
/// or one with more decimals than the pages round to; history rows other than its own REGULAR orders (history_reasons).
/// The wash-sale rule is no reason: a locked buy consumes its call (engine::signal). A basket's interval, amount and
/// allocations are not asked of it.
fn signal_reasons(c: &Connection, bot: &Bot, r: &mut Vec<Reason>) -> Result<(), EngineError> {
    let exchange: Option<String> = c.query_row("SELECT type FROM exchanges WHERE id = ?1", [bot.exchange_id], |r| r.get(0)).optional()?;
    if let Some(text) = signal_admission(exchange.as_deref()) { r.push(why(Kind::Exchange, text)); }
    let broker = exchange.as_deref().is_some_and(crate::venue::registry::stock_type);
    let id = |key: &str| bot.settings.get(key).and_then(Value::as_i64);
    let (Some(base), Some(_)) = (id("base_asset_id"), id("quote_asset_id")) else {
        r.push(why(Kind::Settings, "settings: base_asset_id or quote_asset_id missing or not an id"));
        return Ok(());
    };
    match model::signals(c, bot.id) {
        Err(e) => r.push(why(Kind::Settings, format!("a signal rule this build does not read ({e:?})"))),
        Ok(rules) => if buy_only(c, bot)? && rules.iter().any(|s| s.enabled && s.side == crate::venue::Side::Sell) { r.push(only_buys("a sell signal")); },
    }
    if let Err(e) = bot.signal_calls() { r.push(why(Kind::Settings, format!("{e:?}"))); }
    // The same rule set as every kind: what this build does not run on a signal bot is refused by name.
    if let Some(obj) = bot.settings.as_object() {
        for (k, v) in obj {
            if !set(v) { continue; }
            if let Some((rule, selling)) = Rule::of_flag(k) { r.extend(rule_reason(c, bot, k, v, rule, selling)); }
        }
    }
    // D-SIG-CAP: the cap a signal bot runs reads as a basket's does.
    if bot.quote_amount_limited() {
        if let Err(e) = bot.quote_amount_limit() { r.push(why(Kind::Settings, e)); }
        if let Err(e) = bot.quote_amount_limit_enabled_at_us() { r.push(why(Kind::Settings, e)); }
    }
    // The wash-sale rule is enforced by the legs themselves (engine::wash), so it is no reason.
    if c.query_row("SELECT 1 FROM users WHERE id = ?1", [bot.user_id], |_| Ok(())).optional()?.is_none() { r.push(why(Kind::Owner, "user not found")); }
    history_reasons(c, bot, r)?;
    // The pair's ticker on this venue, within the decimals the pages round to. Its asset: a plain cryptocurrency, or a stock (Alpaca's catalog,
    // whatever its instrument type: the pair's sizing and its market clock are the venue's, never a basket's split walk).
    let Some(t) = model::ticker_for(c, bot)? else { r.push(why(Kind::Asset(Some(base)), format!("no ticker for the asset {base} on this venue"))); return Ok(()) };
    let max = crate::web::bot::MAX_DECIMALS;
    if [t.base_decimals, t.quote_decimals, t.price_decimals].iter().any(|d| !(0..=max).contains(d)) { r.push(why(Kind::Asset(Some(base)), format!("a ticker with more than {max} decimals"))); }
    let (category, instrument): (Option<String>, Option<String>) = c.query_row("SELECT category, instrument_type FROM assets WHERE id = ?1", [base], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let crypto = category.as_deref() == Some("Cryptocurrency") && instrument.is_none() && !buy_only(c, bot)?;
    let stock = broker && category.as_deref() == Some("Stock");
    if !crypto && !stock {
        r.push(why(Kind::Asset(Some(base)), format!("asset category {} / instrument {} (only plain cryptocurrencies, and stocks on Alpaca)", category.unwrap_or_default(), instrument.unwrap_or_default())));
    }
    Ok(())
}

/// Selling: a one-asset basket on Kraken, Binance or Alpaca (slice 6a, one_asset_sell_orders_data), or a wider Alpaca basket
/// (6b, the ranked DCA-out of get_sell_orders_data), sized from the sell sentence and scheduled on the sell cadence. Refused
/// (beyond `admission`): rows on another venue outside Alpaca (there live_free_balance caps a sale at this venue's own
/// units), and a sell cadence no schedule here can hold.
fn sell_reasons(c: &Connection, bot: &Bot, broker: bool, r: &mut Vec<Reason>) -> Result<(), EngineError> {
    // #710: placed on another venue, or another account of this one.
    let foreign: i64 = match super::polling::orders_of_bot(c, bot.id, "transactions")?.as_str() {
        "0" => c.query_row("SELECT count(*) FROM transactions WHERE bot_id = ?1 AND status = 0 AND exchange_id != ?2", params![bot.id, bot.exchange_id], |r| r.get(0))?,
        mine => c.query_row(&format!("SELECT count(*) FROM transactions WHERE bot_id = ?1 AND status = 0 AND NOT coalesce({mine}, 0)"), [bot.id], |r| r.get(0))?,
    };
    if foreign > 0 && !broker { r.push(why(Kind::History(History::ForeignSells), format!("selling with {foreign} order(s) placed on another venue"))); }
    if let Some(v) = bot.settings.get("sell_interval").filter(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty())) {
        if v.as_str().and_then(super::schedule::Interval::parse).is_none() { r.push(why(Kind::Settings, format!("sell_interval {v}"))); }
    }
    for key in ["sell_amount", "sell_quote_amount", "smart_interval_base_amount"] {
        if let Some(v) = bot.settings.get(key).filter(|v| !v.is_null()) {
            if !(v.is_number() || v.as_str().is_some_and(|s| s.trim().is_empty() || crate::v2::BigDec::parse(s.trim()).is_ok())) { r.push(why(Kind::Settings, format!("{key} is not a number"))); }
            if super::schedule::to_d(v).is_some_and(|d| d < crate::v2::BigDec::zero()) { r.push(why(Kind::Settings, format!("{key} is negative"))); }
        }
    }
    // The span between two sells, as the web bounds a working bot's (MIN_SPAN_SECONDS, MAX_SPAN_SECONDS).
    let seconds = bot.effective().map(|e| e.seconds());
    if !seconds.is_some_and(|s| (crate::web::bot::MIN_SPAN_SECONDS..=crate::web::bot::MAX_SPAN_SECONDS).contains(&s)) {
        r.push(why(Kind::Settings, "a sell cadence under a second or over a thousand years"));
    }
    Ok(())
}

/// settings.allocations: what 2.x would start, within what this build ports (manual or market-cap weights, 1..MAX_ASSETS members on
/// every venue). Returns the member asset ids in settings order.
fn composition_reasons(bot: &Bot, r: &mut Vec<Reason>) -> Vec<i64> {
    // A basket stored with index groups may name no asset (a lone index); its groups count as ingredients.
    let groups = if bot.stored_groups() { bot.composition().map_or(0, |c| c.groups.len()) } else { 0 };
    let a = match bot.allocations() {
        Some(a) => a,
        // Absent (or `{}`, read above) beside a group; an explicit null is unreadable (Codex 2b r1).
        None if groups > 0 && bot.settings.get("allocations").is_none() => vec![],
        None => {
            r.push(why(Kind::Allocations(Allocations::Unreadable), "allocations: an asset id or a weight this build does not read"));
            return vec![];
        }
    };
    if a.is_empty() && groups == 0 { r.push(why(Kind::Allocations(Allocations::Empty), "allocations: none")); }
    let n = a.len() + groups;
    if n > MAX_ASSETS { r.push(why(Kind::Allocations(Allocations::TooMany(n)), format!("allocations: {n} assets (at most {MAX_ASSETS})"))); }
    // Bots::DcaMultiAsset::Allocatable#allocations_balanced?.
    if a.iter().any(|(_, w)| *w < 0.0) { r.push(why(Kind::Allocations(Allocations::Negative), "allocations: a negative weight")); }
    if !allocations_balanced(bot) {
        let mut w: Vec<f64> = a.iter().map(|(_, w)| *w).collect();
        if groups > 0 { w.extend(bot.composition().into_iter().flat_map(|c| c.groups).map(|g| g.weight)); }
        let sum = crate::v2::float_sum(&w);
        r.push(why(Kind::Allocations(Allocations::Unbalanced(sum.to_string())), format!("{UNBALANCED} {sum}, not 1")));
    }
    // Keys that name one id ("7", "07") would make the basket carry one asset as two members.
    let ids: Vec<i64> = a.into_iter().map(|(id, _)| id).collect();
    for (i, id) in ids.iter().enumerate() {
        if ids[..i].contains(id) && !ids[i + 1..].contains(id) { r.push(why(Kind::Allocations(Allocations::Duplicate(*id)), format!("allocations: asset {id} listed more than once"))); }
    }
    ids
}

/// The normalized walk covers REGULAR buys/sells, merged rows and composition bots' REBALANCE/LIQUIDATION/REDEPLOY rows.
/// Splits are no reason: the walk applies them (engine::splits), and a split it cannot size or trust stands the tick
/// down. D-SPLIT-NEVER-A-COIN keeps a security's split off a coin, so an all-crypto bot is read like any other.
fn history_reasons(c: &Connection, bot: &Bot, r: &mut Vec<Reason>) -> Result<(), EngineError> {
    crate::figures::fill::validate_row_times(c,bot.id).map_err(|e|EngineError::Data(format!("{e:?}")))?;
    order_kind_reasons(c, bot, r)
}

/// The kinds of order a bot's history holds that this build does not read: special rows outside what
/// special_reasons admits, legacy waiting imported rows, and orders without an asset. A terminal imported row
/// (Bot::Exportable#import_orders_csv writes closed ones) is read by every reader as any submitted REGULAR row, as in 2.x.
/// D-IMP-OPEN: before 92e1c5871 the importer mapped the CSV status, so it could write open or unknown rows; 2.x never
/// polls them nor cancels them, and leaves them waiting
/// forever: failed cancels at each flip, phantom reservations, caps counting them open. That is not ported: refused by name.
fn order_kind_reasons(c: &Connection, bot: &Bot, r: &mut Vec<Reason>) -> Result<(), EngineError> {
    let (imported, no_asset): (i64, i64) = c.query_row(&format!(
        "SELECT coalesce(sum({} LIKE 'imported_%' AND (external_status IS NULL OR external_status NOT IN (2, 3, 4))), 0), \
                coalesce(sum((transaction_type = 'REGULAR' OR status = 0) AND base_asset_id IS NULL), 0) FROM transactions WHERE bot_id = ?1", crate::venue_ids::order_id(c, "transactions")?),
        [bot.id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    // Sell rows are no refusal on any venue: off Alpaca the same normalized walk reads them (tests/eligibility.rs proves it
    // on Kraken and Binance), and bot_reasons_with runs it for such a history before accepting it.
    special_row_reasons(c, bot, r)?;
    if imported > 0 { r.push(why(Kind::History(History::ImportedOpen), format!("{imported} legacy imported row(s) left open (2.x never polls or settles them)"))); }
    if no_asset > 0 { r.push(why(Kind::History(History::NoAsset), format!("{no_asset} order(s) recorded without base_asset_id"))); }
    Ok(())
}

/// Rebalance, liquidation and redeploy history is read on every composition bot (6b, 6c-2, 6c-4); the walk books them.
fn special_row_reasons(c: &Connection, bot: &Bot, r: &mut Vec<Reason>) -> Result<(), EngineError> {
    if bot.bot_type == "Bots::DcaMultiAsset" || bot.bot_type == "Bots::DcaIndex" { return special_reasons(c, bot, r); }
    let other: i64 = c.query_row("SELECT count(*) FROM transactions WHERE bot_id = ?1 AND transaction_type <> 'REGULAR'", [bot.id], |r| r.get(0))?;
    if other > 0 { r.push(why(Kind::History(History::SpecialRows), format!("{other} REBALANCE/LIQUIDATION/REDEPLOY row(s) in its history"))); }
    Ok(())
}

/// The special rows of a bot's history the engine does not read (special_row_reasons, the rule its guard applies). The web
/// pages refuse a bot by it (web/bot/mod.rs `refusal`), so a page never refuses a history the engine reads. The guard's
/// other refusals stand at the start itself.
pub fn unread_special_rows(c: &Connection, bot: &Bot) -> Result<Vec<String>, EngineError> {
    let mut r = vec![];
    special_row_reasons(c, bot, &mut r)?;
    Ok(texts(r))
}

/// What of an index bot's special history the walk does not read as 2.x writes it. Waiting, pending and abandoned rows
/// are v2_work's; a rejected row that executed nothing is ignored, as 2.x's `submitted` scope ignores it.
fn special_reasons(c: &Connection, bot: &Bot, r: &mut Vec<Reason>) -> Result<(), EngineError> {
    let (kinds, sides, statuses): (i64, i64, i64) = c.query_row(
        "SELECT coalesce(sum(transaction_type NOT IN ('LIQUIDATION', 'REBALANCE', 'REDEPLOY')), 0), \
                coalesce(sum((transaction_type = 'LIQUIDATION' AND side IS NOT 1) OR (transaction_type = 'REDEPLOY' AND side IS NOT 0) \
                             OR side IS NULL OR side NOT IN (0, 1)), 0), \
                coalesce(sum(external_status IS NULL OR external_status NOT IN (0, 1, 2, 3, 4)), 0) \
         FROM transactions WHERE bot_id = ?1 AND status = 0 AND transaction_type <> 'REGULAR'",
        [bot.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    if kinds > 0 { r.push(why(Kind::History(History::SpecialRows), format!("{kinds} row(s) of an unsupported transaction type"))); }
    if sides > 0 { r.push(why(Kind::History(History::SpecialRows), format!("{sides} special row(s) with a side 2.x never writes (LIQUIDATION buy, REDEPLOY sell or none)"))); }
    if statuses > 0 { r.push(why(Kind::History(History::SpecialRows), format!("{statuses} special row(s) with an unknown external status"))); }
    let executed = crate::figures::fill::rejected_special_executions(c, bot.id).map_err(|e| EngineError::Data(format!("{e:?}")))?;
    if executed > 0 { r.push(why(Kind::History(History::SpecialRows), format!("{executed} rejected LIQUIDATION/REDEPLOY/REBALANCE order(s) reporting an execution"))); }
    Ok(())
}

/// The venues whose trading of a tokenized pair is a recorded 2.x vector (plan B2): Hyperliquid's in
/// tests/hyperliquid_tokenized.rs (the recorded grid-hyperliquid-tokenized answers). A venue joins in the commit that records it.
pub const TOKENIZED_PROVEN: [&str; 1] = ["Exchanges::Hyperliquid"];

/// Every member's pair on this venue, and the composition rows 2.x's tick reads (bot_index_assets).
pub(crate) fn member_reasons(c: &Connection, bot: &Bot, broker: bool, members: &[i64], r: &mut Vec<Reason>) -> Result<(), EngineError> {
    let mut quote_checked = false;
    let buy_only = buy_only(c, bot)?;
    // A grouped basket's named assets are its own settings, judged as a basket's (PLAN index-as-ingredient §5).
    let named = if bot.stored_groups() { bot.asset_ids() } else { vec![] };
    for &asset_id in members {
        let Some(t) = model::ticker_for_asset(c, bot, asset_id)? else {
            // An index bot's stored rows are not what it trades: every derivation (the tick, the resync, the rebalance) seats
            // members from this venue's tickers alone and marks every other row out of the index (IndexAllocatable,
            // Allocatable), so a row without a ticker here, one a venue switch left, is a holding only. A basket's
            // members are its own settings and must trade here.
            if !bot.has_groups() || named.contains(&asset_id) { r.push(why(Kind::Asset(Some(asset_id)), format!("no ticker for the asset {asset_id} on this venue"))); }
            continue;
        };
        // An unbounded integer column used as a rounding scale: refused here, before any leg is sized with it.
        if let Err(e) = t.scales() { r.push(why(Kind::Asset(Some(asset_id)), e)); }
        // 2.x's crypto assets are category 'Cryptocurrency' (Exchange::Synchronizer). Stocks and ETFs are category Stock,
        // typed by instrument_type (MarketData::CATEGORY_BY_TYPE), and trade on Alpaca only. A legacy
        // `alpaca_<uuid>` asset is never refreshed by the listings sync, so nothing vouches for it.
        let (category, instrument, external_id): (Option<String>, Option<String>, Option<String>) = c.query_row(
            "SELECT category, instrument_type, external_id FROM assets WHERE id = ?1", [t.base_asset_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        // No 2.x bot path reads instrument_type (only tax does): a Cryptocurrency marked tokenized (PAXG, XAUT) trades as
        // any coin. A tokenized stock (the catalogue's category, or a tokenized instrument of another category) is refused until
        // a recorded vector proves its venue (B2). D-TOK-KRAKEN (A15): Rust sends Kraken's asset_class, but Kraken rebases an
        // xStock's balance, which no reader here follows, and the listing keeps every Kraken xStock untradable.
        // D-INDEX-TOP-N: an old stablecoin member remains a holding when composition removes it.
        // It must not refuse takeover/resync; index selection never seats it for a new buy.
        let index_stablecoin = bot.has_groups() && !named.contains(&asset_id)
            && super::index::stablecoin(category.as_deref(), external_id.as_deref().unwrap_or_default());
        let crypto = (category.as_deref() == Some("Cryptocurrency") || index_stablecoin) && !buy_only;
        let tokenized = category.as_deref() == Some("Tokenized Stock") || (!crypto && instrument.as_deref() == Some("tokenized"));
        let stock = broker && category.as_deref() == Some("Stock") && matches!(instrument.as_deref(), Some("stock" | "etf"))
            && !external_id.as_deref().unwrap_or_default().starts_with("alpaca_");
        // A tokenized stock (Hyperliquid's RWA listings, xStocks): 2.x trades it as any spot pair, with no bot path of its own
        // (the rebalancer's local_units reads it as splittable, tick.rs). It runs where a 2.x vector of a tokenized pair is
        // recorded; elsewhere it is refused (D-TOK-UNPROVEN), on Kraken for 2.x's own reason (D-TOK-KRAKEN).
        if tokenized && !stock {
            let venue = model::exchange_type(c, bot)?;
            if venue == "Exchanges::Kraken" {
                r.push(why(Kind::Asset(Some(asset_id)), "Kraken tokenized pair: xStock balances rebase (dividends, splits) and EEA accounts cannot trade them by API; not traded here"));
            } else if !TOKENIZED_PROVEN.contains(&venue.as_str()) {
                r.push(why(Kind::Asset(Some(asset_id)), format!("tokenized {} on {} (no recorded 2.x vector for tokenized pairs on this venue)", t.base_symbol, model::exchange_name(c, bot)?)));
            }
        } else if !crypto && !stock {
            r.push(why(Kind::Asset(Some(asset_id)), format!("asset category {} / instrument {} (only plain cryptocurrencies, and stocks and ETFs on Alpaca)",
                           category.unwrap_or_default(), instrument.unwrap_or_default())));
        }
        // Both Alpaca catalogs import only USD-quoted crypto (MarketData.sync_alpaca_crypto_listings_from_deltabadger!,
        // Exchange::SyncAlpacaAssetsJob), and Exchanges::Alpaca#get_balances resolves the quote from USD only. One quote per bot.
        if broker && !quote_checked && t.quote_symbol != "USD" { r.push(why(Kind::Asset(None), format!("quote {} (Alpaca: only USD)", t.quote_symbol))); }
        quote_checked = true;
    }
    // 2.x keeps a row per member (in_index) and per former member (exited: in_index false or NULL, outside the `in_index`
    // scope). An exited row is allowed. It is a holding only: the ledger walk counts its units, the split never
    // sees it (current_allocations reads in_index rows), and nothing buys it. Refusing it would let one mid-run delisting (the
    // tick marks the member exited) refuse the whole install and stop every bot. An in_index row for an asset outside
    // settings is an index asset.
    let mut s = c.prepare("SELECT asset_id FROM bot_index_assets WHERE bot_id = ?1 AND in_index = 1")?;
    let current = s.query_map([bot.id], |r| r.get::<_, i64>(0))?.collect::<Result<Vec<_>, _>>()?;
    let foreign = current.iter().filter(|a| !members.contains(a)).count();
    if !bot.has_groups() && foreign > 0 { r.push(why(Kind::History(History::IndexAssets), format!("index assets present ({foreign})"))); }
    Ok(())
}

pub fn check_install(c: &Connection) -> Result<Report, EngineError> { install(c, None) }

/// check_install, also collecting each finding on its own when `items` is given, each with its identity: every reason of a
/// working bot as "bot {id}: {reason}", a read error with its error, every other problem line whole, and for every bot it
/// refuses, each member's own findings ("bot {id} asset {asset}: …", member_findings), so that one member already refused
/// cannot mask the same damage to another.
fn install(c: &Connection, mut items: Option<&mut std::collections::BTreeSet<String>>) -> Result<Report, EngineError> {
    let mut report = Report::default();
    // 2.x's rules (a number-1 withdrawal rule's row mirrors Rust's store, and is the truth before a takeover's refill), and
    // the store's rules of accounts 2+, which 2.x's table cannot hold (#710).
    let others=if crate::engine::rules::table_exists(c,"exchange_account_rules")? {
        format!(" UNION ALL SELECT r.id,e.type,r.type FROM exchange_account_rules r JOIN exchange_accounts a ON a.id=r.account_id AND a.number<>1 LEFT JOIN exchanges e ON e.id=r.exchange_id WHERE r.status IN ({})",model::working_list())
    } else { String::new() };
    let mut rule_rows=c.prepare(&format!("SELECT r.id,e.type,r.type FROM rules r LEFT JOIN exchanges e ON e.id=r.exchange_id WHERE r.status IN ({}){others}",model::working_list()))?;
    for row in rule_rows.query_map([],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,Option<String>>(1)?,r.get::<_,String>(2)?)))? {
        let (id,exchange,kind)=row?;
        if kind!="Rules::Withdrawal" || !exchange.as_deref().and_then(crate::venue::registry::row).is_some_and(|v|v.withdraws) {
            report.problems.push(format!("rule {id}: withdrawals are not enabled for {}",exchange.as_deref().unwrap_or("this exchange")));
            report.rules.push(id);
        }
    }

    // Every status, archived and deleted included: archiving or deleting a bot leaves its orders at the venue,
    // and 2.x keeps accounting for them, so their pending work refuses the install like any other bot's.
    let mut s = c.prepare("SELECT id FROM bots ORDER BY id")?;
    let ids = s.query_map([], |r| r.get(0))?.collect::<Result<Vec<i64>, _>>()?;
    for id in ids {
        if super::retired::dropped(c, id)? { continue; }
        let (bot, reasons) = match model::load_bot(c, id).and_then(|b| bot_reasons_with(c, &b).map(|r| (b, r))) {
            Ok(x) => x,
            Err(e) => {
                if let Some(i) = items.as_deref_mut() { i.insert(format!("bot {id}: unreadable ({e:?})")); member_findings(c, id, i)?; }
                report.unreadable.push((id, format!("{e:?}")));
                continue;
            }
        };
        let working = BOT_WORKING.contains(&bot.status);
        if reasons.is_empty() {
            if working { report.eligible.push(id); }
            continue;
        }
        if working {
            report.problems.push(format!("bot {id} ({}): {}", bot.status.label(), reasons.join(", ")));
            if let Some(i) = items.as_deref_mut() { i.extend(reasons.iter().map(|r| format!("bot {id}: {r}"))); member_findings(c, id, i)?; }
            report.refused.push((id, reasons));
            continue;
        }
        // The same UNBALANCED exception as rebalance_reasons, used to admit rebalances, liquidations and redeploys:
        // a stopped bot does not tick, but either operation's orders still place, poll and settle.
        let rebalances = rebalances_here(&bot);
        let composition_only = rebalances && reasons.iter().all(|r| r.starts_with(UNBALANCED));
        // Imported rows are never polled, by 2.x or here (polling.rs): no work.
        let outstanding: i64 = c.query_row(&format!("SELECT count(*) FROM transactions WHERE bot_id = ?1 AND status = 0 AND external_status IN (0, 1) \
                                            AND ({o} IS NULL OR {o} NOT LIKE 'imported_%') AND {tracked} \
                                            AND NOT (?2 AND transaction_type IN ('REBALANCE', 'LIQUIDATION', 'REDEPLOY'))", o = crate::venue_ids::order_id(c, "transactions")?, tracked = super::retired::TRACKED), params![id, composition_only], |r| r.get(0))?;
        let mut work = v2_work(c, &bot)?;
        // bot_reasons admitted this halt with only the stopped-basket allocation exception left.
        if composition_only { work.retain(|reason| !halt_reason(reason)); }
        // A stopped bot still rebalances (run::run_rebalances), so whatever else it carries must be within the slice.
        if super::rebalance::candidate(&bot) && rebalances && !composition_only { work.push(why(Kind::Work(Work::Rebalancing), "rebalancing")); }
        if outstanding > 0 { work.push(why(Kind::Work(Work::Outstanding), format!("{outstanding} outstanding order(s)"))); }
        if !work.is_empty() {
            report.problems.push(format!("bot {id} ({}) has work only the full app handles ({}); outside the slice: {}", bot.status.label(), work.join(", "), reasons.join(", ")));
            if let Some(i) = items.as_deref_mut() { i.extend(report.problems.last().cloned()); member_findings(c, id, i)?; }
            work.extend(reasons);
            report.held.push((id, work));
        }
    }
    Ok(report)
}

/// `check` and the takeover: check_install, plus each eligible bot's flip-rule target (refused), and its reference data
/// (staleness.rs), noted, never refused. D-UPGRADE-FRESHNESS-AT-TICK: in 3.0 only this engine refreshes reference data, and
/// its scheduler starts after the claim, so an install 2.x left stale must be taken over; the tick then refuses the stale
/// bot (tick.rs) and run.rs retries it every 5 minutes until its source's job completes a run.
pub fn check_install_at(c: &Connection, now: DateTime<Utc>) -> Result<Report, EngineError> {
    use super::staleness::{verdict, Verdict};
    let mut report = check_install(c)?;
    let mut fresh = vec![];
    for id in std::mem::take(&mut report.eligible) {
        let bot = model::load_bot(c, id)?;
        let reasons = flip_rule_reasons(c, &bot)?;
        if !reasons.is_empty() {
            report.problems.push(format!("bot {id} ({}): {}", bot.status.label(), reasons.join(", ")));
            report.refused.push((id, reasons));
            continue;
        }
        match verdict(c, &bot, now)? {
            Verdict::Stale(s) | Verdict::Unknown(s) => {
                let line = format!("bot {id} ({}): {}", bot.status.label(), s.message);
                super::log(&format!("[check] {line}"));
                report.notes.push(line);
            }
            Verdict::Fresh => {}
        }
        fresh.push(id);
    }
    report.eligible = fresh;
    Ok(report)
}

/// Why `check` and `serve` refuse an install, or why a write to `bots` must not commit (`guard`).
#[derive(Debug)]
pub enum Refusal {
    /// `check`'s problem lines, each naming the bot and the reason: "bot 7 (scheduled): price_limited".
    Ineligible(Vec<String>),
    /// Bot rows this build cannot read. Takeover refuses them, so no write may leave one behind.
    Unreadable(Vec<(i64, String)>),
    /// Bots with an unresolved order whose composition, asset, exchange or quote a write would change (`placement::stranded`).
    Reconciling(Vec<String>),
    /// What this build cannot trade, in `alpaca::preflight`'s words: a venue with no Rust code, no key.
    Untradable(Vec<String>),
    /// The check itself could not run.
    Failed(EngineError),
}

impl Refusal {
    /// `check`'s words, exactly: what `check` and `serve` print after "deltabadger: ".
    pub fn message(&self) -> String {
        match self {
            Self::Ineligible(problems) => format!("this install uses things only the full app runs:\n{}", problems.join("\n")),
            Self::Unreadable(rows) => format!("unreadable bot rows: {rows:?}"),
            Self::Reconciling(lines) => format!("an order is still being reconciled:\n{}", lines.join("\n")),
            Self::Untradable(problems) => format!("refusing to take this install over:\n{}", problems.join("\n")),
            Self::Failed(e) => format!("{e:?}"),
        }
    }

    /// The same lines on one line: the reason a refused write carries (the web's 422, `engine.write_refused`).
    pub fn reason(&self) -> String {
        match self {
            Self::Ineligible(lines) | Self::Reconciling(lines) | Self::Untradable(lines) => lines.join("; "),
            Self::Unreadable(rows) => rows.iter().map(|(id, e)| format!("bot {id}: unreadable ({e})")).collect::<Vec<_>>().join("; "),
            Self::Failed(_) => "the check could not be completed".into(), // the error itself is logged by `guard`
        }
    }
}

impl Report {
    /// The eligible bots, or why the install is refused: problems first, then unreadable rows, as `check` reports them.
    pub fn refusal(self) -> Result<Vec<i64>, Refusal> {
        if !self.problems.is_empty() { return Err(Refusal::Ineligible(self.problems)); }
        if !self.unreadable.is_empty() { return Err(Refusal::Unreadable(self.unreadable)); }
        Ok(self.eligible)
    }
}

/// THE guard. Every writer of `bots` outside the engine (the web UI now; MCP and REST
/// later) calls it inside its own `BEGIN IMMEDIATE` transaction (`model::immediate`), after its statements and before
/// `commit`, with the instance's `Cipher` (the web: `app.cipher`). `Ok`: commit. `Err`: roll back, and answer in the
/// caller's own shape (the web: 422 with `engine.write_refused` carrying `reason()`). It refuses, in this order: what
/// the engine does not run (`check`'s words); a write that would strand an unresolved order; what this build cannot
/// trade (`preflight`'s words: Kraken or Alpaca, a key present and readable). A write that skips it and makes the
/// install ineligible is caught by the engine's pass in one process (`run::step`'s debug assertion). When the check
/// itself fails, the real error is logged with `bot_id`, or for a background job when absent; `reason()` stays generic.
pub fn guard(tx: &Connection, cipher: &Cipher, bot_id: Option<i64>) -> Result<(), Refusal> {
    let failed = |e: EngineError| {
        let writer = bot_id.map_or_else(|| "a background job's write".to_string(), |id| format!("bot {id}"));
        crate::engine::log(&format!("guard failed for {writer}: {e:?}"));
        Refusal::Failed(e)
    };
    super::provider::bind_cipher(tx,cipher).map_err(failed)?;
    let eligible = check_install(tx).map_err(failed)?.refusal()?;
    let mut candidates = eligible.clone();
    if let Some(id) = bot_id.filter(|id| !candidates.contains(id)) { candidates.push(id); }
    for id in candidates {
        let bot = model::load_bot(tx, id).map_err(failed)?;
        let reasons = flip_rule_reasons(tx, &bot).map_err(failed)?;
        if !reasons.is_empty() { return Err(Refusal::Ineligible(texts(reasons))); }
    }
    reconciling(tx).map_err(failed)??;
    crate::venue::alpaca::preflight_after(tx, cipher, eligible, vec![]).map(|_| ()).map_err(Refusal::Untradable)
}

/// `guard` for a write that changes only user `user_id`'s bots, rules and keys (#710 Merge): what it refuses is judged on
/// that user's bots and rules alone, so another user's bot neither blocks the write nor reaches its answer. The same
/// checks in the same order: check_install's findings and unreadable bots, the flip rules, an order still being
/// reconciled, then preflight (on the user's eligible bots, and the lines it names for them).
pub fn guard_user(tx: &Connection, cipher: &Cipher, user_id: i64) -> Result<(), Refusal> {
    let failed = |e: EngineError| {
        crate::engine::log(&format!("guard failed for user {user_id}'s write: {e:?}"));
        Refusal::Failed(e)
    };
    super::provider::bind_cipher(tx, cipher).map_err(failed)?;
    let ids = |sql: &str| -> Result<std::collections::HashSet<i64>, EngineError> {
        let mut q = tx.prepare(sql)?;
        let out = q.query_map([user_id], |r| r.get(0))?.collect::<Result<_, _>>()?;
        Ok(out)
    };
    let bots = ids("SELECT id FROM bots WHERE user_id = ?1").map_err(failed)?;
    let others = if crate::engine::rules::table_exists(tx, "exchange_account_rules").map_err(|e| failed(e.into()))? { " UNION SELECT id FROM exchange_account_rules WHERE user_id = ?1" } else { "" };
    let rules = ids(&format!("SELECT id FROM rules WHERE user_id = ?1{others}")).map_err(failed)?;
    // A finding line names its bot or rule first ("bot 3 (scheduled): …", "rule 4: …").
    let named = |line: &str, prefix: &str, set: &std::collections::HashSet<i64>| line.strip_prefix(prefix)
        .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next()).and_then(|n| n.parse::<i64>().ok()).is_some_and(|id| set.contains(&id));
    let mine = |line: &String| named(line, "bot ", &bots) || named(line, "rule ", &rules);
    let report = check_install(tx).map_err(failed)?;
    let problems: Vec<String> = report.problems.into_iter().filter(mine).collect();
    if !problems.is_empty() { return Err(Refusal::Ineligible(problems)); }
    let unreadable: Vec<(i64, String)> = report.unreadable.into_iter().filter(|(id, _)| bots.contains(id)).collect();
    if !unreadable.is_empty() { return Err(Refusal::Unreadable(unreadable)); }
    let eligible: Vec<i64> = report.eligible.into_iter().filter(|id| bots.contains(id)).collect();
    for id in &eligible {
        let bot = model::load_bot(tx, *id).map_err(failed)?;
        let reasons = flip_rule_reasons(tx, &bot).map_err(failed)?;
        if !reasons.is_empty() { return Err(Refusal::Ineligible(texts(reasons))); }
    }
    if let Err(Refusal::Reconciling(lines)) = reconciling(tx).map_err(failed)? {
        let lines: Vec<String> = lines.into_iter().filter(mine).collect();
        if !lines.is_empty() { return Err(Refusal::Reconciling(lines)); }
    }
    match crate::venue::alpaca::preflight_after(tx, cipher, eligible, vec![]) {
        Err(lines) => {
            let lines: Vec<String> = lines.into_iter().filter(mine).collect();
            if lines.is_empty() { Ok(()) } else { Err(Refusal::Untradable(lines)) }
        }
        Ok(_) => Ok(()),
    }
}

/// Each member's own findings for a bot check_install refuses, named by member: its member_reasons (or their read error), or,
/// for a bot row that cannot be loaded, the member's reference rows themselves, so any change to them is new. Members are
/// what Touched::relevant reads: the allocations' keys and bot_index_assets.
fn member_findings(c: &Connection, id: i64, items: &mut std::collections::BTreeSet<String>) -> Result<(), EngineError> {
    let mut s = c.prepare("SELECT CAST(a.key AS INTEGER) FROM bots b, json_each(b.settings, '$.allocations') a WHERE b.id = ?1 \
                           UNION SELECT asset_id FROM bot_index_assets WHERE bot_id = ?1 ORDER BY 1")?;
    let members = s.query_map([id], |r| r.get::<_, Option<i64>>(0))?.collect::<Result<Vec<_>, _>>()?;
    let loaded = model::load_bot(c, id);
    for m in members.into_iter().flatten() {
        match &loaded {
            Ok(bot) => {
                let broker = model::exchange_type(c, bot).is_ok_and(|t| crate::venue::registry::stock_type(&t));
                let mut r = vec![];
                match member_reasons(c, bot, broker, &[m], &mut r) {
                    Ok(()) => items.extend(r.into_iter().map(|reason| format!("bot {id} asset {m}: {reason}"))),
                    Err(e) => { items.insert(format!("bot {id} asset {m}: unreadable ({e:?})")); }
                }
            }
            Err(_) => {
                let mut s = c.prepare("SELECT coalesce(a.category, '') || '|' || coalesce(a.instrument_type, '') || '|' || coalesce(a.external_id, '') || '|' || \
                    coalesce((SELECT group_concat(t.id || ':' || t.ticker || ':' || t.base || ':' || t.quote || ':' || coalesce(t.base_decimals, '') || ':' || \
                    coalesce(t.quote_decimals, '') || ':' || coalesce(t.price_decimals, '') || ':' || coalesce(t.available, '') || ':' || t.quote_asset_id, ';') \
                    FROM tickers t WHERE t.base_asset_id = a.id AND t.exchange_id = (SELECT exchange_id FROM bots WHERE id = ?2)), '') \
                    FROM assets a WHERE a.id = ?1")?;
                let rows: Option<String> = s.query_row(params![m, id], |r| r.get(0)).optional()?;
                items.insert(format!("bot {id} asset {m}: rows {}", rows.unwrap_or_else(|| "missing".into())));
            }
        }
    }
    Ok(())
}

/// check_install's findings one at a time: each reason of each working bot, every other problem line whole.
pub fn install_findings(c: &Connection) -> Result<std::collections::BTreeSet<String>, EngineError> {
    let mut items = std::collections::BTreeSet::new();
    install(c, Some(&mut items))?;
    Ok(items)
}

/// `guard` for a reference-data write (jobs::import::in_transaction). What check_install refuses is judged by what the
/// write adds: a finding the install already had (`before`: install_findings on the state the write started from) does not
/// block it, so one bot already outside the slice cannot freeze every other bot's reference data, while a write that gives
/// any bot a new reason is refused. An unresolved order and preflight's own refusals (venue, key) refuse as in `guard`.
pub fn guard_reference_write(tx: &Connection, cipher: &Cipher, before: impl FnOnce() -> Result<std::collections::BTreeSet<String>, EngineError>) -> Result<(), Refusal> {
    let failed = |e: EngineError| {
        crate::engine::log(&format!("guard failed for a background job's write: {e:?}"));
        Refusal::Failed(e)
    };
    super::provider::bind_cipher(tx, cipher).map_err(failed)?;
    let mut after = std::collections::BTreeSet::new();
    let report = install(tx, Some(&mut after)).map_err(failed)?;
    let whole: Vec<String> = report.problems.iter().cloned()
        .chain(report.unreadable.iter().map(|(id, e)| format!("bot {id}: unreadable ({e})"))).collect();
    let eligible = report.eligible.clone();
    if !whole.is_empty() && after.difference(&before().map_err(failed)?).next().is_some() { report.refusal()?; }
    reconciling(tx).map_err(failed)??;
    // preflight repeats check_install's lines, judged above; what is left is its own.
    match crate::venue::alpaca::preflight_after(tx, cipher, eligible, whole.clone()) {
        Err(lines) => {
            let own: Vec<String> = lines.into_iter().filter(|l| !whole.contains(l)).collect();
            if own.is_empty() { Ok(()) } else { Err(Refusal::Untradable(own)) }
        }
        Ok(_) => Ok(()),
    }
}

fn reconciling(tx: &Connection) -> Result<Result<(), Refusal>, EngineError> {
    let stranded = placement::stranded(tx)?;
    if stranded.is_empty() { return Ok(Ok(())); }
    Ok(Err(Refusal::Reconciling(stranded.iter().map(|id| {
        format!("bot {id}: an order is still being reconciled; its composition, asset, exchange and quote cannot change until it settles")
    }).collect())))
}

/// Whether this build has a provider that ranks index bots' indices: a complete data-api configuration, or a CoinGecko key
/// (Top Coins and categories, D-INDEX-TOP-N, D-CG-CATEGORY-STORED). The engine's index rule (index_reasons), and the web's
/// for its wizard, bot page and index switch. Whether the followed index is ranked yet is the tick's (staleness::ranking_stale).
pub fn index_data(c: &Connection) -> Result<bool, EngineError> {
    Ok(super::provider::config(c)?.is_some() || super::provider::coingecko_key(c)?.is_some())
}

/// A basket stored with index groups (PLAN index-as-ingredient §5): each group as an index bot's settings, its raw weight,
/// the named assets as a basket's, the balance and the ingredient count over both. Returns the named assets, then every
/// bot_index_assets row's asset (group members are judged leniently, as an index bot's, by member_reasons).
fn grouped_reasons(c: &Connection, bot: &Bot, broker: bool, r: &mut Vec<Reason>) -> Result<Vec<i64>, EngineError> {
    let elements = bot.settings.get("index_groups").and_then(Value::as_array).cloned().unwrap_or_default();
    if elements.is_empty() { r.push(why(Kind::Settings, "index_groups: none")); }
    let mut ids: Vec<String> = vec![];
    for element in &elements {
        let Some(object) = element.as_object() else { r.push(why(Kind::Settings, "index_groups: an element this build does not read")); continue };
        let group = super::composition::Group::from_settings(Some(object));
        // The raw weight: the codec reads anything else as 0.0, which must never pass as an allocation.
        let weight = match object.get("weight") { Some(Value::Number(n)) => n.as_f64(), Some(Value::String(w)) => w.trim().parse::<f64>().ok(), _ => None };
        if !weight.is_some_and(|w| w.is_finite() && (0.0..=1.0).contains(&w)) { r.push(why(Kind::Settings, format!("index_groups: {} has a weight this build does not read", group.external_id))); }
        if !matches!(group.index_type.as_deref(), Some("top" | "category")) { r.push(why(Kind::Settings, format!("index_groups: {} index_type {:?} (only Top coins or a category index)", group.external_id, group.index_type))); }
        if !group.num_coins.is_some_and(|n| (1..=1000).contains(&n)) { r.push(why(Kind::Settings, format!("index_groups: {} num_coins is not a positive integer", group.external_id))); }
        if !group.flattening.is_some_and(|f| (0.0..=1.0).contains(&f)) { r.push(why(Kind::Settings, format!("index_groups: {} allocation_flattening is not a number in 0..1", group.external_id))); }
        if ids.contains(&group.external_id) { r.push(why(Kind::Settings, format!("index_groups: {} listed more than once", group.external_id))); }
        ids.push(group.external_id);
    }
    if !index_data(c)? { r.push(why(Kind::IndexData, "index requires a configured deltabadger market-data provider")); }
    if broker && model::quote_symbol(c, bot)? != "USD" { r.push(why(Kind::Asset(None), format!("quote {} (Alpaca: only USD)", model::quote_symbol(c, bot)?))); }
    let mut members = composition_reasons(bot, r);
    let mut s = c.prepare("SELECT asset_id FROM bot_index_assets WHERE bot_id = ?1 ORDER BY id")?;
    for id in s.query_map([bot.id], |r| r.get::<_, i64>(0))? { let id = id?; if !members.contains(&id) { members.push(id); } }
    Ok(members)
}

/// Bots::DcaIndex within what this build ports: data-api indices, or the daily direct CoinGecko rankings
/// (D-INDEX-TOP-N, D-CG-CATEGORY-STORED), USD on Alpaca, a Top coins or category index, a readable count and
/// flattening. A missing `indices` row is the tick's own Failure ("Index not found"), never an install refusal. Returns the
/// assets of every bot_index_assets row, in or out of the index, for member_reasons.
fn index_reasons(c: &Connection, bot: &Bot, broker: bool, r: &mut Vec<Reason>) -> Result<Vec<i64>, EngineError> {
    if !index_data(c)? { r.push(why(Kind::IndexData, "index requires a configured deltabadger market-data provider")); }
    // member_reasons checks the quote only through a member's ticker, so a bot with no members yet is checked here.
    if broker && model::quote_symbol(c, bot)? != "USD" { r.push(why(Kind::Asset(None), format!("quote {} (Alpaca: only USD)", model::quote_symbol(c, bot)?))); }
    if !matches!(bot.index_type(), Some("top" | "category")) { r.push(why(Kind::Settings, format!("index_type {:?} (only Top coins or a category index)", bot.index_type()))); }
    if !bot.num_coins().is_some_and(|n| (1..=1000).contains(&n)) { r.push(why(Kind::Settings, "num_coins is not a positive integer")); }
    if !bot.allocation_flattening().is_some_and(|f| (0.0..=1.0).contains(&f)) { r.push(why(Kind::Settings, "allocation_flattening is not a number in 0..1")); }
    let mut s = c.prepare("SELECT asset_id FROM bot_index_assets WHERE bot_id = ?1 ORDER BY id")?;
    let ids = s.query_map([bot.id], |r| r.get::<_, i64>(0))?.collect::<Result<Vec<_>, _>>()?;
    Ok(ids)
}
