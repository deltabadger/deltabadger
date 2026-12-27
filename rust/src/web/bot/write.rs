//! Settings and lifecycle writes own their observation, response construction and post-commit delivery.
//! Call from App::db: cancelling its await must not cancel the committed write's wake.
use super::{action_params::ActionParams, composition, draft::{Draft, FieldError, ParseError, ValidationContext}, Bot, For, Kind};
use crate::{codec, engine::{eligibility, model}, v2::BigDec};
use crate::web::format::Num;
use crate::web::{bot_api::Domain, bots, i18n, layout::Ctx, WebError};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Map, Value};

pub enum Outcome<T> {
    Missing,
    Unported(&'static str),
    /// A refusal BotApi answers too, with its status, code and message (REST renders those; MCP its own text).
    Invalid(T, Failure),
    GuardRefused(T),
    NoChange(T),
    Committed(T),
}

/// BotApi::Result's failure: the domain status, 2.x's error code and its message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure { pub status: Domain, pub code: &'static str, pub message: String }

impl Failure {
    pub fn invalid(code: &'static str, message: String) -> Self { Self { status: Domain::ValidationFailed, code, message } }
    pub fn conflict(code: &'static str, message: String) -> Self { Self { status: Domain::Conflict, code, message } }
}

/// The BotApi::Bots service's failure when the model refuses the save, in its own words.
pub(super) fn model_failure(action: Action, label: &str, errors: &[FieldError]) -> Failure {
    let errors = super::mcp_input::full_messages(errors);
    match action {
        Action::Start => Failure::invalid("bot_start_failed", format!("Failed to start bot '{label}': {errors}")),
        Action::Stop => Failure { status: Domain::UpstreamFailed, code: "bot_stop_failed", message: format!("Failed to stop bot '{label}'.") },
        Action::Archive => Failure::invalid("bot_archive_failed", format!("Failed to archive bot: {errors}")),
        Action::Unarchive => Failure::invalid("bot_unarchive_failed", format!("Failed to reactivate bot: {errors}")),
        Action::Delete => Failure::invalid("bot_delete_failed", format!("Failed to delete bot: {errors}")),
    }
}

/// Fragments are built under the transaction and published only after commit succeeds.
pub struct Prepared<T> {
    pub response: T,
    pub broadcasts: Vec<(String, String)>,
    /// A Continue left for the engine to schedule (`rust_continue_start`): this bot's status and progress bars are
    /// broadcast once it has, as Bot::BroadcastAfterScheduledActionJob does after 2.x enqueues the bot's job.
    pub after_scheduling: Option<i64>,
}

/// Read inside the lifecycle transaction: a cleared intent may already be a submitted order.
/// Match Transaction.waiting (submitted with unknown/open external status), scoped to this bot.
pub fn orders_may_execute(c: &Connection, id: i64) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT CASE WHEN json_valid(transient_data) \
         THEN coalesce(json_type(transient_data, '$.rust_placement'), 'null') <> 'null' ELSE 0 END \
         OR EXISTS(SELECT 1 FROM transactions WHERE bot_id=?1 AND status=0 AND external_status IN (0,1)) \
         FROM bots WHERE id=?1",
        [id], |r| r.get(0),
    )
}

/// The per-bot fence of the writes that rewrite a bot (plan §2.0, the Bot::VenueLease analogue): a bot the engine holds,
/// mid-tick (`executing`, or `waiting` off its price rule) or with a placement intent, is left as it is. A write that goes
/// ahead bumps the bot's run generation, so an engine write already in flight is fenced. Narrower than 2.x, which also
/// waits for any job holding the venue (D-FENCE-PER-BOT).
pub fn engine_holds(c: &Connection, bot: &model::Bot) -> Result<bool, WebError> {
    use crate::enums::BotStatus;
    Ok(bot.status == BotStatus::Executing || (bot.status == BotStatus::Waiting && model::condition_paused_type(c, bot)?.is_none()) || bot.rust_placement().is_some())
}

const SET_SETTING: &str = "UPDATE bots
SET settings = json_set(settings, ?1, json(?2))
WHERE id = ?3 AND user_id = ?4 AND type = ?5 AND status <> 3;";
const SET_TRANSIENT: &str = "UPDATE bots
SET transient_data = json_set(transient_data, ?1, json(?2))
WHERE id = ?3 AND user_id = ?4 AND type = ?5 AND status <> 3;";
const REMOVE_TRANSIENT: &str = "UPDATE bots
SET transient_data = json_remove(transient_data, ?1)
WHERE id = ?2 AND user_id = ?3 AND type = ?4 AND status <> 3;";

fn error(message: &str) -> WebError { super::data(message.into()) }

/// A17-4 r18: a settings write that changes what an index bot follows ends the provenance of its membership
/// (engine::index::COMPOSED_KEY), in the same transaction.
fn forget_composed(tx: &Connection, id: i64, set: &Map<String, Value>) -> Result<(), WebError> {
    if set.keys().any(|key| matches!(key.as_str(), "index_type" | "index_category_id")) {
        tx.execute("UPDATE bots SET transient_data = json_remove(transient_data, '$.rust_composed_index') WHERE id = ?1", [id])?;
    }
    Ok(())
}
/// PLAN index-as-ingredient slice 3: a settings write that changes what a grouped composition is derived from
/// (`Draft::regrouped`) ends that composition's provenance (`rust_composed_of`) and asks the engine, the one writer of a
/// grouped bot's members, to derive it again, in the same transaction.
/// Judged on the settings as persisted: the stored row with this save's writes (`set`) over it, in its stored order, so a
/// repost that only reorders a map keeps the digest (Codex slice 3a r1).
fn regroup(tx: &Connection, draft: &Draft, changes: &super::draft::JsonChanges, id: i64, now: chrono::DateTime<chrono::Utc>) -> Result<(), WebError> {
    let mut persisted = draft.raw_settings.clone();
    for (key, value) in &changes.set { persisted.insert(key.clone(), value.clone()); }
    // The one key a settings write removes: `index_groups`, with the last group.
    if changes.remove.iter().any(|key| key == "index_groups") { persisted.shift_remove("index_groups"); }
    if !draft.regrouped(&persisted) { return Ok(()); }
    tx.execute(&format!("UPDATE bots SET transient_data = json_remove(transient_data, '$.{}') WHERE id = ?1", crate::engine::composition::COMPOSED_OF_KEY), [id])?;
    crate::engine::index::mark_resync(tx, id, now)?;
    Ok(())
}
const UNSTORABLE: &str = "settings beyond the bounds this build stores";
/// Whether bot `id`'s stored columns, as the transaction holds them, pass `Draft::load`'s bounds.
fn persisted_loadable(tx: &Connection, id: i64) -> Result<bool, WebError> {
    let (settings, transient): (String, String) = tx.query_row("SELECT settings, transient_data FROM bots WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(super::draft::loadable(&settings, &transient).is_some())
}
/// The owner's rule for a bot that changes exchange or account: it works on the account picked (the posted one, else the new
/// exchange's number 1); its waiting orders placed on any other account are cancelled in the bot, each account with one line
/// (engine::polling::left_orders). In the write's own transaction, so a refused save keeps them. Idempotent.
fn leave_orders(tx: &Connection, draft: &Draft, owner: i64, id: i64, now: chrono::DateTime<chrono::Utc>) -> Result<(), WebError> {
    let exchange = draft.candidate.exchange.id;
    let account_changed = match draft.account { Some(a) => crate::identity::Account::of_bot(tx, id)? != Some(a), None => false };
    if exchange == 0 || (exchange == draft.original.exchange.id && !account_changed) { return Ok(()); }
    let dest = match draft.account { Some(a) => a, None => crate::identity::Account::first(tx, owner, exchange)? };
    crate::engine::polling::left_orders(tx, &[id], dest, now)?;
    Ok(())
}
fn one(rows: usize) -> Result<(), WebError> {
    if rows == 1 { Ok(()) } else { Err(error("settings writer lost its owned bot")) }
}

/// Only keys owned by the model/parser may form SQL paths. Unknown stored values are never
/// assigned back, even when a load supplied defaults for a different key.
fn path(key: &str, transient: bool) -> Result<String, WebError> {
    let allowed = if transient {
        matches!(key, "missed_quote_amount" | "missed_quote_amount_was_set" | "flip_reserve_pending")
            || key == crate::engine::accounting::BASIS_KEY
            || ["quote_amount_limit", "base_amount_limit", "price_limit", "price_drop_limit", "moving_average_limit", "indicator_limit", "sell_price_limit", "sell_price_drop_limit", "sell_moving_average_limit", "sell_indicator_limit"]
                .iter().any(|prefix| key == format!("{prefix}_enabled_at") || key == format!("{prefix}_condition_met_at"))
    } else {
        super::SETTINGS.iter().any(|(name, _)| *name == key)
            || matches!(key, "quote_amount" | "quote_asset_id" | "interval" | "allocations" | "smart_interval_quote_amount" | "smart_interval_base_amount" | "limit_order_pcnt_distance" | "start_time_enabled" | "start_time_mode" | "rebalance_enabled" | "base_amount_limited" | "base_amount_limit" | "sell_interval" | "sell_amount" | "sell_quote_amount" | "sell_denomination" | "hold_all" | "index_name_prefix" | "index_groups")
            || key.strip_prefix("sell_").is_some_and(|key| super::SETTINGS.iter().any(|(name, _)| *name == key))
    };
    if allowed { Ok(format!("$.{key}")) } else { Err(error("settings writer received a key outside its allowlist")) }
}

pub fn settings<T>(
    c: &Connection, ctx: &Ctx, owner: i64, id: i64, submitted: &ActionParams,
    response_builder: impl FnOnce(&Connection, &Ctx, &Draft) -> Result<Prepared<T>, WebError>,
) -> Result<Outcome<T>, WebError> {
    match settings_inner(c, ctx, owner, id, submitted, response_builder) {
        Err(e) if super::unreadable(&e) => Ok(Outcome::Unported("settings exceed the supported history, member or numeric bounds")),
        other => other,
    }
}

fn settings_inner<T>(
    c: &Connection, ctx: &Ctx, owner: i64, id: i64, submitted: &ActionParams,
    response_builder: impl FnOnce(&Connection, &Ctx, &Draft) -> Result<Prepared<T>, WebError>,
) -> Result<Outcome<T>, WebError> {
    let tx = model::immediate(c)?;
    let mut ctx = ctx.clone();
    ctx.now = ctx.app.now();
    let class: Option<String> = tx.query_row("SELECT type FROM bots WHERE id=?1 AND user_id=?2 AND status<>3 AND type IN ('Bots::DcaMultiAsset','Bots::DcaIndex')", (id,owner), |r| r.get(0)).optional()?;
    let Some(class) = class else { return Ok(Outcome::Missing) };
    let kind = if class == "Bots::DcaIndex" { Kind::Index } else { Kind::Basket };
    let fields = submitted.permitted(kind);
    let Some(mut draft) = Draft::load(&tx, owner, id, ctx.locale)? else { return Ok(Outcome::Missing) };
    let rule_before = crate::engine::rebalance::rule(&tx, id)?;
    // PLAN index-as-ingredient §6.2: an index bot's form takes no ingredient operation; refused whole, not filtered away.
    // Nor does a basket's take a malformed one (an array, an object, a blank; `index_groups` not an object): refused whole,
    // before the allowlist would drop it and save its siblings (Codex slice 3 r1 #7).
    let malformed = |k: &str, v: &Value| super::action_params::ingredient_key(k)
        && if k == "index_groups" { !v.is_object() } else { v.is_array() || v.is_object() || !super::mcp_input::present(v) };
    if !submitted.mcp() && (kind == Kind::Index && submitted.value().get("bots_dca_index").and_then(Value::as_object).is_some_and(|f| f.keys().any(|k| super::action_params::ingredient_key(k)))
        || kind == Kind::Basket && submitted.value().get("bots_dca_multi_asset").and_then(Value::as_object).is_some_and(|f| f.iter().any(|(k, v)| malformed(k, v)))) {
        let message = i18n::text(ctx.locale, "errors.bots.index_switch.not_offered", &[]);
        draft.errors.push(FieldError { field: "base".into(), message: message.clone() });
        let prepared = response_builder(&tx, &ctx, &draft)?;
        tx.rollback()?;
        return Ok(Outcome::Invalid(prepared.response, Failure::invalid("bot_save_failed", format!("Failed to update bot: {message}"))));
    }
    let fields = match fields {
        Ok(fields) => fields,
        Err(_) => {
            draft.errors.push(FieldError { field: "settings".into(), message: "missing or invalid bot parameter root".into() });
            let prepared = response_builder(&tx, &ctx, &draft)?;
            tx.rollback()?;
            return Ok(Outcome::Invalid(prepared.response, Failure::invalid("bot_save_failed", format!("Failed to update bot: {}", super::mcp_input::full_messages(&draft.errors)))));
        }
    };
    let zone: String = tx.query_row("SELECT time_zone FROM users WHERE id = ?1", [owner], |r| r.get(0))?;
    let (provider, configured) = bots::market_data(&tx, &ctx.app)?;
    // Stored scope refusals survive. Only the pending lock's validation must precede its
    // page refusal, since a rejected composition still has a renderable narrow settings form.
    let original_refusal = if submitted.mcp() { None } else { super::refusal(&tx, id, provider, For::Settings)? };
    if let Some(reason) = original_refusal { return Ok(Outcome::Unported(reason)); }
    let mut mcp_carry = None;
    let mut ran: Option<super::index_switch::Ran> = None;
    let mut mcp_refused = false;
    let mut refused = None;
    if submitted.mcp() {
        let mut form = None;
        match super::mcp_input::apply(&tx, &mut draft, &fields, &zone, ctx.now)? {
            super::mcp_input::InputOutcome::Parsed(posted) => form = Some(posted),
            super::mcp_input::InputOutcome::Refused(failure) => refused = Some(failure),
            super::mcp_input::InputOutcome::AsciiAliasRefused => mcp_refused = true,
        }
        // PLAN index-as-ingredient slice 7: the form's ingredient step, on the form the API's keys became (same refusals).
        if let Some(form) = form.filter(|_| draft.errors.is_empty()) {
            match super::index_switch::ingredients(&tx, &ctx, &mut draft, &form, ctx.now)? {
                Err(message) => draft.errors = vec![FieldError { field: "base".into(), message }],
                Ok(op) => ran = op,
            }
        }
        if draft.errors.is_empty() {
            // The orders an exchange or account change leaves are cancelled in the bot first, so the carry reads them so.
            leave_orders(&tx, &draft, owner, id, ctx.now)?;
            // BotApi captures under the old settings before model validation; the save
            // callback later caps it or restores the original if the window did not move.
            let carry = match pending(&tx, &draft.original, ctx.now) {
                Ok(amount) => amount,
                Err(e) if super::unreadable(&e) => return Ok(Outcome::Unported("settings carry exceeds the supported history or numeric bounds")),
                Err(e) => return Err(e),
            };
            draft.candidate.transient.insert("missed_quote_amount".into(), serialized(carry.clone())?);
            mcp_carry = Some(carry);
            draft.validate(&tx, ValidationContext::Update, ctx.now, configured, ctx.locale)?;
        }
    } else { match draft.parse(&tx, &fields, &zone, ctx.now) {
        Err(ParseError::Database(e)) => return Err(e),
        Err(ParseError::Invalid(_)) => {},
        Ok(()) => match super::index_switch::ingredients(&tx, &ctx, &mut draft, &fields, ctx.now)? {
            Err(refused) => draft.errors = vec![FieldError { field: "base".into(), message: refused }],
            Ok(op) => { ran = op; draft.validate(&tx, ValidationContext::Update, ctx.now, configured, ctx.locale)?; }
        },
    }
    }
    // #710 (§4.3): a posted account that is not the owner's live one, or not of the posted exchange, is a 404; another
    // exchange alone with 2+ live accounts asks which one. Nothing is written.
    match draft.switch_refusal() {
        Some(None) => { tx.rollback()?; return Ok(Outcome::Missing); }
        Some(Some(message)) => {
            draft.errors = vec![FieldError { field: "base".into(), message: message.clone() }];
            let prepared = response_builder(&tx, &ctx, &draft)?;
            tx.rollback()?;
            return Ok(Outcome::Invalid(prepared.response, Failure::invalid("account_required", message)));
        }
        None => {}
    }
    mcp_refused |= draft.validate_schedule_bounds(ctx.locale, ctx.now)?;
    if !draft.errors.is_empty() {
        let prepared = response_builder(&tx, &ctx, &draft)?;
        tx.rollback()?;
        if mcp_refused { return Ok(Outcome::GuardRefused(prepared.response)); }
        // The service's own refusal, else the model's (UpdateSettings' bot_save_failed).
        let failure = refused.unwrap_or_else(|| Failure::invalid("bot_save_failed", format!("Failed to update bot: {}", super::mcp_input::full_messages(&draft.errors))));
        return Ok(Outcome::Invalid(prepared.response, failure));
    }
    if let Some(reason) = original_refusal { return Ok(Outcome::Unported(reason)); }
    if !submitted.mcp() { if let Some(reason) = draft.original.unrendered() { return Ok(Outcome::Unported(reason)); } }
    // Before the carry is read (below): under the old settings, with the left orders' abandonment in it.
    leave_orders(&tx, &draft, owner, id, ctx.now)?;
    let mut effects = draft.save_effects(&tx, ctx.now)?;
    // Callback rewrites (notably an exchange change) can change settings after the initial
    // dirty check. Defaults alone are compared to the load-time baseline, not the disk JSON.
    let mut final_settings = draft.candidate.settings.clone();
    final_settings.extend(effects.settings.set.clone());
    effects.settings_changed = !super::draft::equal(&json!(final_settings), &json!(draft.baseline));
    if effects.settings_changed {
        let old = match mcp_carry {
            Some(amount) => amount,
            None => match pending(&tx, &draft.original, ctx.now) {
            Ok(amount) => amount,
            Err(e) if super::unreadable(&e) => return Ok(Outcome::Unported("settings carry exceeds the supported history or numeric bounds")),
            Err(e) => return Err(e),
            },
        };
        let cap = effective_amount(&draft.candidate)?;
        let carry = minimum(old, cap)?;
        effects.transient.set.insert("missed_quote_amount".into(), stored_carry(&draft.raw_transient, serialized(carry)?));
        effects.transient.set.insert("missed_quote_amount_was_set".into(), Value::Null);
    }
    if submitted.mcp() && !effects.settings_changed {
        // BotApi explicitly captures before save. When the carry window does not move,
        // Accountable restores the old value (nil even when the key was absent).
        effects.transient.set.remove("missed_quote_amount");
        for (key,value) in [("missed_quote_amount",draft.raw_transient.get("missed_quote_amount").cloned().unwrap_or(Value::Null)),("missed_quote_amount_was_set",Value::Null)] {
            if draft.raw_transient.get(key) != Some(&value) { effects.transient.set.insert(key.into(),value); }
        }
    }
    let class = match draft.original.kind { Kind::Basket => "Bots::DcaMultiAsset", Kind::Index => "Bots::DcaIndex", Kind::Signal => crate::engine::model::SIGNAL_TYPE };
    // A bot loaded without a name shows a generated one; submitting it on purpose saves it (Automation::Labelable#label=).
    let label_changed = draft.candidate.label != draft.original.label || (draft.original.label_unsaved && draft.submitted_label.is_some());
    let exchange_changed = draft.candidate.exchange.id != draft.original.exchange.id;
    // #710: another account of an exchange (the switch menu's, with 2+ accounts there).
    let account_changed = match draft.account { Some(a) => crate::identity::Account::of_bot(&tx, id)? != Some(a), None => false };
    // PLAN index-as-ingredient slice 3: a key the draft removed is removed from the row too (`index_groups` with the last
    // group, a grouped rule's subject with nothing left to watch; Codex slice 3 check r2).
    let changed = label_changed || exchange_changed || account_changed || !effects.settings.set.is_empty() || !effects.settings.remove.is_empty() || !effects.transient.set.is_empty() || !effects.transient.remove.is_empty();
    for (key, value) in &effects.settings.set { one(tx.execute(SET_SETTING, (path(key, false)?, if submitted.mcp() {super::mcp_input::encode(value)} else {value.to_string()}, id, owner, class))?)?; }
    forget_composed(&tx, id, &effects.settings.set)?;
    for key in &effects.settings.remove { one(tx.execute("UPDATE bots SET settings = json_remove(settings, ?1) WHERE id = ?2 AND user_id = ?3 AND type = ?4 AND status <> 3", (path(key, false)?, id, owner, class))?)?; }
    for (key, value) in &effects.transient.set { one(tx.execute(SET_TRANSIENT, (path(key, true)?, if submitted.mcp() {super::mcp_input::encode(value)} else {value.to_string()}, id, owner, class))?)?; }
    for key in &effects.transient.remove { one(tx.execute(REMOVE_TRANSIENT, (path(key, true)?, id, owner, class))?)?; }
    if label_changed { one(tx.execute("UPDATE bots SET label = ?1 WHERE id = ?2 AND user_id = ?3 AND type = ?4 AND status <> 3", (&draft.candidate.label, id, owner, class))?)?; }
    if exchange_changed {
        one(tx.execute("UPDATE bots SET exchange_id = ?1 WHERE id = ?2 AND user_id = ?3 AND type = ?4 AND status <> 3", (draft.candidate.exchange.id, id, owner, class))?)?;
    }
    // The bot moves to the posted account, or to its new exchange's number 1; what it placed keeps its own account.
    if exchange_changed || account_changed { crate::identity::place_bot(&tx, id, owner, draft.candidate.exchange.id, draft.account, ctx.now)?; }
    // Bot::PriceLimitable#reset_price_limit_info_cache (before_save, when the settings are written): a price-rule field changed
    // on either side drops the status line's info of the side the bot is saved on, as 2.x does; D-INFO-SIDE: and the info of
    // the side whose rule changed (each side has its own line).
    if !effects.settings.set.is_empty() {
        use crate::engine::conditions::{forget_info, side_of};
        for (rule, fields) in [
            ("price_limit", &["", "_value_condition", "_in_ticker_id", "_range_lower_bound", "_range_upper_bound"][..]),
            ("price_drop_limit", &["", "_time_window_condition", "_in_ticker_id"][..]),
            ("moving_average_limit", &["_value_condition", "_in_ticker_id", "_in_ma_type", "_in_timeframe", "_in_period"][..]),
            ("indicator_limit", &["ed", "_value_condition", "_in_ticker_id", "_in_indicator", "_in_timeframe"][..]),
        ] {
            let changed = |selling: bool| fields.iter().map(|suffix| format!("{}{rule}{suffix}", if selling { "sell_" } else { "" }))
                .any(|key| !super::draft::equal(draft.raw_settings.get(&key).unwrap_or(&Value::Null), final_settings.get(&key).unwrap_or(&Value::Null)));
            let (buy, sell) = (changed(false), changed(true));
            let active = final_settings.get("direction").and_then(Value::as_str) == Some("selling");
            for selling in [false, true] {
                if (buy || sell) && (selling == active || if selling { sell } else { buy }) {
                    forget_info(&tx, id, rule, side_of(selling)).map_err(|e| error(&format!("{e:?}")))?;
                }
            }
        }
    }
    let at = codec::format_time(ctx.now);
    if effects.settings_changed { one(tx.execute("UPDATE bots SET settings_changed_at = ?1 WHERE id = ?2 AND user_id = ?3 AND type = ?4 AND status <> 3", (&at, id, owner, class))?)?; }
    if changed { one(tx.execute("UPDATE bots SET updated_at = ?1 WHERE id = ?2 AND user_id = ?3 AND type = ?4 AND status <> 3", (&at, id, owner, class))?)?; }
    // PLAN index-as-ingredient §5: the web writes a plain basket's members itself; a grouped bot's are the engine's.
    let grouped = draft.candidate.grouped() || super::stored_groups(&draft.raw_settings);
    let metrics_changed = !grouped && draft.candidate.kind == Kind::Basket && (effects.composition_changed || exchange_changed);
    if metrics_changed {
        composition::reconcile(&tx, &draft.candidate, ctx.now)?;
    }
    regroup(&tx, &draft, &effects.settings, id, ctx.now)?;
    if let Some(op) = &ran {
        // Provenance ends for every group the operation removed or replaced (§3.3); the run generation moves, fencing an
        // engine write in flight.
        let kept: Vec<String> = crate::engine::composition::Composition::of("Bots::DcaMultiAsset", Some(&draft.candidate.settings)).map(|c| c.groups.into_iter().map(|g| g.external_id).collect()).unwrap_or_default();
        tx.execute("DELETE FROM rust_bot_group_members WHERE bot_id = ?1 AND index_external_id NOT IN (SELECT value FROM json_each(?2))", (id, json!(kept).to_string()))?;
        one(tx.execute("UPDATE bots SET transient_data = json_set(transient_data, '$.run_generation', coalesce(json_extract(transient_data, '$.run_generation'), 0) + 1) WHERE id = ?1", [id])?)?;
        if op.last_gone {
            // A plain basket has no grouped refresh guard: its members are written here, in this transaction (§6.2); rule A
            // made it balanced, so a derivation that finds nothing is a refusal, never an empty write.
            let bot = model::load_bot(&tx, id)?;
            match crate::engine::basket::derive_composition(&tx, &bot)? {
                Ok(members) => crate::engine::basket::write_members(&tx, id, &members, ctx.now)?,
                Err(reason) => {
                    draft.errors.push(FieldError { field: "base".into(), message: reason.clone() });
                    let prepared = response_builder(&tx, &ctx, &draft)?;
                    tx.rollback()?;
                    return Ok(Outcome::Invalid(prepared.response, Failure::invalid("bot_save_failed", format!("Failed to update bot: {reason}"))));
                }
            }
            tx.execute(&format!("UPDATE bots SET transient_data = json_remove(transient_data, '$.{}') WHERE id = ?1", crate::engine::index::RESYNC_KEY), [id])?;
        }
    }
    // D-REBALANCE-ON-START: the rule turned on, or its threshold moved while on, is evaluated at the engine's next pass.
    // Written before the stored row's size is checked below.
    crate::engine::rebalance::request_if_moved(&tx, id, rule_before, ctx.now)?;
    // What a write on a grouped row stored, as stored, must reopen in `Draft::load` (Codex slice 3 r1 #6, check r2): both
    // columns read back, the resync marker included.
    if grouped && !persisted_loadable(&tx, id)? {
        let message = i18n::text(ctx.locale, "engine.write_refused", &[("reason", i18n::Arg::Text(UNSTORABLE))]);
        draft.errors.push(FieldError { field: "base".into(), message: message.clone() });
        let prepared = response_builder(&tx, &ctx, &draft)?;
        tx.rollback()?;
        return Ok(Outcome::Invalid(prepared.response, Failure::invalid("bot_save_failed", format!("Failed to update bot: {message}"))));
    }
    // Bots::DcaIndex#resync_index_composition: an index-definition key or the exchange changed.
    let redefined = INDEX_DEFINITION_KEYS.iter().any(|key| !super::draft::equal(draft.raw_settings.get(*key).unwrap_or(&Value::Null), final_settings.get(*key).unwrap_or(&Value::Null)));
    if draft.candidate.kind == Kind::Index && (redefined || exchange_changed) { crate::engine::index::mark_resync(&tx, id, ctx.now)?; }
    if let Err(refusal) = eligibility::guard(&tx, &ctx.app.cipher, Some(id)) {
        let reason = refusal.reason();
        draft.errors.push(FieldError { field: "base".into(), message: i18n::text(ctx.locale, "engine.write_refused", &[("reason", i18n::Arg::Text(&reason))]) });
        // Build while the same lock still owns the observation, then roll everything back.
        let response = response_builder(&tx, &ctx, &draft)?;
        tx.rollback()?;
        return Ok(Outcome::GuardRefused(response.response));
    }
    if !submitted.mcp() { if let Some(reason) = super::refusal(&tx, id, provider, For::Settings)? { return Ok(Outcome::Unported(reason)); } }
    // 2.x keeps the name it showed in memory: a label the save did not write is not regenerated from the new settings.
    let shown = std::mem::take(&mut draft.candidate.label);
    draft.candidate = Bot::find(&tx, owner, id, For::Page, ctx.locale)?.ok_or_else(|| error("saved bot disappeared"))?;
    if draft.candidate.label_unsaved { draft.candidate.label = shown; }
    // 2.x considers 50 == 50.0 for dirty tracking, but the saved instance retains the assigned Float.
    // Keep that type for the response (Num::round/to_s in the smart-interval hint), without writing an unchanged JSON column.
    if effects.settings.set.is_empty() { draft.candidate.settings = final_settings; }
    if !submitted.mcp() { if let Some(reason) = draft.candidate.unrendered() { return Ok(Outcome::Unported(reason)); } }
    let prepared = response_builder(&tx, &ctx, &draft)?;
    // A save that moved the rebalance rule redraws its drift from kept figures; with none kept, the readout is published
    // once the figures are read (D-REB-DRIFT-LATE).
    let rule_moved = effects.settings.set.keys().any(|key| matches!(key.as_str(), "rebalance_enabled" | "rebalance_threshold"));
    let drift_owed = !metrics_changed && rule_moved && draft.candidate.rebalance_enabled() && draft.candidate.kind != Kind::Signal
        && super::settings::saved_rebalance_info(&tx, &ctx, &draft).is_none();
    tx.commit()?;
    if !changed { return Ok(Outcome::NoChange(prepared.response)); }
    // This tail is deliberately in the App::db job, under its mutex. Nothing fallible may
    // follow commit; the HTTP awaiter may already have gone away.
    ctx.app.wake_engine();
    for (stream, html) in prepared.broadcasts { ctx.app.hub.broadcast(&stream, &html); }
    // The inherited status callbacks precede DcaMultiAsset's metrics callback. Settings do not
    // change status; the index's separate resync job remains responsible for its panel.
    if metrics_changed || drift_owed { super::action_view::broadcast_settings_metrics(&ctx, &draft.candidate, metrics_changed); }
    if let Some(id) = prepared.after_scheduling { super::action_view::broadcast_after_scheduling(ctx.clone(), id); }
    Ok(Outcome::Committed(prepared.response))
}

pub use crate::engine::accounting::web_pending as pending;
use crate::engine::accounting::{web_effective_amount as effective_amount, web_serialized as serialized, web_minimum as minimum};
/// A stored transient value against the one assigned, by 2.x's `==`: `assigned` is nil, a BigDecimal (written as its
/// text) or a settings number. A stored text is a String, never equal to a BigDecimal.
fn v2_equal(stored: &Value, assigned: &Value) -> bool {
    let Some(old) = Num::from_json(stored).and_then(|n| n.to_d()) else { return stored.is_null() && assigned.is_null() };
    match assigned {
        // A text that is no number equals no stored number.
        Value::String(text) => match BigDec::parse(text) { Ok(new) => old == new, Err(_) => false },
        Value::Number(_) => Num::from_json(assigned).and_then(|n| n.to_d()) == Some(old),
        _ => false,
    }
}

/// ActiveRecord::Store writes an assignment only when it differs, by 2.x's ==, from what the store holds: a captured
/// carry equal to the stored one (a frozen seller's `0.to_d` over a stored `0`) keeps the stored spelling.
pub(super) fn stored_carry(raw: &serde_json::Map<String, Value>, value: Value) -> Value {
    match raw.get("missed_quote_amount") { Some(old) if v2_equal(old, &value) => old.clone(), _ => value }
}

/// A start also ends a takeover's set-aside (engine::set_aside::KEY): the owner has started the bot again.
const WEB_START: &str = "UPDATE bots SET status = 1, stop_message_key = NULL, \
    started_at = CASE WHEN ?4 THEN ?5 ELSE started_at END, \
    transient_data = json_remove(json_set(CASE WHEN ?4 THEN json_replace(transient_data, \
      '$.last_action_job_at', json('null'), '$.missed_quote_amount', json('null')) \
      ELSE transient_data END, '$.run_generation', coalesce(json_extract(transient_data, '$.run_generation'), 0) + 1), '$.rust_set_aside'), updated_at = ?5 \
    WHERE id = ?1 AND user_id = ?2 AND type = ?3 AND status IN (0, 2)";

/// Bots::DcaIndex::INDEX_DEFINITION_KEYS.
const INDEX_DEFINITION_KEYS: [&str; 7] = ["num_coins", "hold_all", "index_type", "index_category_id", "quote_asset_id", "limit_ordered", "allocation_flattening"];

// Provisional spelling: MUST match the merged engine PR before execution.
const START_DECISION_KEY: &str = "rust_continue_start";

const WEB_REQUEST_START_DECISION: &str = "UPDATE bots SET \
    transient_data = json_set(transient_data, ?4, json(?5)) \
    WHERE id = ?1 AND user_id = ?2 AND type = ?3 AND status = 1";

const WEB_STOP: &str = "UPDATE bots SET status = 2, stopped_at = ?4, \
    stop_message_key = NULL, transient_data = json_set(transient_data, '$.run_generation', coalesce(json_extract(transient_data, '$.run_generation'), 0) + 1), updated_at = ?4 \
    WHERE id = ?1 AND user_id = ?2 AND type = ?3 AND status <> 3";

const WEB_DELETE: &str = "UPDATE bots SET status = 3, updated_at = ?4 \
    WHERE id = ?1 AND user_id = ?2 AND type = ?3 AND status <> 3";

const WEB_UNARCHIVE: &str = "UPDATE bots SET status = 2, updated_at = ?4 \
    WHERE id = ?1 AND user_id = ?2 AND type = ?3 AND status = 7";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action { Start, Stop, Delete, Archive, Unarchive }

/// Safety actions can render a refresh/redirect even when the full page cannot be read.
pub struct LifecycleView {
    pub draft: Option<Draft>,
    pub errors: Vec<FieldError>,
}

impl LifecycleView {
    fn add(&mut self, locale: &str, key: &str) {
        self.errors.push(FieldError { field: "base".into(), message: i18n::text(locale, key, &[]) });
    }
}

/// Same transaction, guard and delivery boundary as settings. No network or queue work.
#[allow(clippy::too_many_arguments)]
pub fn lifecycle<T>(
    c: &Connection, ctx: &Ctx, owner: i64, id: i64, action: Action, submitted: &ActionParams,
    response_builder: impl FnOnce(&Connection, &Ctx, &LifecycleView) -> Result<Prepared<T>, WebError>,
) -> Result<Outcome<T>, WebError> {
    match lifecycle_inner(c, ctx, owner, id, action, submitted, response_builder) {
        Err(e) if super::unreadable(&e) => Ok(Outcome::Unported("lifecycle exceeds the supported history, member or numeric bounds")),
        other => other,
    }
}

fn lifecycle_inner<T>(
    c: &Connection, ctx: &Ctx, owner: i64, id: i64, action: Action, submitted: &ActionParams,
    response_builder: impl FnOnce(&Connection, &Ctx, &LifecycleView) -> Result<Prepared<T>, WebError>,
) -> Result<Outcome<T>, WebError> {
    let tx = if matches!(action, Action::Stop | Action::Archive | Action::Delete) { model::immediate_retry_busy(c)? } else { model::immediate(c)? };
    let mut ctx = ctx.clone();
    ctx.now = ctx.app.now();
    match lifecycle_in(&tx, &ctx, owner, id, action, submitted, response_builder)? {
        // Nothing to keep: dropping the transaction rolls it back.
        Step::Done(outcome) => Ok(outcome),
        Step::Commit(prepared) => {
            tx.commit()?;
            ctx.app.wake_engine();
            for (stream,html) in prepared.broadcasts { ctx.app.hub.broadcast(&stream,&html); }
            if let Some(id) = prepared.after_scheduling { super::action_view::broadcast_after_scheduling(ctx.clone(), id); }
            Ok(Outcome::Committed(prepared.response))
        }
    }
}

/// What `lifecycle_in` came to: an outcome with nothing to keep (the caller drops, so rolls back, its transaction), or
/// the write to commit with what is published after the commit.
pub enum Step<T> { Done(Outcome<T>), Commit(Prepared<T>) }

/// The lifecycle write on the caller's open write transaction `tx`, with `ctx.now` already the write's time. It never
/// commits nor rolls back: the caller commits on `Step::Commit` (then wakes the engine and broadcasts), and drops the
/// transaction otherwise. bot::create runs a Start this way inside the transaction that inserted the bot.
#[allow(clippy::too_many_arguments)]
pub fn lifecycle_in<T>(
    tx: &Connection, ctx: &Ctx, owner: i64, id: i64, action: Action, submitted: &ActionParams,
    response_builder: impl FnOnce(&Connection, &Ctx, &LifecycleView) -> Result<Prepared<T>, WebError>,
) -> Result<Step<T>, WebError> {
    use crate::enums::{ApiKeyStatus, BotStatus};
    let row = tx.query_row("SELECT type,status,settings,transient_data FROM bots WHERE id=?1 AND user_id=?2 AND status<>3 AND type IN ('Bots::DcaMultiAsset','Bots::DcaIndex')",
        (id,owner), |r| Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?))).optional()?;
    let Some((class,status,raw,transient)) = row else { return Ok(Step::Done(Outcome::Missing)) };
    let mut view = LifecycleView { draft: None, errors: vec![] };
    if submitted.mcp() {
        let label: String = tx.query_row("SELECT COALESCE(label,'') FROM bots WHERE id=?1",[id],|r|r.get(0))?;
        let name = match status {0=>"created",1=>"scheduled",2=>"stopped",3=>"deleted",4=>"executing",5=>"retrying",6=>"waiting",7=>"archived",_=>return Err(error("unknown bot status"))};
        let working = matches!(status,1|4|5|6);
        // BotApi::Bots::Start asks BotApi::Bots::Start.wash_sale_question_owed? before anything else, as the web start does.
        if action == Action::Start && super::wash::due(tx,owner,id,ctx.now)? == Some(super::wash::Due::Question) {
            let message=i18n::text(ctx.locale,"engine.wash_sale_question_owed",&[("label",i18n::Arg::Text(&label))]);
            view.errors.push(FieldError {field:"base".into(),message:message.clone()});
            let prepared=response_builder(tx,ctx,&view)?;
            return Ok(Step::Done(Outcome::Invalid(prepared.response, Failure::invalid("wash_sale_question_owed", message))));
        }
        // Then the flag (BotApi::Bots::Start reads it before it asks whether the bot runs).
        if action == Action::Start && submitted.start_fresh().is_err() {
            let message=i18n::text(ctx.locale,"engine.invalid_start_fresh",&[]);
            view.errors.push(FieldError {field:"base".into(),message:message.clone()});
            let prepared=response_builder(tx,ctx,&view)?;
            return Ok(Step::Done(Outcome::Invalid(prepared.response, Failure::invalid("invalid_start_fresh", message))));
        }
        let conflict = match action {
            Action::Stop if !working => Some(("bot_not_running", format!("Bot '{label}' is not running ({name})."))),
            Action::Start if working => Some(("bot_already_running", format!("Bot '{label}' is already running ({name})."))),
            Action::Archive if status==7 => Some(("bot_archived", format!("Bot '{label}' is already archived."))),
            Action::Unarchive if status!=7 => Some(("bot_not_archived", format!("Bot '{label}' is not archived."))),
            _ => None,
        };
        if let Some((code,message))=conflict {
            view.errors.push(FieldError {field:"base".into(),message:message.clone()});
            let prepared=response_builder(tx,ctx,&view)?;
            return Ok(Step::Done(Outcome::Invalid(prepared.response, Failure::conflict(code, message))));
        }
    }
    // A stale Reactivate never validates, fills defaults, or wakes a running bot.
    if action == Action::Unarchive && status != 7 || action == Action::Archive && status == 7 {
        let prepared = response_builder(tx, ctx, &view)?;
        return Ok(Step::Done(Outcome::NoChange(prepared.response)));
    }
    let safety = matches!(action, Action::Stop | Action::Delete | Action::Archive);
    // Never replace an unreadable JSON document with an empty object. The guard owns the
    // refusal for safety operations; other operations retain the page's bounded refusal.
    let structural = raw.len() <= 65_536 && transient.len() <= 65_536
        && super::object(&raw,"bots.settings").is_ok() && super::object(&transient,"bots.transient_data").is_ok();
    if !structural {
        if !safety { return Ok(Step::Done(Outcome::Unported("invalid or oversized stored bot JSON"))); }
        view.errors.push(FieldError { field: "base".into(), message: i18n::text(ctx.locale,"engine.write_refused", &[("reason",i18n::Arg::Text("invalid or oversized stored bot JSON"))]) });
        let prepared=response_builder(tx,ctx,&view)?;
        return Ok(Step::Done(Outcome::GuardRefused(prepared.response)));
    }
    view.draft = match Draft::load(tx,owner,id,ctx.locale) {
        Ok(draft) => draft,
        // STOP sets only status and stop fields: it never depends on reading history, however a column is stored.
        Err(_) if action == Action::Stop => None,
        Err(WebError::Engine(crate::engine::EngineError::Data(_))) if safety => None,
        Err(e) if safety && super::unreadable(&e) => None,
        Err(e) => return Err(e),
    };
    let mut fresh = true;
    let mut delayed = None;
    let mut writer_refused = false;
    let mut flag_failure = None;
    if action == Action::Start {
        // Bots::StartsController reads the flag before Bot#start looks at the row, so a junk flag
        // on a working bot is refused as junk. MCP passes the same flag (BotApi::Bots::Start.start_fresh).
        let flag=submitted.start_fresh();
        match flag {
            Err(_)=>{
                view.add(ctx.locale,"engine.invalid_start_fresh");
                flag_failure=Some(Failure::invalid("invalid_start_fresh", i18n::text(ctx.locale,"engine.invalid_start_fresh",&[])));
            }
            // Execute the final SQL gate even for a working row; it must touch zero rows.
            Ok(_) if matches!(status,1|4|5|6)=>{
                let rows=tx.execute(WEB_START,(id,owner,&class,true,codec::format_time(ctx.now)))?;
                if rows != 0 { return Err(error("working Start passed its SQL gate")); }
                view.add(ctx.locale,"engine.already_running");
                flag_failure=Some(Failure::conflict("bot_already_running", i18n::text(ctx.locale,"engine.already_running",&[])));
            }
            Ok(value)=>fresh=value,
        }
    }
    if view.errors.is_empty() && (!safety || submitted.mcp() && action != Action::Stop) {
        let (provider,configured)=bots::market_data(tx,&ctx.app)?;
        let refusal=if submitted.mcp() {None} else {super::refusal(tx,id,provider,For::Settings)?};
        let draft=view.draft.as_mut().ok_or_else(||error("owned lifecycle draft disappeared"))?;
        let refusal=if submitted.mcp() {None} else {refusal.or_else(||draft.original.unrendered())};
        if action==Action::Start {
            if let Some(reason)=refusal { return Ok(Step::Done(Outcome::Unported(reason))); }
        }
        draft.candidate.status=match action {
            Action::Start=>BotStatus::Scheduled, Action::Archive=>BotStatus::Archived,
            Action::Delete=>BotStatus::Deleted, Action::Unarchive|Action::Stop=>BotStatus::Stopped,
        };
        if action==Action::Start && fresh {
            // Lifecycle resets the candidate before valid?(:start), including an old
            // negative carry. Keep the original intact for the guarded save callbacks.
            draft.candidate.started_at=Some(ctx.now);
            if draft.candidate.transient.contains_key("last_action_job_at") {
                draft.candidate.transient.insert("last_action_job_at".into(),Value::Null);
            }
            // A store_accessor writer does not materialize an absent key when assigned nil.
            if draft.raw_transient.contains_key("missed_quote_amount") {
                draft.candidate.transient.insert("missed_quote_amount".into(),Value::Null);
            } else {
                draft.candidate.transient.remove("missed_quote_amount");
            }
        }
        draft.validate(tx,if action==Action::Start {ValidationContext::Start}else{ValidationContext::Update},ctx.now,configured,ctx.locale)?;
        if action == Action::Start { writer_refused |= draft.validate_schedule_bounds(ctx.locale, ctx.now)?; }
        view.errors.extend(draft.errors.clone());
        if action==Action::Unarchive && view.errors.is_empty() {
            if let Some(reason)=refusal { return Ok(Step::Done(Outcome::Unported(reason))); }
        }
        if action==Action::Start && view.errors.is_empty() {
            if draft.candidate.api_key != Some(ApiKeyStatus::Correct as i64) {
                writer_refused = true;
                let reason=i18n::text(ctx.locale,"engine.api_key_not_ready",&[]);
                view.errors.push(FieldError {field:"base".into(),message:i18n::text(ctx.locale,"engine.write_refused",&[("reason",i18n::Arg::Text(&reason))])});
            } else if let Err(reason)=crate::venue::ibkr_account::check_bot_account(tx,&ctx.app.cipher,id)? {
                // D-IBKR-ACCOUNT: an IBKR bot starts only on the account it belongs to.
                writer_refused = true;
                view.errors.push(FieldError {field:"base".into(),message:i18n::text(ctx.locale,"engine.write_refused",&[("reason",i18n::Arg::Text(&reason))])});
            } else if fresh {
                let zone:String=tx.query_row("SELECT time_zone FROM users WHERE id=?1",[owner],|r|r.get(0))?;
                // Lifecycle#start: `computed_start_at&.future?`.
                delayed=draft.initial_start_at(ctx.now,&zone)?.filter(|at|*at>ctx.now);
            }
        }
    }
    if !view.errors.is_empty() {
        if let Some(draft)=view.draft.as_mut() { draft.errors=view.errors.clone(); }
        let prepared=response_builder(tx,ctx,&view)?;
        if writer_refused { return Ok(Step::Done(Outcome::GuardRefused(prepared.response))); }
        let failure = match flag_failure {
            Some(failure) => failure,
            None => {
                let label: String = tx.query_row("SELECT COALESCE(label,'') FROM bots WHERE id=?1",[id],|r|r.get(0))?;
                model_failure(action, &label, &view.errors)
            }
        };
        return Ok(Step::Done(Outcome::Invalid(prepared.response, failure)));
    }
    let at=codec::format_time(ctx.now);
    if let Some(draft)=view.draft.as_mut() {
        if let Some(future)=delayed {
            draft.candidate.settings.insert("start_at".into(),json!(future.to_rfc3339_opts(chrono::SecondsFormat::Secs,true)));
            draft.candidate.started_at=Some(future);
            // A store_accessor writer does not materialize an absent key when assigned nil.
            if draft.raw_transient.contains_key("last_action_job_at") { draft.candidate.transient.insert("last_action_job_at".into(),Value::Null); }
            draft.candidate.transient.insert("missed_quote_amount".into(),Value::Null);
        }
        let mut effects=draft.save_effects(tx,ctx.now)?;
        // BotApi's own capture before a save (UpdateSettings, Delete, Unarchive); Start hands the bot to Bot#start as the web does.
        let service_capture = submitted.mcp() && action != Action::Start;
        if service_capture && effects.settings_changed && delayed.is_none() {
            let carry=pending(tx,&draft.original,ctx.now)?;
            effects.transient.set.insert("missed_quote_amount".into(),stored_carry(&draft.raw_transient,serialized(minimum(carry,effective_amount(&draft.candidate)?)?)?));
            effects.transient.set.insert("missed_quote_amount_was_set".into(),Value::Null);
        }
        if service_capture && !effects.settings_changed &&
            (matches!(action,Action::Delete|Action::Unarchive) || !effects.settings.set.is_empty()) {
            effects.transient.set.insert("missed_quote_amount".into(),draft.raw_transient.get("missed_quote_amount").cloned().unwrap_or(Value::Null));
            effects.transient.set.insert("missed_quote_amount_was_set".into(),Value::Null);
        }
        if delayed.is_some() {
            // Lifecycle#start assigns last_action_job_at and the carry nil, then captures after assigning the future
            // anchor. Accountable lands the capture (`[missed_quote_amount.to_d, effective_quote_amount].min`) only when
            // the settings changed (a new start_at) and restores the nil otherwise; ActiveRecord then writes
            // transient_data only when the hash differs, by 2.x's ==, from the stored one.
            let missed=if effects.settings_changed {
                let carry=pending(tx,&draft.candidate,ctx.now)?.to_d().ok_or_else(||error("carry is not finite"))?;
                serialized(minimum(Num::Dec(carry),effective_amount(&draft.candidate)?)?)?
            } else {Value::Null};
            // A store_accessor writer does not materialize an absent key when assigned nil.
            let mut start=vec![("missed_quote_amount",missed),("missed_quote_amount_was_set",Value::Null)];
            if draft.raw_transient.contains_key("last_action_job_at") { start.push(("last_action_job_at",Value::Null)); }
            let own=|key:&String| key=="last_action_job_at" || start.iter().any(|(k,_)| k==key);
            let same=effects.transient.set.keys().all(own) && effects.transient.remove.is_empty()
                && start.iter().all(|(k,v)| draft.raw_transient.get(*k).is_some_and(|old| v2_equal(old,v)));
            if same { effects.transient.set.retain(|k,_| !own(k)); } else { for (k,v) in start { effects.transient.set.insert(k.into(),v); } }
        }
        for (key,value) in &effects.settings.set { one(tx.execute(SET_SETTING,(path(key,false)?,if submitted.mcp() {super::mcp_input::encode(value)} else {value.to_string()},id,owner,&class))?)?; }
        forget_composed(tx, id, &effects.settings.set)?;
        regroup(tx, draft, &effects.settings, id, ctx.now)?;
        for (key,value) in &effects.transient.set { one(tx.execute(SET_TRANSIENT,(if key=="last_action_job_at" {"$.last_action_job_at".into()} else {path(key,true)?},if submitted.mcp() {super::mcp_input::encode(value)} else {value.to_string()},id,owner,&class))?)?; }
        for key in &effects.transient.remove { one(tx.execute(REMOVE_TRANSIENT,(path(key,true)?,id,owner,&class))?)?; }
        if effects.settings_changed { one(tx.execute("UPDATE bots SET settings_changed_at=?4 WHERE id=?1 AND user_id=?2 AND type=?3",(id,owner,&class,&at))?)?; }
    } else {
        // These defaults need no ticker, interval, amount, exchange or history read.
        let settings=super::object(&raw,"bots.settings")?;
        for (key,value) in [("smart_intervaled",json!(false)),("limit_ordered",json!(false)),("limit_order_pcnt_distance",json!(0.001))] {
            if matches!(settings.get(key),None|Some(Value::Null|Value::Bool(false))) {
                one(tx.execute(SET_SETTING,(path(key,false)?,if submitted.mcp() {super::mcp_input::encode(&value)} else {value.to_string()},id,owner,&class))?)?;
            }
        }
    }
    match action {
        Action::Start => {
            one(tx.execute(WEB_START,(id,owner,&class,fresh && delayed.is_none(),&at))?)?;
            // An IBKR bot not yet bound to an account belongs, from its first successful start, to its key's.
            crate::venue::ibkr_account::assign_bot_account(tx,id,ctx.now)?;
            // Bot::Lifecycle#start (fresh, delayed or not) drops the carry and with it the reserves a reversal left
            // waiting for their buy's final state, so a later final poll cannot credit spending the start discarded.
            if fresh { tx.execute(REMOVE_TRANSIENT,(path(crate::engine::reversal::RESERVE_PENDING,true)?,id,owner,&class))?; }
            if let Some(future)=delayed { one(tx.execute("UPDATE bots SET started_at=?4 WHERE id=?1 AND user_id=?2 AND type=?3 AND status=1",(id,owner,&class,codec::format_time(future)))?)?; }
            // Bots::DcaIndex#start: every start, a delayed one included, resyncs the composition.
            // PLAN index-as-ingredient slice 3: and a basket stored with index groups.
            if class=="Bots::DcaIndex" || super::stored_groups(&super::object(&raw,"bots.settings")?) { crate::engine::index::mark_resync(tx,id,ctx.now)?; }
            // D-REBALANCE-ON-START: a start evaluates the rule at the engine's next pass, after the start's first buy (written
            // before the stored row's size is checked).
            crate::engine::rebalance::request_check(tx,id,ctx.now)?;
            if super::stored_groups(&super::object(&raw,"bots.settings")?) && !persisted_loadable(tx,id)? {
                view.errors.push(FieldError { field: "base".into(), message: i18n::text(ctx.locale,"engine.write_refused",&[("reason",i18n::Arg::Text(UNSTORABLE))]) });
                if let Some(draft)=view.draft.as_mut() { draft.errors=view.errors.clone(); }
                let prepared=response_builder(tx,ctx,&view)?;
                return Ok(Step::Done(Outcome::GuardRefused(prepared.response)));
            }
            if !fresh {
                // PR #457 accepted requested_at; preserve the original status too, so a
                // created bot with a historical stamp cannot inherit stopped-only scheduling.
                let request=json!({"requested_at":ctx.now.to_rfc3339_opts(chrono::SecondsFormat::AutoSi,true),"was_stopped":status==2});
                one(tx.execute(WEB_REQUEST_START_DECISION,(id,owner,&class,format!("$.{START_DECISION_KEY}"),request.to_string()))?)?;
            }
        }
        Action::Stop | Action::Archive => {
            one(tx.execute(WEB_STOP,(id,owner,&class,&at))?)?;
            if action==Action::Archive { one(tx.execute("UPDATE bots SET status=7 WHERE id=?1 AND user_id=?2 AND type=?3 AND status=2",(id,owner,&class))?)?; }
        }
        Action::Delete => {
            one(tx.execute(WEB_DELETE,(id,owner,&class,&at))?)?;
            if submitted.mcp() { one(tx.execute("UPDATE bots SET stopped_at=?2 WHERE id=?1",(id,&at))?)?; }
        },
        Action::Unarchive => one(tx.execute(WEB_UNARCHIVE,(id,owner,&class,&at))?)?,
    }
    // STOP only reduces activity. Outstanding reconciliation or unrelated eligibility
    // damage cannot veto it; ordinary writers still validate the entire install.
    let guarded = if action == Action::Stop { Ok(()) } else { eligibility::guard(tx,&ctx.app.cipher,Some(id)) };
    if let Err(refusal)=guarded {
        let reason=refusal.reason();
        view.errors.push(FieldError {field:"base".into(),message:i18n::text(ctx.locale,"engine.write_refused",&[("reason",i18n::Arg::Text(&reason))])});
        if let Some(draft)=view.draft.as_mut() { draft.errors=view.errors.clone(); }
        let prepared=response_builder(tx,ctx,&view)?;
        return Ok(Step::Done(Outcome::GuardRefused(prepared.response)));
    }
    if matches!(action,Action::Start|Action::Stop|Action::Archive) {
        let (event,details)=if action==Action::Start {("started",json!({"start_fresh":fresh}))}else{("stopped",json!({}))};
        one(tx.execute("INSERT INTO bot_activity_logs (bot_id,event,level,message,details,created_at) VALUES (?1,?2,0,NULL,?3,?4)",(id,event,details.to_string(),&at))?)?;
    }
    if let Some(draft)=view.draft.as_mut() {
        let redrawn=(|| -> Result<bool, WebError> {
            let shown=std::mem::take(&mut draft.candidate.label);
            draft.candidate=Bot::find(tx,owner,id,For::Page,ctx.locale)?.ok_or_else(||error("lifecycle bot disappeared"))?;
            if draft.candidate.label_unsaved { draft.candidate.label=shown; }
            if !safety { return Ok(true); }
            let (provider,_)=bots::market_data(tx,&ctx.app)?;
            Ok(draft.candidate.unrendered().is_none() && super::refusal(tx,id,provider,For::Page)?.is_none())
        })();
        match redrawn {
            Ok(true) => {}
            Ok(false) => view.draft=None,
            // The redraw is display only: a STOP that cannot redraw still commits.
            Err(_) if action == Action::Stop => view.draft=None,
            Err(e) => return Err(e),
        }
    }
    Ok(Step::Commit(response_builder(tx,ctx,&view)?))
}

/// What `reverse` did.
pub enum Reversal {
    /// No such bot of this user's, or one that does not reverse (Bot#reversible?: a basket's, not an index bot's).
    Missing,
    /// A tick holds the bot, or its order is unresolved: nothing changed (BotsController#reverse's reverse_in_progress).
    InProgress,
    /// The install's guard refused the reversed bot: nothing changed.
    Refused(String),
    Reversed,
}

/// BotsController#reverse → Bot::Reversible#rotate_direction! / flip_direction!, as ONE write transaction that calls no venue
/// (plan Revision r4). Under the write lock: a bot mid-tick (`executing`/`waiting`: the engine's claim) or with an unresolved
/// order is left as it is. Otherwise the carry is captured under the old settings, the bot's waiting REGULAR orders are
/// captured, the Smart Intervals splits are clamped, and the direction rotates (one asset: buying → selling N base →
/// selling for N quote → buying; a wider basket toggles), saved as Accountable saves a settings change. A working bot is
/// `scheduled` again from now, its run generation is bumped (an in-flight tick's writes are fenced), and it waits for its
/// next checkpoint. Every trigger's `*_condition_met_at` goes. The captured orders are left for the engine to cancel and,
/// leaving the buy side, the captured buys are registered for their reserve in 2.x's own `flip_reserve_pending`
/// (engine::reversal).
pub fn reverse(c: &Connection, cipher: &crate::crypto::Cipher, owner: i64, id: i64, now: chrono::DateTime<chrono::Utc>) -> Result<Reversal, WebError> {
    let tx = model::immediate(c)?;
    let class = "Bots::DcaMultiAsset";
    let found: Option<Option<String>> = tx.query_row("SELECT type FROM bots WHERE id=?1 AND user_id=?2 AND status<>3", (id, owner), |r| r.get(0)).optional()?;
    if found.flatten().as_deref() != Some(class) { return Ok(Reversal::Missing); }
    let bot = model::load_bot(&tx, id)?;
    if engine_holds(&tx, &bot)? { return Ok(Reversal::InProgress); }
    flip_in(&tx, &bot, now, Target::Rotate)?;
    if let Err(refusal) = eligibility::guard(&tx, cipher, Some(id)) {
        tx.rollback()?;
        return Ok(Reversal::Refused(refusal.reason()));
    }
    tx.commit()?;
    Ok(Reversal::Reversed)
}

/// The web's three-state rotation or a condition's direction-only toggle.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Target { Rotate, Toggle }

/// Shared reversal transaction. The caller owns the write lock and authorization/run fence.
/// A trigger keeps its generation and receives the new identity for its Fundable tail.
pub(crate) fn flip_in(tx: &Connection, bot: &model::Bot, now: chrono::DateTime<chrono::Utc>, target: Target) -> Result<model::Bot, WebError> {
    use crate::enums::BotStatus;
    let (id, owner) = (bot.id, bot.user_id);
    let paused = model::condition_paused_type(tx, bot)?.is_some();
    let mut draft = Draft::load(tx, owner, id, "en")?.ok_or_else(|| error("reversal bot disappeared"))?;
    let carry = pending(tx, &draft.original, now)?;
    let leaving_buy = !bot.selling();
    let mut s = tx.prepare("SELECT id, side IS 0 FROM transactions WHERE bot_id=?1 AND status=0 AND external_status IN (0,1) AND transaction_type='REGULAR' ORDER BY id")?;
    let captured = s.query_map([id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?)))?.collect::<Result<Vec<_>, _>>()?;
    drop(s);
    draft.clamp_smart_interval_splits();
    let one_asset = draft.candidate.one_asset();
    let denomination = draft.candidate.text("sell_denomination").filter(|d| !d.trim().is_empty()).unwrap_or("quote");
    let (direction, denomination) = if target == Target::Toggle {
        (if leaving_buy { "selling" } else { "buying" }, None)
    } else { match (leaving_buy, one_asset) {
        (true, true) => ("selling", Some("base")),
        (false, true) if denomination == "base" => ("selling", Some("quote")),
        (false, true) => ("buying", Some("base")),
        (true, false) => ("selling", None),
        (false, false) => ("buying", None),
    } };
    draft.candidate.settings.insert("direction".into(), json!(direction));
    if let Some(d) = denomination { draft.candidate.settings.insert("sell_denomination".into(), json!(d)); }
    save_flip_settings(tx, bot.user_id, &draft, carry, now)?;
    let at = codec::format_time(now);
    if target == Target::Rotate {
        one(tx.execute("UPDATE bots SET transient_data=json_set(transient_data,'$.run_generation',coalesce(json_extract(transient_data,'$.run_generation'),0)+1) WHERE id=?1", [id])?)?;
    }
    let working = target == Target::Toggle || matches!(bot.status, BotStatus::Scheduled | BotStatus::Retrying) || paused;
    if working { one(tx.execute("UPDATE bots SET status=?1, started_at=?2 WHERE id=?3", (BotStatus::Scheduled as i64, &at, id))?)?; }
    crate::engine::reversal::record(tx, id, &captured, leaving_buy)?;
    // Cancelling the check chain also discards a prior failed-check repair marker.
    tx.execute("UPDATE bots SET transient_data=json_remove(transient_data,?1) WHERE id=?2",
        (format!("$.{}", crate::engine::conditions::DEAD), id))?;
    // reset_trigger_condition_timestamps: merge_transient_data! of nils, compacted away.
    for key in bot.transient.as_object().map(|t| t.keys().filter(|k| k.ends_with("_condition_met_at")).cloned().collect::<Vec<_>>()).unwrap_or_default() {
        tx.execute("UPDATE bots SET transient_data=json_remove(transient_data,?1) WHERE id=?2", (format!("$.\"{key}\""), id))?;
    }
    // D-FLIP-START-FINISHED: consume the first start with the trigger's re-anchor. A later Fundable exception must not
    // leave start_at enabled on the old anchor and make the committed new run ineligible.
    if target == Target::Toggle { disable_flipped_start_in(tx, &model::load_bot(tx, id)?, now)?; }
    // 2.x enqueues the next Bot::ActionJob at next_interval_checkpoint_at: re-anchored at now, the bot would otherwise be due at
    // once. 2.x reads that a moment after the anchor (its own Time.current), so the checkpoint is one whole interval on.
    if working { crate::engine::placement::defer_to_next_checkpoint(tx, &model::load_bot(tx, id)?, now + chrono::Duration::microseconds(1))?; }
    // D-6D-2: rotated into selling its one asset with the base cap used up, the bot is stopped and its owner mailed.
    crate::engine::amount_limit::stop_at_rotation(tx, id, now)?;
    Ok(model::load_bot(tx, id)?)
}


// Accountable's save shared by the reversal and Startable's post-flip save.
fn save_flip_settings(tx: &Connection, owner: i64, draft: &Draft, carry: Num, now: chrono::DateTime<chrono::Utc>) -> Result<(), WebError> {
    let (id, class) = (draft.candidate.id, "Bots::DcaMultiAsset");
    let mut effects = draft.save_effects(tx, now)?;
    effects.transient.set.insert("missed_quote_amount".into(), stored_carry(&draft.raw_transient, serialized(minimum(carry, effective_amount(&draft.candidate)?)?)?));
    effects.transient.set.insert("missed_quote_amount_was_set".into(), Value::Null);
    for (key, value) in &effects.settings.set { one(tx.execute(SET_SETTING, (path(key, false)?, value.to_string(), id, owner, class))?)?; }
    for (key, value) in &effects.transient.set { one(tx.execute(SET_TRANSIENT, (path(key, true)?, value.to_string(), id, owner, class))?)?; }
    for key in &effects.transient.remove { one(tx.execute(REMOVE_TRANSIENT, (path(key, true)?, id, owner, class))?)?; }
    let at = codec::format_time(now);
    one(tx.execute("UPDATE bots SET settings_changed_at=?1, updated_at=?1 WHERE id=?2", (&at, id))?)?;
    Ok(())
}

/// Startable#disable_starting_time! after a trigger changed the raw anchor, inside its transaction.
/// With a stored start_at, 2.x takes its save/carry branch instead of update_columns.
fn disable_flipped_start_in(tx: &Connection, bot: &model::Bot, now: chrono::DateTime<chrono::Utc>) -> Result<(), WebError> {
    if !super::cast_boolean(bot.settings.get("start_time_enabled")) { return Ok(()); }
    let anchor = crate::codec::optional_time(bot.settings.get("start_at").filter(|v| v.as_str().is_none_or(|s| !s.trim().is_empty()))).map_err(|e| error(&format!("{e:?}")))?;
    if anchor.is_none() || anchor.map(|at| at.timestamp_micros()) == bot.started_at_us()? {
        return Ok(crate::engine::amount::disable_starting_time(tx, bot.id, now)?);
    }
    let mut draft = Draft::load(tx, bot.user_id, bot.id, "en")?.ok_or_else(|| error("flipped bot disappeared"))?;
    draft.candidate.settings.insert("start_time_enabled".into(), json!(false));
    let carry = pending(tx, &draft.candidate, now)?;
    save_flip_settings(tx, bot.user_id, &draft, carry, now)
}
