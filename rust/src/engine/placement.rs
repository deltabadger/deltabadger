//! Placement protocol. The intent is committed (with a deadline read from the clock at that
//! moment) before AddOrder, which is sent at most once. A lost reply is resolved by cl_ord_id, and a
//! found order is recorded, filled and cleared in one transaction. "Not placed" is concluded only from a
//! complete lookup that STARTED after the deadline + 60 s (Kraken), or 20 minutes after both the intent and the
//! process start on a venue without a server-side deadline (Alpaca, VenueRules::absence_margin_secs).
use crate::venue::Attributed;
use super::amount::{write_accepted_order, write_order_row, OrderPlan, Origin, RowKind, TxKind};
use super::model::{self, Bot, Level};
use super::schedule::checkpoints;
use super::rebalance::Settlement;
use super::wash::Reason;
use super::{polling, Clock, EngineError};
use crate::v2::BigDec;
use crate::venue::{OrderState, Side, Venue, VenueError};
use chrono::{DateTime, Duration, Utc};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

pub const DEADLINE_SECONDS: i64 = 10;
/// How long after `at` an intent may still be sent. Never later: absence is measured from `at`, so a send delayed by a slow
/// commit or a suspended process must not land after "not placed" became provable. Equal to Kraken's deadline, which
/// Kraken enforces server-side anyway.
pub const SEND_WINDOW_SECONDS: i64 = DEADLINE_SECONDS;
pub const ABSENCE_AFTER_SECONDS: i64 = 60;
/// Exchange::PLACEMENT_SAFE_TRANSIENT_ERRORS: definitive pre-trade rejections, plus Exchanges::Kucoin::ERRORS[:placement_safe_transient]
/// (400002), Exchanges::Bitvavo's (errorCode 304, outside the access window), Exchanges::Gemini::ERRORS[:placement_safe_transient]
/// (InvalidNonce), Exchanges::Bitget's (40008, "Request timestamp expired") and Exchanges::Bitrue's timestamp errors.
/// 2.x scopes each venue's string to its venue;
/// they are listed for every venue here, strings only that venue sends (Kraken's nonce error is "EAPI:Invalid nonce").
pub const PLACEMENT_SAFE_TRANSIENT_ERRORS: [&str; 8] = ["Timestamp for this request is outside of the recvWindow", "Timestamp for this request was", "Invalid KC-API-TIMESTAMP",
    "\"errorCode\":304", "InvalidNonce", "Request timestamp expired", "recvWindow IllegalArgumentException", "timestamp IllegalArgumentException"];

#[derive(Debug, Clone)]
pub struct Intent { pub cl_ord_id: String, pub deadline: DateTime<Utc>, pub at: DateTime<Utc>, pub plan: OrderPlan,
    /// The pair the order was sent for, as the venue names it (recorded: the ticker row's name can change after the send).
    pub symbol: String,
    /// In-memory only; no secret, digest or credential is persisted in an intent.
    credential_version: Option<model::CredentialVersion>,
    bot_id: i64,
    run: Option<model::RunIdentity>,
    /// Who placed an order outside a DCA run or a rebalance: "signal" (a webhook call of a signal bot, engine::signal).
    pub source: Option<String>,
    /// A composition sale at a loss: the wash-sale claim taken with this intent (`rust_placement.wash_claim`). A rebalance
    /// sell's lives in the bot's own keys (wash::claim_rebalance_sell).
    pub wash_claim: Option<super::wash::Held>,
    /// An API order's send deadline (PLAN-A9 r1 §2): no order request leaves after it, whatever the intent's own window.
    pub send_by: Option<DateTime<Utc>>,
    /// In-memory only: a capped seller's base-cap split dependencies as the order was sized (A14b); `send` re-reads them under
    /// its dispatch lock. None for an intent read back by recovery, or with the cap off.
    cap: Option<super::splits::CapSplits>,
}

impl Intent {
    /// A signal bot's order (`begin_signal`).
    pub fn signal(&self) -> bool { self.source.as_deref() == Some(SIGNAL_SOURCE) }
    pub fn bot_id(&self) -> i64 { self.bot_id }
    /// `Err` when a value would not read back through `from_json` (BigDec::to_persisted): such an intent is never written.
    fn to_json(&self) -> Result<Value, EngineError> {
        let p = &self.plan;
        let d = |name: &str, v: &BigDec| v.to_persisted().map_err(|e| EngineError::Data(format!("the order's {name} {e:?}; not placed")));
        Ok(json!({ "cl_ord_id": self.cl_ord_id, "deadline": self.deadline.to_rfc3339(), "at": self.at.to_rfc3339(), "ticker_id": p.ticker.id, "symbol": self.symbol,
                   "base_asset_id": p.ticker.base_asset_id,
                   "limit": p.limit, "price": d("price", &p.price)?, "amount": d("amount", &p.amount)?, "quote_amount": d("quote_amount", &p.quote_amount)?,
                   "quote_type": p.quote_type, "volume": d("volume", &p.volume)?, "side": p.side.as_str(), "transaction_type": p.kind.as_str(), "run_identity": self.run.as_ref().map(model::RunIdentity::to_json),
                   "source": self.source, "origin": p.origin.as_str(), "wire_price": p.wire_price.as_ref().map(|w| d("wire_price", w)).transpose()?,
                   "send_by": self.send_by.map(|t| t.to_rfc3339()) }))
    }
    fn from_json(c: &Connection, bot: &Bot, v: &Value, producer:Option<model::CredentialVersion>) -> Result<Self, EngineError> {
        let bad = || EngineError::Data(format!("rust_placement {v}"));
        let d = |k: &str| v[k].as_str().and_then(|s| BigDec::parse(s).ok()).ok_or_else(bad);
        let t = |k: &str| crate::codec::optional_time(v.get(k)).map_err(|_|bad())?.ok_or_else(bad);
        let b = |k: &str| v[k].as_bool().ok_or_else(bad);
        // The intent names its own ticker: a basket's leg k is not the bot's first member. base_asset_id is for the logs; an
        // intent written by an earlier build has none.
        let ticker = model::ticker_by_id(c, bot.exchange_id, v["ticker_id"].as_i64().ok_or_else(bad)?)?.ok_or_else(bad)?;
        // An intent written by an earlier build names no symbol: its own ticker's (by id), never the bot's current pair.
        let symbol = v["symbol"].as_str().map_or_else(|| ticker.ticker.clone(), str::to_string);
        // An intent written before selling existed names no side: it was a buy. Anything else unreadable is refused.
        let side = match v.get("side") { None | Some(Value::Null) => Side::Buy, Some(x) if x == "buy" => Side::Buy, Some(x) if x == "sell" => Side::Sell, _ => return Err(bad()) };
        // An intent written before rebalancing existed names no kind: it was a REGULAR order.
        let kind = intent_kind(v).ok_or_else(bad)?;
        let source = match v.get("source") { None | Some(Value::Null) => None, Some(Value::String(s)) => Some(s.clone()), Some(_) => return Err(bad()) };
        // D-679: an intent written before origins existed was sized as 2.x sizes it, and is read as a base quantity: its
        // volume is never re-derived. One with no wire price was never crossed (every venue before Gemini).
        let origin = match v.get("origin") { None | Some(Value::Null) => Origin::Base, Some(x) => x.as_str().and_then(Origin::parse).ok_or_else(bad)? };
        let wire_price = match v.get("wire_price") { None | Some(Value::Null) => None, Some(_) => Some(d("wire_price")?) };
        let wash_claim = super::wash::Held::from_json(v.get("wash_claim"))?;
        let send_by = crate::codec::optional_time(v.get("send_by")).map_err(|_| bad())?;
        Ok(Self { cap: None, wash_claim, send_by, source, symbol, bot_id: bot.id, run: v.get("run_identity").filter(|v| !v.is_null()).map(|v| model::RunIdentity::from_json(v).ok_or_else(bad)).transpose()?, credential_version: producer, cl_ord_id: v["cl_ord_id"].as_str().ok_or_else(bad)?.to_string(), deadline: t("deadline")?, at: t("at")?,
                  plan: OrderPlan { ticker, side, limit: b("limit")?, price: d("price")?, amount: d("amount")?, quote_amount: d("quote_amount")?,
                                    quote_type: b("quote_type")?, volume: d("volume")?, kind, origin, wire_price } })
    }
}

/// Context committed with a composition operation's intent.
#[derive(Clone, Copy)]
pub enum Op<'a> { Rebalance(&'a super::rebalance::Pending), Liquidation { symbol: &'a str }, Redeploy }

/// Tests only: rehydrate a committed intent to exercise the commit/send boundary. Production recovery never resubmits it.
pub fn load_intent(c: &Connection, bot: &Bot, producer: Option<model::CredentialVersion>) -> Result<Option<Intent>, EngineError> {
    bot.rust_placement().map(|v| Intent::from_json(c, bot, &v, producer)).transpose()
}

/// Bots whose unresolved order (`rust_placement`) was sent under another composition, asset, exchange or quote than the
/// row holds now. `eligibility::guard` refuses ANY such change while the order is unresolved. Recovery would cope, since
/// `Intent::from_json` finds the order's ticker by its id whatever the bot's settings, but 2.x freezes a working bot's
/// composition too, and one rule is simpler and safe. The intent records what it was sent under (`exchange_id`,
/// `quote_asset_id`, `allocations`, written by `begin`; one written by an earlier build gets them at takeover,
/// `backfill_snapshots`). An intent without them counts as changed: fail closed.
/// #710: the account unresolved intent `v` of `bot` was placed on: the one it names, or, for an intent of a build before
/// accounts (every exchange then had one), its exchange's first.
pub fn placed_account(c: &Connection, bot: &model::Bot, v: &Value) -> Result<Option<i64>, EngineError> {
    if let Some(id) = v.get("account_id").and_then(Value::as_i64) { return Ok(Some(id)); }
    Ok(crate::identity::Account::first(c, bot.user_id, v["exchange_id"].as_i64().unwrap_or(bot.exchange_id))?.id)
}

/// #710: whether key `v` belongs to bot `bot_id`'s account now.
/// The key is the bot's account's, and still the account it was captured on (#710 Merge moves both together).
fn key_is_bots(c: &Connection, v: &model::CredentialVersion, bot_id: i64) -> Result<bool, EngineError> {
    Ok(crate::identity::account_of_key(c, v.id)? == crate::identity::account_of_bot(c, bot_id)? && model::key_is_current(c, v)?)
}

pub fn stranded(c: &Connection) -> Result<Vec<i64>, EngineError> {
    let mut s = c.prepare("SELECT id FROM bots WHERE json_extract(transient_data, '$.rust_placement') IS NOT NULL ORDER BY id")?;
    let ids = s.query_map([], |r| r.get(0))?.collect::<Result<Vec<i64>, _>>()?;
    let mut out = vec![];
    for id in ids {
        let bot = model::load_bot(c, id)?;
        let Some(v) = bot.rust_placement() else { continue };
        // #710: an intent naming its account (this build's) is stranded by a move to another one.
        let account = crate::identity::account_of_bot(c, id)?;
        let moved = placed_account(c, &bot, &v)? != account;
        let changed = moved || match v.get("allocations") {
            Some(sent) => v["exchange_id"].as_i64() != Some(bot.exchange_id) || v["quote_asset_id"].as_i64() != bot.quote_asset_id()
                || bot.settings.get("allocations").unwrap_or(&Value::Null) != sent
                || v.get("composition").is_some_and(|sent| {
                    let kind = v.get("transaction_type").and_then(Value::as_str).and_then(TxKind::parse).unwrap_or(TxKind::Regular);
                    snapshot_for(c, &bot, kind).map_or(true, |current| *sent != current)
                }),
            None => true,
        };
        if changed { out.push(id); }
    }
    Ok(out)
}

/// Gives every unresolved intent written by an earlier build the snapshot `begin` now records, from the bot's row. Exact:
/// such intents come only from the earlier engine, which had no web UI and let nothing else write, so the row is what the
/// order was sent under. `handover::take_over` calls it before the engine ticks or the web serves a request. Each write is
/// one key-scoped statement. Returns how many it filled.
pub fn backfill_snapshots(c: &Connection) -> Result<usize, EngineError> {
    let mut s = c.prepare("SELECT id FROM bots WHERE json_extract(transient_data, '$.rust_placement') IS NOT NULL \
                           AND json_type(transient_data, '$.rust_placement.allocations') IS NULL ORDER BY id")?;
    let ids = s.query_map([], |r| r.get(0))?.collect::<Result<Vec<i64>, _>>()?;
    for id in &ids {
        let bot = model::load_bot(c, *id)?;
        let allocations = bot.settings.get("allocations").cloned().unwrap_or(Value::Null);
        c.execute("UPDATE bots SET transient_data = json_set(transient_data, '$.rust_placement.exchange_id', ?1, \
                   '$.rust_placement.quote_asset_id', ?2, '$.rust_placement.allocations', json(?3)) WHERE id = ?4",
                  params![bot.exchange_id, bot.quote_asset_id(), allocations.to_string(), id])?;
    }
    Ok(ids.len())
}

/// Re-read under the write lock: is the intent with this cl_ord_id still the bot's unresolved one?
pub(crate) fn still_pending(c: &Connection, bot_id: i64, cl_ord_id: &str) -> Result<bool, EngineError> {
    Ok(model::load_bot(c, bot_id)?.rust_placement().is_some_and(|v| v["cl_ord_id"] == cl_ord_id))
}
fn gone(bot_id: i64) -> EngineError { EngineError::Data(format!("bot {bot_id} has no matching unresolved order")) }

// A Rust-only key, written and removed without touching updated_at: a clean tick leaves nothing 2.x would not.
pub(crate) fn set_intent(c: &Connection, bot_id: i64, v: Option<&Value>) -> Result<(), EngineError> {
    match v {
        Some(v) => c.execute("UPDATE bots SET transient_data = json_set(transient_data, '$.rust_placement', json(?1)) WHERE id = ?2", params![v.to_string(), bot_id])?,
        None => c.execute("UPDATE bots SET transient_data = json_remove(transient_data, '$.rust_placement') WHERE id = ?1", [bot_id])?,
    };
    Ok(())
}

/// After a run is rescheduled (an intent settled, placed or not, or a failure that reschedules), nothing is placed before
/// the bot's next checkpoint, as Bot::ActionJob's next run of a failed run is at next_interval_checkpoint_at
///. Written with `json_set` (in the transaction that settles an intent), so a restart honours it
/// (run::step_bot), together with the schedule it was computed under: a fresh start or an interval edit voids it. The
/// deferred tick removes it (tick::tick_recovering). A Rust-only key, outside the parity snapshots, like `rust_placement`.
pub fn defer_to_next_checkpoint(c: &Connection, bot: &Bot, now: DateTime<Utc>) -> Result<(), EngineError> {
    wait_until(c, bot, now, |cps| cps.next_us)
}

/// A failure deferral uses the producing fenced handle, never a post-call lookup.
pub fn defer_failure(c:&model::FencedTransaction<'_>,bot:&Bot,now:DateTime<Utc>)->Result<(),EngineError>{
    defer_to_next_checkpoint(c,bot,now)?;
    let producer=c.producer_version().map(|version|version.cache_stamp());
    c.execute("UPDATE bots SET transient_data=json_set(transient_data,'$.rust_defer_until.origin','venue','$.rust_defer_until.producer',json(?1)) WHERE id=?2",params![serde_json::to_string(&producer).map_err(|_|EngineError::Data("failure producer serialization failed".into()))?,bot.id])?;
    Ok(())
}

/// A wait that has already ended (at the bot's last checkpoint): the bot is due at once, across a restart too, until its next
/// tick removes it. What a continue start that 2.x runs at once leaves (run::step_bot).
pub fn run_now(c: &Connection, bot: &Bot, now: DateTime<Utc>) -> Result<(), EngineError> {
    wait_until(c, bot, now, |cps| cps.last_us)
}

/// Removes `rust_defer_until`: one bot's, or every bot's (`None`, the handback). The one statement every path uses.
pub fn remove_wait(c: &Connection, bot_id: Option<i64>) -> Result<(), EngineError> {
    c.execute("UPDATE bots SET transient_data = json_remove(transient_data, '$.rust_defer_until') \
               WHERE (?1 IS NULL OR id = ?1) AND json_type(transient_data, '$.rust_defer_until') IS NOT NULL", [bot_id])?;
    Ok(())
}

fn wait_until(c: &Connection, bot: &Bot, now: DateTime<Utc>, pick: fn(super::schedule::Checkpoints) -> i64) -> Result<(), EngineError> {
    let (Some(anchor), Some(eff), Some(schedule)) = (bot.started_at_us()?, bot.effective(), bot.schedule_key()?) else { return Ok(()) };
    let at = pick(checkpoints(anchor, now.timestamp_micros(), eff)?);
    let until = DateTime::from_timestamp_micros(at).ok_or_else(super::schedule::time_range_error)?.to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    c.execute("UPDATE bots SET transient_data = json_set(transient_data, '$.rust_defer_until', json(?1)) WHERE id = ?2",
              params![json!({ "until": until, "schedule": schedule, "origin": "local" }).to_string(), bot.id])?;
    Ok(())
}

/// Tests only: the intent for `plan`, written without the fence (a fixture may write one on a stopped bot). Engine code
/// writes intents only through `begin_unless_changed`.
pub fn begin(c: &Connection, bot: &Bot, plan: &OrderPlan, clock: &dyn Clock) -> Result<Intent, EngineError> {
    begin_unfenced(c, bot, plan, None, false, clock)
}

/// Tests only: an operation context and a sale's loss verdict, driven without the sizing fence.
pub fn begin_unfenced(c: &Connection, bot: &Bot, plan: &OrderPlan, op: Option<Op<'_>>, loss: bool, clock: &dyn Clock) -> Result<Intent, EngineError> {
    match begin_checked(c, bot, plan, clock, None, None, None, op, loss, None)? {
        Begun::Intent(intent) => Ok(*intent),
        Begun::BelowMinimum(_) => Err(EngineError::Data("order below minimum after exact cap guard".into())),
        Begun::Changed | Begun::Fenced | Begun::CredentialsChanged | Begun::LedgerStale(_) | Begun::WashSaleLocked => Err(EngineError::Data("unfenced placement skipped".into())),
    }
}

/// Tests only: `begin` with the sending venue's `identity`, unfenced.
pub fn begin_identified(c: &Connection, bot: &Bot, plan: &OrderPlan, identity: Option<Value>, clock: &dyn Clock) -> Result<Begun, EngineError> {
    begin_checked(c, bot, plan, clock, None, None, identity, None, false, None)
}

/// `begin`, fenced: under the same write lock, the bot must still be working and its composition (exchange, quote asset and
/// allocations, compared by value as `stranded` compares them) must still be what `sized_from` holds. Every ticker used
/// to size the basket must also match (names, asset ids, availability, precision and minimums). Otherwise no intent is
/// written, nothing will be sent, and `Begun::Changed` is returned with one log line naming the reason; the next pass sees the new row.
/// A bot no longer on the run that sized it (stopped, or stopped and started again) answers `Begun::Fenced` instead.
///
/// 2.x's leg loop fences a stop, or a stop and a restart, the same way (Automation::Statusable#stopped_mid_tick?) but not an
/// edit: it places an order sized before an edit landed, a divergence. The fence only ever removes such
/// an order; what it would have bought stays owed through pending_quote_amount.
pub fn begin_unless_changed(c: &Connection, sized_from: &Bot, plan: &OrderPlan, tickers: &[&model::Ticker], composition: &Value, reconciled: &super::splits::Snapshot, clock: &dyn Clock) -> Result<Begun, EngineError> {
    begin_checked(c, sized_from, plan, clock, Some((tickers, composition, reconciled)), None, None, None, false, None)
}

/// BelowMinimum: the exact-cap guard (amount::guard_exact_cap) reduced the order below the venue minimum; the
/// leg is reported as skipped, never placed. Fenced: a stop, or a stop and a restart, took the run from the tick that
/// sized the order (Automation::Statusable::FENCED); that tick writes nothing more to the bot.
/// LedgerStale: the account ledger stopped being fresh after the order was sized (a sync started or failed meanwhile);
/// nothing was written or sent, and the tick returns its checkpoint (tick.rs) instead of ending as a success.
/// WashSaleLocked: a buy of an asset the account locked after it was sized; nothing
/// was written.
pub enum Begun { Intent(Box<Intent>), Changed, Fenced, CredentialsChanged, BelowMinimum(Box<OrderPlan>), LedgerStale(Box<super::staleness::Stale>), WashSaleLocked }
/// Production placement always passes the version captured with the venue credentials (L).
#[allow(clippy::too_many_arguments)]
/// `identity` is the sending venue's `placement_identity()`: recorded in the intent before the send, so recovery never asks
/// another account or another Alpaca host about this order (`identity_mismatch`).
/// `loss`: a sell the caller judged a sale at a loss (wash::sell_at_loss over the sized order): its wash-sale claim is taken
/// in the intent's own transaction, after every fence (D-WASH-CLAIM-WITH-INTENT).
pub fn begin_with_credentials(c: &Connection, bot: &Bot, plan: &OrderPlan, tickers: &[&model::Ticker], composition: &Value, reconciled: &super::splits::Snapshot, version: &Option<model::CredentialVersion>, identity: Option<Value>, loss: bool, clock: &dyn Clock) -> Result<Begun, EngineError> {
    begin_checked(c,bot,plan,clock,Some((tickers,composition,reconciled)),Some(version),identity,None,loss,None)
}

/// An intent's order kind; one written before rebalancing existed names none: it was a REGULAR order. None: unreadable.
pub fn intent_kind(v: &Value) -> Option<TxKind> {
    match v.get("transaction_type") { None | Some(Value::Null) => Some(TxKind::Regular), Some(x) => x.as_str().and_then(TxKind::parse) }
}

/// A REBALANCE order's intent (Bot::Rebalancer#place_rebalance_order). It belongs to no DCA run: a stopped bot rebalances.
/// Its claim is what it was sized from: under the intent's write lock the bot must not be deleted or archived, and its
/// composition, member rows, split rows, tickers, eligibility and credentials must be what the sizing read, as for a DCA
/// order (a stop, a reversal or a settings edit changes the snapshot); the send checks the same claim again
/// (`rebalance_claim_holds`). `state` is the pending phase written in the intent's own transaction (set_rebalance_pending!
/// for a sell, mark_buy_attempted! for a buy), so a crash after the send always leaves both the intent and the phase.
#[allow(clippy::too_many_arguments)]
/// A sell's `loss` claims the lock and rewrites 2.x's three keys in the same transaction.
pub fn begin_rebalance(c: &Connection, bot: &Bot, plan: &OrderPlan, tickers: &[&model::Ticker], composition: &Value, reconciled: &super::splits::Snapshot, version: &Option<model::CredentialVersion>, identity: Option<Value>, state: &super::rebalance::Pending, loss: bool, generation: Option<i64>, clock: &dyn Clock) -> Result<Begun, EngineError> {
    begin_checked(c,bot,plan,clock,Some((tickers,composition,reconciled)),Some(version),identity,Some(Op::Rebalance(state)),loss,generation)
}
/// A composition operation's intent, with the same snapshot, credential and reversal fences as rebalance.
#[allow(clippy::too_many_arguments)]
pub fn begin_operation(c: &Connection, bot: &Bot, plan: &OrderPlan, tickers: &[&model::Ticker], composition: &Value, reconciled: &super::splits::Snapshot, version: &Option<model::CredentialVersion>, identity: Option<Value>, op: Op<'_>, loss: bool, clock: &dyn Clock) -> Result<Begun, EngineError> {
    begin_checked(c, bot, plan, clock, Some((tickers, composition, reconciled)), Some(version), identity, Some(op), loss, None)
}
#[allow(clippy::too_many_arguments)]
fn begin_checked(c: &Connection, bot: &Bot, plan: &OrderPlan, clock: &dyn Clock, fence: Option<(&[&model::Ticker], &Value, &super::splits::Snapshot)>, version: Option<&Option<model::CredentialVersion>>, identity: Option<Value>, op: Option<Op<'_>>, loss: bool, generation: Option<i64>) -> Result<Begun, EngineError> {
    let context_matches = matches!((plan.kind, op),
        (TxKind::Regular, None) | (TxKind::Rebalance, Some(Op::Rebalance(_))) |
        (TxKind::Liquidation, Some(Op::Liquidation { .. })) | (TxKind::Redeploy, Some(Op::Redeploy)));
    if !context_matches { return Err(EngineError::Data("order kind does not match its operation context".into())); }
    let tx = model::immediate(c)?; // check-and-set under one write lock
    let current = model::load_bot(&tx, bot.id)?;
    // D-REBALANCE-ON-START: a requested evaluation is refused by a start (or stop) since its wait check.
    if generation.is_some_and(|g| current.run_generation() != g) {
        super::log(&format!("[engine] bot {}: {} order not placed: the bot was started or stopped after it was sized", bot.id, plan.ticker.ticker));
        return Ok(Begun::Fenced);
    }
    if plan.kind == TxKind::Rebalance && (current.transient["rebalance_pending"]["phase"] == "ambiguous"
        || current.transient["rust_rebalance_resolution"] != bot.transient["rust_rebalance_resolution"]) { return Ok(Begun::Changed); }
    if current.rust_placement().is_some() {
        return Err(EngineError::Data(format!("bot {} already has an unresolved order", bot.id)));
    }
    let venue = model::exchange_type(&tx, &current)?;
    let refusal = match buy_only_refusal(&venue, plan) { None => stopped_pair(&tx, &venue, &plan.ticker, current.exchange_id)?, refusal => refusal };
    if let Some(refusal) = refusal {
        super::log(&format!("[engine] bot {}: {refusal}", bot.id));
        return Ok(Begun::Changed);
    }
    // The wash-sale re-read: a buy sized before another venue's sale locked its asset is not placed.
    if plan.side == Side::Buy && super::wash::locked(&tx, current.user_id, clock)?.contains(&plan.ticker.base_asset_id) { return Ok(Begun::WashSaleLocked); }
    // The placement barrier (plan r4): no order while a reversal's cancel of an order it captured is not recorded. Checked
    // here, under the intent's own write lock, so no schedule or race lets an order out beside one the flip is cancelling.
    if super::reversal::barred(&current) {
        super::log(&format!("[engine] bot {}: {} order not placed: a reversal's cancels are not recorded yet", bot.id, plan.ticker.ticker));
        return Ok(Begun::Changed);
    }
    // D-KUCOIN-HF-RETENTION: nor while one of its KuCoin orders cannot be told (reconcile::barrier), whatever its pair.
    if let Some((tx_id, why)) = super::reconcile::barrier(&tx, bot.id)? {
        super::log(&format!("[engine] bot {}: {} order not placed: KuCoin order of transaction {tx_id}: {why}", bot.id, plan.ticker.ticker));
        return Ok(Begun::Changed);
    }
    if let Some(version) = version {
        let fresh=match version {Some(v)=>model::credential_is_current(&tx,v)?,None=>false};
        if !fresh {
            super::log(&format!("[engine] bot {}: credentials changed; order not placed; retry with fresh credentials", bot.id));
            return Ok(Begun::CredentialsChanged);
        }
        // #710: the key it was sized with is still the bot's account's (a move of the bot leaves the old key current).
        if let Some(v) = version { if !key_is_bots(&tx, v, bot.id)? {
            super::log(&format!("[engine] bot {}: its account changed; order not placed; retry with its account's key", bot.id));
            return Ok(Begun::CredentialsChanged);
        } }
    }
    if let Some((tickers, composition, reconciled)) = fence {
        let mut ticker_changed = false;
        for ticker in tickers {
            if model::ticker_by_id(&tx, bot.exchange_id, ticker.id)?.as_ref() != Some(*ticker) {
                ticker_changed = true;
                break;
            }
        }
        // Still the run that sized it: a stop and a start put the row back to working, so it must still be the claim this tick
        // took (Automation::Statusable#stopped_mid_tick?): executing, with the same started_at and last_action_job_at.
        let same_run = match plan.kind {
            // A web write that added to the bot's history meanwhile (a CSV import, web::bot::csv) bumped its history generation:
            // the leg was sized from holdings that are no longer the bot's. A stop or a start does not hold it.
            TxKind::Rebalance | TxKind::Liquidation | TxKind::Redeploy => !matches!(current.status, crate::enums::BotStatus::Deleted | crate::enums::BotStatus::Archived)
                && current.history_generation() == bot.history_generation(),
            TxKind::Regular => current.status == crate::enums::BotStatus::Executing && current.run_identity()? == bot.run_identity()?,
        };
        if !same_run {
            super::log(&format!("[engine] bot {}: {} order not placed: it was stopped after it was sized", bot.id, plan.ticker.ticker));
            return Ok(Begun::Fenced);
        }
        let reason = if (current.exchange_id, current.quote_asset_id(), current.settings.get("allocations"))
                != (bot.exchange_id, bot.quote_asset_id(), bot.settings.get("allocations")) { Some("its composition changed") }
            else if &snapshot_for(&tx, &current, plan.kind)? != composition { Some("its member rows or index settings changed") }
            else if current.restatement_generation != reconciled.generation { Some("its split rows changed") }
            // A14b: a split of an asset the base cap counts, stored or come into effect since sizing (no generation moves for it).
            else if super::splits::cap_dependencies(&tx, &current, clock.now())? != reconciled.cap { Some("its base cap's split rows changed") }
            else if let Some(stale) = super::staleness::ledger_stale(&tx, &current, clock.now())? {
                // Usually another bot's order on the same key woke the ledger sync after this one was sized. Nothing is
                // sent on that ledger; the tick hands its checkpoint back and sizes again once the sync completes.
                super::log(&format!("[engine] bot {}: {} order not placed: its account ledger needs a complete refresh after it was sized; the tick waits for the refresh and sizes again", bot.id, plan.ticker.ticker));
                return Ok(Begun::LedgerStale(Box::new(stale)));
            }
            else if ticker_changed || tickers.iter().any(|t| !t.available || !t.trading_enabled) { Some("its ticker data changed or is unavailable") }
            else if !(match plan.kind { TxKind::Rebalance | TxKind::Liquidation | TxKind::Redeploy => super::eligibility::rebalance_reasons(&tx, &current)?, TxKind::Regular => super::eligibility::bot_reasons(&tx, &current)? }).is_empty() {
                Some("its members or provider are no longer eligible")
            }
            // PLAN index-as-ingredient §3.4: a grouped bot's named sale is judged on its own pair, not on any group.
            // The leg's own catalogue, judged here so one that expired while the leg was priced and sized refuses it.
            else if plan.kind == TxKind::Liquidation && current.stored_groups() {
                if let Some(stale) = super::staleness::leg_catalogue_stale(&tx, &current, &plan.ticker, clock.now())? {
                    super::log(&format!("[engine] bot {}: {} order not placed: {} after it was sized", bot.id, plan.ticker.ticker, stale.message));
                    return Ok(Begun::LedgerStale(Box::new(stale)));
                }
                None
            }
            else if super::provider::stale(&tx, &current)?.is_some() { Some("its index provider configuration changed") }
            else if super::staleness::ranking_stale(&tx, &current, clock.now())?.is_some() { Some("its index ranking is no longer usable") }
            // D-INDEX-RETIRED-KEPT: a retired index trades only a membership this engine composed from it.
            else if super::index::retired_uncomposed(&tx, &current)? {
                Some("its index was retired and its members are not this engine's composition of it")
            }
            // D-INDEX-RETIRED-PAIR: a frozen member's pair left the venue or quote since the refresh (the next one drops it).
            else if super::index::frozen_pair_lost(&tx, &current)? { Some("a retired index member's pair is no longer tradable") }
            else { None };
        if let Some(reason) = reason {
            super::log(&format!("[engine] bot {}: {} order not placed: {reason} after it was sized", bot.id, plan.ticker.ticker));
            return Ok(Begun::Changed);
        }
    }
    let guarded;
    // The exact quote cap bounds what a REGULAR BUY spends; a sell spends nothing (2.x's QuoteAmountLimitable decorates the buy
    // carry), and guard_exact_cap passes a REBALANCE buy through untouched.
    let plan = if plan.side == Side::Buy {
        let safe = match super::amount::guard_exact_cap(&tx, &current, plan)? {
            super::amount::CapGuard::Place(safe) => safe,
            super::amount::CapGuard::BelowMinimum(skipped) => return Ok(Begun::BelowMinimum(Box::new(skipped))),
        };
        guarded = safe;
        &guarded
    } else { plan };
    let now = clock.now(); // the deadline must be in the future when Kraken receives the order
    let cap = fence.filter(|_| current.base_amount_limited()).map(|(_, _, reconciled)| reconciled.cap.clone());
    let mut intent = Intent { cap, wash_claim: None, send_by: None, source: None, symbol: plan.ticker.ticker.clone(), bot_id: bot.id, run: match plan.kind { TxKind::Regular => Some(bot.run_identity()?), TxKind::Rebalance | TxKind::Liquidation | TxKind::Redeploy => None }, credential_version: match version {Some(v)=>v.clone(),None=>model::credential_version(&tx,bot)?}, cl_ord_id: uuid::Uuid::new_v4().to_string(), deadline: now.checked_add_signed(Duration::seconds(DEADLINE_SECONDS)).ok_or_else(super::schedule::time_range_error)?, at: now, plan: plan.clone() };
    // Before anything is committed or sent: an intent recovery or `resolve-placement` could not read back would strand the
    // bot after a real order. Such a plan is refused as 2.x fails a StandardError raised inside execute_action
    // (execution_failed, no retry; the next checkpoint sizes afresh). Dropping `tx` rolls back. The read-back resolves the
    // intent's own ticker by its id, as recovery will.
    let mut v = intent.to_json()?;
    Intent::from_json(&tx, bot, &v,intent.credential_version.clone())?;
    // What the order is sent under: `stranded` refuses any change to it until the order settles.
    v["exchange_id"] = json!(current.exchange_id);
    // #710: the account it is placed on; the order is that account's when accepted, whatever the bot's is by then.
    v["account_id"] = json!(crate::identity::account_of_bot(&tx, current.id)?);
    v["quote_asset_id"] = json!(current.quote_asset_id());
    v["allocations"] = current.settings.get("allocations").cloned().unwrap_or(Value::Null);
    v["composition"] = snapshot_for(&tx, &current, plan.kind)?;
    if let Some(Value::Object(identity)) = identity { for (k, value) in identity { v[k] = value; } }
    // The sale's wash-sale claim, after every fence (as 2.x claims after #stopped_mid_tick?), with the intent.
    let asset = plan.ticker.base_asset_id;
    if plan.side == Side::Sell {
        match plan.kind {
            TxKind::Rebalance => super::wash::claim_rebalance_sell(&tx, &current, asset, loss, now)?,
            TxKind::Regular | TxKind::Liquidation => {
                if loss {
                    if let Some(claim) = super::wash::claim(&tx, current.user_id, asset, now.date_naive(), now)? {
                        let held = super::wash::Held { asset_id: asset, claim };
                        v["wash_claim"] = held.to_json();
                        intent.wash_claim = Some(held);
                    }
                }
            }
            TxKind::Redeploy => {}
        }
    }
    set_intent(&tx, bot.id, Some(&v))?;
    match op {
        Some(Op::Rebalance(state)) => super::rebalance::set_pending(&tx, bot.id, state)?,
        Some(Op::Liquidation { symbol }) => super::composition::start(&tx, bot.id, plan.kind, &intent.cl_ord_id, Some(symbol))?,
        Some(Op::Redeploy) => super::composition::start(&tx, bot.id, plan.kind, &intent.cl_ord_id, None)?,
        None => {}
    }
    tx.commit()?; // durable before the send
    Ok(Begun::Intent(Box::new(intent)))
}

/// `Intent::source` of a signal bot's order.
pub const SIGNAL_SOURCE: &str = "signal";

/// What `begin_signal` found under the intent's write lock. Only `Intent` wrote one; `Stopped` and `Disabled` consumed a
/// webhook call with its `signal_ignored` line, `Locked` (a buy of an asset the account locked since the order was sized)
/// with none; `BelowMinimum` (D-SIG-CAP): the exact cap guard reduced a webhook buy below the venue's minimum, its skipped
/// row, its line and the consumed call written in the claim's transaction. An API request is never consumed here: its
/// caller answers it. `Expired`: past an API request's `send_by`. `CapReached`: an API buy the spending cap does not cover
/// (what it leaves). The others changed nothing, and a webhook call stays for the next pass.
#[derive(Debug)]
pub enum SignalClaim { Intent(Box<Intent>), Blocked, Stopped, Disabled, Gone, Changed, CredentialsChanged, Locked, BelowMinimum, Expired, CapReached(BigDec) }

/// Who a signal bot's order is for (PLAN-A9 r1 §1): a webhook call (consumed with the intent), an API request (taken by the
/// engine, consumed with the intent: `sending`), or the one more attempt after a placement-safe rejection, which 2.x
/// places at once whatever happened meanwhile (only the barrier, the pair, the credentials and an API request's send
/// deadline are asked).
#[derive(Clone, Copy)]
pub enum Claim<'a> { Webhook(&'a model::SignalCall), Api(&'a super::api_orders::Request), Replace { send_by: Option<DateTime<Utc>> } }

/// A signal bot's intent (plan 8a §R4, §R10): `run: None`, `source: "signal"`. In its own immediate transaction:
/// - the barrier (engine::signal::blocked: 2.x's unresolved marker or an unresolved intent) stands → `Blocked`;
/// - for a webhook call: it is still queued (`Gone`), the bot still works (a stop that committed first: `Stopped`, which
///   logs `signal_ignored` as 2.x's job would at its start) and the rule is still on (`Disabled`, the same line);
/// - for an API request: it is still taken by this engine (`Gone`), before its `send_by` (`Expired`), the bot still works
///   (`Stopped`), and a buy is covered by the spending cap (`CapReached`: refused, never clamped);
/// - a buy of an asset locked since it was sized (`Locked`), on both;
/// - the exchange and the pair are what the order was sized from (`Changed`), and the credentials too;
/// - the call is removed, or the request marked `sending`, in the transaction that writes the intent.
#[allow(clippy::too_many_arguments)]
pub fn begin_signal(c: &Connection, sized_from: &Bot, plan: &OrderPlan, claim: Claim<'_>, version: &Option<model::CredentialVersion>, identity: Option<Value>, clock: &dyn Clock) -> Result<SignalClaim, EngineError> {
    let tx = model::immediate(c)?;
    let current = model::load_bot(&tx, sized_from.id)?;
    if super::signal::blocked(&current) { return Ok(SignalClaim::Blocked); }
    // D-KUCOIN-HF-RETENTION: an HF order this bot cannot tell blocks it as an unresolved intent does; the call waits.
    if let Some((tx_id, why)) = super::reconcile::barrier(&tx, current.id)? {
        super::log(&format!("[engine] bot {}: {} order not placed: KuCoin order of transaction {tx_id}: {why}", current.id, plan.ticker.ticker));
        return Ok(SignalClaim::Blocked);
    }
    let now = clock.now();
    let call = match claim { Claim::Webhook(call) => Some(call), Claim::Api(_) | Claim::Replace { .. } => None };
    let send_by = match claim { Claim::Api(request) => Some(request.send_by), Claim::Replace { send_by } => send_by, Claim::Webhook(_) => None };
    if send_by.is_some_and(|by| now > by) { return Ok(SignalClaim::Expired); }
    if let Claim::Api(request) = claim {
        if !super::api_orders::still_taken(&tx, request.id)? { return Ok(SignalClaim::Gone); }
        if !crate::enums::BOT_WORKING.contains(&current.status) { return Ok(SignalClaim::Stopped); }
        if super::signal::locked_buy(&tx, &current, &plan.ticker, plan.side, now)? { return Ok(SignalClaim::Locked); }
    }
    if let Some(call) = call {
        if !current.signal_calls()?.iter().any(|x| x.source == call.source) { return Ok(SignalClaim::Gone); }
        let refused = if !crate::enums::BOT_WORKING.contains(&current.status) { Some(SignalClaim::Stopped) }
            else if !model::signal(&tx, call.signal_id)?.is_some_and(|s| s.enabled) { Some(SignalClaim::Disabled) }
            else { None };
        if let Some(refused) = refused {
            super::signal::consume(&tx, current.id, call, Some("signal_ignored"), now)?;
            tx.commit()?;
            return Ok(refused);
        }
        // #checked_amount_info's re-read (the one more attempt after a safe rejection places at once, without it).
        if super::signal::locked_buy(&tx, &current, &plan.ticker, plan.side, now)? {
            super::signal::consume(&tx, current.id, call, None, now)?;
            tx.commit()?;
            return Ok(SignalClaim::Locked);
        }
    }
    if (current.exchange_id, &current.settings) != (sized_from.exchange_id, &sized_from.settings) {
        super::log(&format!("[engine] bot {}: {} order not placed: its exchange or pair changed after it was sized", sized_from.id, plan.ticker.ticker));
        return Ok(SignalClaim::Changed);
    }
    if let Some(refusal) = stopped_pair(&tx, &model::exchange_type(&tx, &current)?, &plan.ticker, current.exchange_id)? {
        super::log(&format!("[engine] bot {}: {refusal}", sized_from.id));
        return Ok(SignalClaim::Changed);
    }
    let fresh = match version { Some(v) => model::credential_is_current(&tx, v)?, None => false };
    if !fresh {
        super::log(&format!("[engine] bot {}: credentials changed; order not placed; retry with fresh credentials", sized_from.id));
        return Ok(SignalClaim::CredentialsChanged);
    }
    if let Some(v) = version { if !key_is_bots(&tx, v, current.id)? {
        super::log(&format!("[engine] bot {}: its account changed; order not placed; retry with its account's key", sized_from.id));
        return Ok(SignalClaim::CredentialsChanged);
    } }
    // D-SIG-CAP: the exact cap bounds a buy under the intent lock, on the call and on the one more attempt alike. A reduction
    // under the venue's minimum is the skipped row 2.x writes for an order under it, with the call consumed.
    // An API buy names its amount: one the cap does not fully cover is refused, never clamped (Jan, 2026-10-31).
    if matches!(claim, Claim::Api(_)) && plan.side == Side::Buy {
        if let Some(left) = super::accounting::exact_cap_available(&tx, &current)? {
            if plan.quote_amount > left { return Ok(SignalClaim::CapReached(left)); }
        }
    }
    let guarded;
    let plan = if plan.side == Side::Buy {
        match super::amount::guard_exact_cap(&tx, &current, plan)? {
            // Within the cap by its quote, but not once floored to what the venue is sent: refused too: one the cap does not fully cover is refused, never clamped (Jan, 2026-10-31).
            super::amount::CapGuard::Place(safe) if matches!(claim, Claim::Api(_)) && (safe.amount != plan.amount || safe.quote_amount != plan.quote_amount) => {
                return Ok(SignalClaim::CapReached(super::accounting::exact_cap_available(&tx, &current)?.unwrap_or_else(BigDec::zero)));
            }
            super::amount::CapGuard::BelowMinimum(_) if matches!(claim, Claim::Api(_)) => {
                return Ok(SignalClaim::CapReached(super::accounting::exact_cap_available(&tx, &current)?.unwrap_or_else(BigDec::zero)));
            }
            super::amount::CapGuard::Place(safe) => { guarded = safe; &guarded }
            super::amount::CapGuard::BelowMinimum(skipped) => {
                super::log(&format!("execute_signal bot={} event=order_skipped base={} quote={}", current.id, skipped.ticker.base_symbol, skipped.ticker.quote_symbol));
                let fenced = model::check_credential_result(&tx, version)?;
                model::log_activity(&tx, current.id, "order_skipped", Level::Warning, skipped.log_details(), now)?;
                write_order_row(&fenced, &current, &skipped, RowKind::Skipped, now)?;
                drop(fenced);
                if let Some(call) = call { super::signal::consume(&tx, current.id, call, None, now)?; }
                tx.commit()?;
                return Ok(SignalClaim::BelowMinimum);
            }
        }
    } else { plan };
    let intent = Intent { cap: None, wash_claim: None, send_by, source: Some(SIGNAL_SOURCE.into()), symbol: plan.ticker.ticker.clone(), bot_id: current.id, run: None, credential_version: version.clone(),
                          cl_ord_id: uuid::Uuid::new_v4().to_string(), deadline: now.checked_add_signed(Duration::seconds(DEADLINE_SECONDS)).ok_or_else(super::schedule::time_range_error)?,
                          at: now, plan: plan.clone() };
    let mut v = intent.to_json()?;
    Intent::from_json(&tx, &current, &v, intent.credential_version.clone())?;
    v["exchange_id"] = json!(current.exchange_id);
    // #710: the account it is placed on; the order is that account's when accepted, whatever the bot's is by then.
    v["account_id"] = json!(crate::identity::account_of_bot(&tx, current.id)?);
    v["quote_asset_id"] = json!(current.quote_asset_id());
    v["allocations"] = current.settings.get("allocations").cloned().unwrap_or(Value::Null);
    v["composition"] = composition_snapshot(&tx, &current)?;
    if let Some(Value::Object(identity)) = identity { for (k, value) in identity { v[k] = value; } }
    set_intent(&tx, current.id, Some(&v))?;
    if let Some(call) = call { super::signal::consume(&tx, current.id, call, None, now)?; }
    if let Claim::Api(request) = claim { super::api_orders::sending(&tx, request.id, &intent.cl_ord_id)?; }
    tx.commit()?; // durable before the send, the call or the request with it
    Ok(SignalClaim::Intent(Box::new(intent)))
}

/// BelowMinimum (D-BELOW-MIN-REJECTION): the venue definitively refused a scheduled DCA buy leg as under its minimum
/// order size (`below_minimum`). `send_recorded` writes no failed row and clears the intent; the tick reports the leg as
/// the pre-check reports one it skips (tick::record_skipped). 2.x records a failed order.
#[derive(Debug)]
pub enum Sent { Accepted(String), Rejected(Vec<String>), Ambiguous(String), NotSent(String), Fenced, BelowMinimum(Vec<String>) }

/// How the display (D-RAW-REFUSALS-COPY) finds a BELOW_MINIMUM row in a STORED refusal text, which is not what the engine
/// asks: the adapters store the venue's message without its code (Binance `msg`, MEXC `msg`, Bybit `retMsg`), or the whole
/// body (Bitvavo, Bitget's non-2xx answers).
#[derive(Clone, Copy)]
enum Shown {
    /// The stored text contains it.
    Text(&'static str),
    /// The stored text is a JSON body whose `key` is the row's code.
    BodyCode(&'static str),
}

/// One "order too small" answer, as two readers use it.
struct BelowMinimum {
    venue: &'static str,
    /// The engine's match (D-BELOW-MIN-REJECTION): a `VenueError::Coded` refusal with this code whose text starts with
    /// `prefix` ("" for any); without a code, the text's prefix alone.
    code: Option<&'static str>,
    prefix: &'static str,
    /// The display's match, and whether the text continues with the minimum ("…less than :1USDT").
    shown: Shown,
    minimum: bool,
    /// Whether the engine skips a scheduled DCA buy leg so refused. False: a display-only row the engine never classified
    /// (adding it to the skip would change what the engine does).
    skips: bool,
}
const fn row(venue: &'static str, code: Option<&'static str>, prefix: &'static str, shown: Shown, minimum: bool, skips: bool) -> BelowMinimum {
    BelowMinimum { venue, code, prefix, shown, minimum, skips }
}
use Shown::{BodyCode, Text};

/// D-BELOW-MIN-REJECTION's table (the `skips` rows), which D-RAW-REFUSALS-COPY also reads to word a too-small refusal the
/// engine does not skip (a sell, a signal order, a rebalance leg, a display-only venue). Only definitive refusals are asked
/// by the engine (after `add_outcome_unknown` and the adapters' own ambiguity), and every message of a refusal must match:
/// a mixed refusal stays a failure. Upper limits and precision failures never match. Venues without a `skips` row (KuCoin,
/// Bitget, BingX, Bitrue, Coinbase, Gemini) have no cited too-small answer the engine skips: theirs stay failed rows.
const BELOW_MINIMUM: &[BelowMinimum] = &[
    // Binance spot API docs, Errors → Filter failures (-1013): "MIN_NOTIONAL: price * quantity is too low"; 2.x's own
    // fixture of the answer. Not "Filter failure: NOTIONAL",
    // whose range also has a maximum, nor LOT_SIZE (too high or too low, or off the step).
    row("Exchanges::Binance", Some("-1013"), "Filter failure: MIN_NOTIONAL", Text("Filter failure: MIN_NOTIONAL"), false, true),
    row("Exchanges::BinanceUs", Some("-1013"), "Filter failure: MIN_NOTIONAL", Text("Filter failure: MIN_NOTIONAL"), false, true),
    // MEXC spot v3 docs, Error Code: 30002 "The minimum transaction volume cannot be less than :" (30003 is the maximum),
    // followed by the minimum.
    row("Exchanges::Mexc", Some("30002"), "", Text("The minimum transaction volume cannot be less than :"), true, true),
    // Bybit v5 docs, Error codes (spot): 170140 "Order value exceeded lower limit", 170136 "Order quantity lower than the
    // minimum." (170137/170148 are precision).
    row("Exchanges::Bybit", Some("170140"), "", Text("Order value exceeded lower limit"), false, true),
    row("Exchanges::Bybit", Some("170136"), "", Text("Order quantity lower than the minimum."), false, true),
    // Bitvavo docs, Errors: 217 "`amountQuote` is below the minimum for this market", 212 "`amount` is below the minimum for
    // this market" (210 is the maximum). The stored text is the body: matched by its `errorCode`.
    row("Exchanges::Bitvavo", Some("217"), "", BodyCode("errorCode"), false, true),
    row("Exchanges::Bitvavo", Some("212"), "", BodyCode("errorCode"), false, true),
    // Kraken support, "API error messages": "EOrder:Order minimum not met (volume too low)".
    row("Exchanges::Kraken", None, "EOrder:Order minimum not met", Text("EOrder:Order minimum not met"), false, true),
    // Hyperliquid docs, Error responses: MinTradeNtl "Order must have minimum value of $10.", MinTradeSpotNtl "… of 10
    // {quote_token}." (2.x's own test records the latter as a hard rejection); as the status
    // error hyperliquid::add_order words it.
    row("Exchanges::Hyperliquid", None, "Hyperliquid order failed: Order must have minimum value of ",
        Text("Hyperliquid order failed: Order must have minimum value of "), true, true),
    // Alpaca's 403 to a crypto buy under its $10 floor: "cost basis must be >= minimal amount of order 10". Its numeric code
    // (40310000) is shared with other refusals (insufficient buying power), so the text decides.
    row("Exchanges::Alpaca", None, "cost basis must be >= minimal amount of order", Text("cost basis must be >= minimal amount of order "), true, true),
    // OKX docs, Error codes: 51020 "Your order should meet or exceed the minimum order amount." (as okx::api_error words it).
    row("Exchanges::Okx", None, "OKX API error 51020:", Text("OKX API error 51020:"), false, true),
    // Display only. Bitget docs, Error codes: 45110 "Less than the minimum order amount" (the scripted 2.x recordings
    // word it "less than the minimum order quantity": the code decides). A non-2xx answer is stored as its body; a 2xx
    // error envelope as bitget::api_error writes it, "Bitget API error 45110: …".
    row("Exchanges::Bitget", Some("45110"), "", BodyCode("code"), false, false),
    row("Exchanges::Bitget", Some("45110"), "", Text("Bitget API error 45110: "), false, false),
    // Display only. KuCoin docs, Spot error codes: 102435 "Below the minimum order size for the currency" (stored as
    // kucoin::api_error writes it, "KuCoin API error 102435: …"). Not in kucoin.rs HF_REFUSALS: that is an engine change.
    row("Exchanges::Kucoin", Some("102435"), "", Text("KuCoin API error 102435: Below the minimum order size for the currency"), false, false),
];

/// Is this definitive refusal the venue's "order too small" answer (BELOW_MINIMUM's `skips` rows)?
pub fn below_minimum(exchange_type: &str, code: Option<&str>, errors: &[String]) -> bool {
    !errors.is_empty() && errors.iter().all(|m| BELOW_MINIMUM.iter().filter(|r| r.skips).any(|r| r.venue == exchange_type
        && r.code.is_none_or(|w| code == Some(w)) && m.starts_with(r.prefix)))
}

/// D-RAW-REFUSALS-COPY (display only): is this stored refusal text one of BELOW_MINIMUM's answers, and the minimum it
/// quotes? The minimum is the text after the row's, up to the first ". " or the end with one trailing "." cut, and only
/// when that is wholly an amount: an optional "$", digits, an optional fraction, then optionally one space and 1–10 ASCII
/// letters ("1USDT", "$10", "10 USD", "10"). Anything else gives the sentence without it.
pub fn shown_below_minimum(exchange_type: &str, message: &str) -> Option<Option<String>> {
    let found = BELOW_MINIMUM.iter().filter(|r| r.venue == exchange_type).find(|r| match r.shown {
        Text(t) => message.contains(t),
        BodyCode(key) => crate::venue::binance::body_code(message, key).as_deref() == r.code,
    })?;
    let Text(t) = found.shown else { return Some(None) };
    if !found.minimum { return Some(None); }
    let rest = message.split_once(t).map(|(_, rest)| rest).unwrap_or_default();
    let rest = rest.split_once(". ").map_or(rest, |(head, _)| head);
    let rest = rest.strip_suffix('.').unwrap_or(rest);
    Some(plain_amount(rest).then(|| rest.to_string()))
}

fn plain_amount(s: &str) -> bool {
    let s = s.strip_prefix('$').unwrap_or(s);
    let number_end = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let (number, unit) = s.split_at(number_end);
    let digits = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    let number_ok = match number.split_once('.') { None => digits(number), Some((whole, fraction)) => digits(whole) && digits(fraction) };
    let unit = unit.strip_prefix(' ').unwrap_or(unit);
    number_ok && unit.len() <= 10 && unit.bytes().all(|b| b.is_ascii_alphabetic())
}

/// OM3b's scope: a scheduled DCA, basket or index BUY leg. Out of scope, as before: sells (selling freezes the buy carry),
/// signal orders (their own consumed-call lifecycle, engine::signal) and REBALANCE legs (a below-minimum rebalance buy
/// abandons its dust, rebalance.rs).
fn skips_below_minimum(intent: &Intent) -> bool {
    match intent.plan.kind {
        TxKind::Regular => intent.plan.side == Side::Buy && intent.run.is_some() && !intent.signal(),
        TxKind::Rebalance | TxKind::Liquidation | TxKind::Redeploy => false,
    }
}

/// Acquire the dispatch write lock before rechecking the captured generation. The crypto adapters and Alpaca have no
/// blocking preflight or session lock between this check and HTTP send. STOP can
/// invalidate this run while the response is in flight; the accepted order still gets recorded.
pub async fn send<V: Venue>(c: &Connection, venue: &V, intent: &Intent, clock: &dyn Clock) -> Result<Sent, EngineError> {
    // Preparation may perform HTTP. Refresh before the existing dispatch fence, so a rotation during
    // detection cannot authorize a send. The committed family, not the latest account mode, is authoritative.
    let bot = model::load_bot(c, intent.bot_id)?;
    if let Err(error) = venue.validate_preparation(bot.rust_placement().as_ref()).await {
        let dispatched = model::credential_write(c, &intent.credential_version, |tx| {
            let raw = model::load_bot(tx, intent.bot_id)?.rust_placement();
            Ok(raw.is_some_and(|v| v["cl_ord_id"] == intent.cl_ord_id && v["dispatched"] == true))
        })?;
        // A failed read proves nothing about an earlier dispatch. Only this unsent invocation
        // is refused; an existing ambiguous placement remains an obligation.
        if dispatched { return Ok(Sent::Ambiguous(format!("{}; previous dispatch remains unresolved", error.message()))); }
        return Ok(Sent::NotSent(error.message()));
    }
    {
        let tx = model::immediate(c)?;
        if !intent_owned(&tx, intent)? || !still_pending(&tx, intent.bot_id, &intent.cl_ord_id)? {
            // Fencing proves this invocation sent nothing. Only discard its own intent
            // if no earlier dispatch may have reached the venue; keep that evidence for recovery.
            let removed = tx.execute("UPDATE bots SET transient_data=json_remove(transient_data,'$.rust_placement') \
                        WHERE id=?1 AND json_extract(transient_data,'$.rust_placement.cl_ord_id')=?2 \
                        AND coalesce(json_extract(transient_data,'$.rust_placement.dispatched'),0)=0",
                       params![intent.bot_id, intent.cl_ord_id])?;
            // Provably never sent: a REBALANCE intent's phase goes with it, as the pre-transmission rescue undoes it.
            if removed == 1 { settle(&tx, intent.bot_id, intent, Settlement::NotPlaced(Reason::Fenced), clock.now())?; }
            tx.commit()?;
            return Ok(Sent::Fenced);
        }
        model::check_credential_result(&tx, &intent.credential_version)?;
        // A14b: the base cap's splits as sized, re-read under this lock at its own time. A split stored, or come into effect,
        // since then: nothing is sent, and the not-placed path clears the intent; the retry sizes on the restated cap.
        if let Some(cap) = &intent.cap {
            if super::splits::cap_dependencies(&tx, &model::load_bot(&tx, intent.bot_id)?, clock.now())? != *cap {
                super::log(&format!("[engine] bot {}: {} order not sent: its base cap's split rows changed after it was sized", intent.bot_id, intent.symbol));
                return Ok(Sent::NotSent("its base cap's split rows changed after it was sized".into()));
            }
        }
        tx.execute("UPDATE bots SET transient_data=json_set(transient_data,'$.rust_placement.dispatched',json('true')) WHERE id=?1", [intent.bot_id])?;
        tx.commit()?;
    }
    Ok(send_to_venue(venue, intent, clock).await)
}

/// Preparation carries its original producer across HTTP, just like balances and prices. A no-op
/// preparation does not introduce a credential requirement for other venues or the classic replay.
pub(crate) async fn prepare<V: Venue>(c: &Connection, venue: &V) -> Result<Result<(), VenueError>, EngineError> {
    let origin = venue.producer();
    let result = venue.prepare().await;
    let version = match &result { Ok(version) => version.clone(), Err(_) => origin };
    if version.is_some() { model::credential_write(c, &version, |_| Ok(()))?; }
    Ok(result.map(|_| ()))
}

/// An accepted order is an immutable fact, even when STOP/restart changed the run meanwhile.
/// Record and clear its intent in a new short transaction, before any follow-up work.
pub async fn send_recorded<V: Venue>(c: &Connection, venue: &V, bot: &Bot, intent: &Intent, clock: &dyn Clock) -> Result<Sent, EngineError> {
    let sent = send(c, venue, intent, clock).await?;
    let tx = model::immediate(c)?;
    match &sent {
        Sent::Accepted(id) => { record_accepted_in(&tx, bot, intent, id, clock.now())?; }
        Sent::Rejected(errors) => { record_rejected_in(&tx, bot, intent, errors, clock.now())?; }
        Sent::NotSent(message) => {
            if !still_pending(&tx, bot.id, &intent.cl_ord_id)? { return Err(gone(bot.id)); }
            set_intent(&tx, bot.id, None)?;
            settle(&tx, bot.id, intent, Settlement::NotPlaced(Reason::PreTransmission), clock.now())?;
            match intent.plan.kind {
                TxKind::Liquidation | TxKind::Redeploy => {
                    let name = super::composition::name(intent.plan.kind).expect("composition kind");
                    model::log_activity(&tx, bot.id, &format!("{name}_skipped"), Level::Info,
                        json!({"base":match intent.plan.kind { TxKind::Liquidation => &intent.plan.ticker.base_code, TxKind::Redeploy => &intent.plan.ticker.base_symbol, TxKind::Regular | TxKind::Rebalance => unreachable!() },"reason":format!("transient: {message}")}), clock.now())?;
                }
                TxKind::Regular | TxKind::Rebalance => {}
            }
        }
        // No failed row: the leg is the tick's to report as skipped. The intent goes in the same checks a rejection's row does.
        Sent::BelowMinimum(_) => {
            model::check_credential_result(&tx, &intent.credential_version)?;
            if !still_pending(&tx, bot.id, &intent.cl_ord_id)? { return Err(gone(bot.id)); }
            set_intent(&tx, bot.id, None)?;
        }
        Sent::Ambiguous(message) => match intent.plan.kind {
            TxKind::Liquidation | TxKind::Redeploy => {
                if still_pending(&tx, bot.id, &intent.cl_ord_id)? {
                    settle(&tx, bot.id, intent, Settlement::Halt(format!("placement outcome unknown: {message}")), clock.now())?;
                }
            }
            TxKind::Regular | TxKind::Rebalance => {}
        },
        Sent::Fenced => {}
    }
    tx.commit()?;
    Ok(sent)
}

fn intent_owned(c: &Connection, intent: &Intent) -> Result<bool, EngineError> {
    match intent.plan.kind {
        TxKind::Rebalance | TxKind::Liquidation | TxKind::Redeploy => rebalance_claim_holds(c, intent.bot_id),
        TxKind::Regular => {
            if intent.signal() { return signal_claim_holds(c, intent.bot_id); }
            match &intent.run { Some(run) => model::owns_identity(c, intent.bot_id, run), None => Ok(false) }
        }
    }
}

/// A signal bot's intent (`begin_signal`) is owned while the bot is not deleted or archived and no reversal bars it, as a
/// REBALANCE one's without the composition check (its pair cannot change while it is working; `stranded` refuses it anyway).
/// A stop after the claim leaves the order, as 2.x's job would.
fn signal_claim_holds(c: &Connection, bot_id: i64) -> Result<bool, EngineError> {
    let bot = model::load_bot(c, bot_id)?;
    Ok(!matches!(bot.status, crate::enums::BotStatus::Deleted | crate::enums::BotStatus::Archived) && !super::reversal::barred(&bot))
}

/// A REBALANCE (LIQUIDATION, REDEPLOY) intent's claim: the bot is not deleted or archived, no reversal bars it, and its
/// composition is still the snapshot the intent recorded (`snapshot_for` its kind).
fn rebalance_claim_holds(c: &Connection, bot_id: i64) -> Result<bool, EngineError> {
    let bot = model::load_bot(c, bot_id)?;
    if matches!(bot.status, crate::enums::BotStatus::Deleted | crate::enums::BotStatus::Archived) || super::reversal::barred(&bot) { return Ok(false); }
    let Some(v) = bot.rust_placement() else { return Ok(false) };
    let kind = v.get("transaction_type").and_then(Value::as_str).and_then(TxKind::parse).unwrap_or(TxKind::Rebalance);
    Ok(v.get("composition") == Some(&snapshot_for(c, &bot, kind)?))
}

async fn send_to_venue<V: Venue>(venue: &V, intent: &Intent, clock: &dyn Clock) -> Sent {
    let handle=crate::venue::Handle::new(venue,intent.credential_version.clone());
    let Some(window) = intent.at.checked_add_signed(Duration::seconds(SEND_WINDOW_SECONDS)) else { return Sent::NotSent(format!("{:?}", super::schedule::time_range_error())); };
    let send_until = intent.send_by.map_or(window, |by| by.min(window));
    if clock.now() > send_until {
        return Sent::NotSent(format!("the order intent from {} is older than {SEND_WINDOW_SECONDS} s; not sent", intent.at.to_rfc3339()));
    }
    dispatch(&handle, &intent.plan, intent.cl_ord_id.clone(), send_until, skips_below_minimum(intent)).await
}

/// Why nothing is bought on this pair of a buy-only broker now: its own listing (`jobs::broker_listings`) can stop a pair, or
/// the row can carry another code, since `ticker` was read. Asked under the placement lock. Every other venue: as before.
pub(crate) fn stopped_pair(c: &Connection, exchange_type: &str, ticker: &model::Ticker, exchange_id: i64) -> Result<Option<String>, EngineError> {
    if !crate::venue::registry::buy_only(exchange_type) { return Ok(None); }
    let same = model::ticker_by_id(c, exchange_id, ticker.id)?.is_some_and(|t| t.available && t.trading_enabled && t.ticker == ticker.ticker);
    Ok((!same).then(|| format!("{} is not available on {}", ticker.base_symbol, ticker.exchange_name)))
}

/// Why a buy-only broker (`registry::Row::sells` false) is not sent this order: it takes a market buy of a stock for a USD
/// amount. The caller's own denomination decides (`OrderPlan::origin`): one share is refused, never bought for its price.
pub(crate) fn buy_only_refusal(exchange_type: &str, plan: &OrderPlan) -> Option<String> {
    if !crate::venue::registry::buy_only(exchange_type) { return None; }
    let refused = if plan.side == Side::Sell { "a sell" } else if plan.kind != TxKind::Regular { "a rebalance or redeploy order" }
        else if plan.limit { "a limit order" } else if plan.ticker.crypto || plan.ticker.quote_symbol != "USD" { "anything but a stock in USD" }
        else if !plan.quote_type || plan.origin != super::amount::Origin::QuoteBudget { "a number of shares" } else { return None };
    Some(format!("{}: this build only buys there, for a USD amount at the market; {refused} is not sent", plan.ticker.exchange_name))
}

/// The one order request of a plan, and what its answer means (PLAN-A9 O4 r0 §2.3 step 7, r2): 2.x's limit refusal, the
/// crossed price a crossing venue needs, the wire order and the venue's verdict. `send_until` is the order's deadline:
/// the adapter sends nothing after it (its pre-send read included, r1 §1), and Kraken carries it. On an intent it is
/// `at` + the send window, or the API request's earlier `send_by`. `skips_minimum`: a venue minimum refusal is
/// `BelowMinimum` (a skipped leg) instead of a rejection.
pub(crate) async fn dispatch<V: Venue + Attributed>(venue: &V, plan: &OrderPlan, cl_ord_id: String, send_until: DateTime<Utc>, skips_minimum: bool) -> Sent {
    let rules = venue.rules();
    if let Some(refusal) = buy_only_refusal(rules.exchange_type, plan) { return Sent::NotSent(refusal); }
    match plan.limit_refusal() {
        Ok(Some(refusal)) => return Sent::Rejected(vec![refusal]),
        Ok(None) => {}
        Err(e) => return Sent::NotSent(format!("{e}; not sent")),
    }
    // D-679: a crossing venue's market order goes out at its persisted crossed price, or not at all (never uncrossed).
    if rules.cross.is_some() && !plan.limit && plan.wire_price.is_none() {
        return Sent::NotSent("no crossed price prepared; not sent".into());
    }
    let order = match plan.to_order(cl_ord_id, send_until, rules) {
        Ok(o) => o,
        Err(e) => return Sent::NotSent(format!("{e}; not sent")),
    };
    match venue.placement_result(&order).await.value {
        Ok(txid) => Sent::Accepted(txid),
        Err(VenueError::Rejected(e) | VenueError::Unauthorized(e) | VenueError::Coded { errors: e, .. }) if rules.add_outcome_unknown(&e) => Sent::Ambiguous(crate::v2::to_sentence(&e)),
        Err(VenueError::Coded { code, errors }) if skips_minimum && below_minimum(rules.exchange_type, Some(&code), &errors) => Sent::BelowMinimum(errors),
        Err(VenueError::Rejected(e)) if skips_minimum && below_minimum(rules.exchange_type, None, &e) => Sent::BelowMinimum(e),
        Err(VenueError::Rejected(e) | VenueError::Unauthorized(e) | VenueError::Coded { errors: e, .. }) => Sent::Rejected(e),
        Err(VenueError::Ambiguous(m)) => Sent::Ambiguous(m),
        Err(VenueError::Transient(m)) => Sent::NotSent(m),
    }
}

pub fn record_accepted(c: &Connection, bot: &Bot, intent: &Intent, txid: &str) -> Result<i64, EngineError> {
    let tx = model::immediate(c)?;
    let id = record_accepted_in(&tx, bot, intent, txid, intent.at)?;
    tx.commit()?;
    Ok(id)
}
fn record_accepted_in(tx: &rusqlite::Transaction<'_>, bot: &Bot, intent: &Intent, txid: &str, now: DateTime<Utc>) -> Result<i64, EngineError> {
    if !still_pending(tx, bot.id, &intent.cl_ord_id)? { return Err(gone(bot.id)); }
    let id = write_accepted_order(tx, bot, &intent.plan, txid, intent.at, intent.run.as_ref())?;
    set_intent(tx, bot.id, None)?;
    settle(tx, bot.id, intent, Settlement::Accepted(id), now)?;
    Ok(id)
}

/// What the intent settles beside its row, in the transaction that removes it: a REBALANCE intent's pending phase (with its
/// sell's wash-sale claim, rebalance::settle), else a composition sale's claim (wash::settle_claim, the one owner).
fn settle(tx: &Connection, bot_id: i64, intent: &Intent, settlement: Settlement, now: DateTime<Utc>) -> Result<(), EngineError> {
    let reason = match &settlement { Settlement::Accepted(_) => Reason::Accepted, Settlement::NotPlaced(reason) => *reason, Settlement::Halt(_) => Reason::Ambiguous };
    match intent.plan.kind {
        TxKind::Regular => super::wash::settle_claim(tx, bot_id, super::wash::Holder::Composition(intent.wash_claim.as_ref()), reason, now),
        TxKind::Rebalance => super::rebalance::settle(tx, bot_id, &intent.plan, settlement, now),
        TxKind::Liquidation | TxKind::Redeploy => {
            let name = super::composition::name(intent.plan.kind).expect("composition kind");
            match settlement {
                // D-LIQUIDATION-ONE-LINE: no `_placed` line; the page's status row resolves into the order's own row.
                Settlement::Accepted(_) | Settlement::NotPlaced(Reason::Rejected { safe: true, .. } | Reason::PreTransmission) => {
                    model::merge_transient_compact(tx, bot_id, &[(&format!("{name}_pending"), Value::Null)])?;
                }
                Settlement::Halt(message) => { super::composition::halt(tx, bot_id, intent.plan.kind, &message, intent.plan.log_details(), now)?; }
                Settlement::NotPlaced(_) => { super::composition::halt(tx, bot_id, intent.plan.kind, "placement intent survived its worker", intent.plan.log_details(), now)?; }
            }
            let holder = match intent.plan.kind {
                TxKind::Liquidation => super::wash::Holder::Liquidation(intent.wash_claim.as_ref()),
                TxKind::Redeploy => super::wash::Holder::None,
                TxKind::Regular | TxKind::Rebalance => unreachable!(),
            };
            super::wash::settle_claim(tx, bot_id, holder, reason, now)
        }
    }
}

pub fn safe_rejection(errors: &[String]) -> bool {
    errors.iter().any(|m| PLACEMENT_SAFE_TRANSIENT_ERRORS.iter().any(|p| m.contains(p)))
}
pub fn record_rejected(c: &Connection, bot: &Bot, intent: &Intent, errors: &[String]) -> Result<bool, EngineError> {
    let tx = model::immediate(c)?;
    let recorded = record_rejected_in(&tx, bot, intent, errors, intent.at)?;
    tx.commit()?;
    Ok(recorded)
}
fn record_rejected_in(tx: &rusqlite::Transaction<'_>, bot: &Bot, intent: &Intent, errors: &[String], now: DateTime<Utc>) -> Result<bool, EngineError> {
    let fenced = model::check_credential_result(tx, &intent.credential_version)?;
    if !still_pending(tx, bot.id, &intent.cl_ord_id)? { return Err(gone(bot.id)); }
    let safe = safe_rejection(errors);
    // Bot::Rebalancer#handle_placement_failure: only placement_transient_error? proves a pre-trade rejection, which writes the
    // failed REBALANCE row and undoes the attempt; any other failure halts the swap as ambiguous, with no row.
    match intent.plan.kind {
      TxKind::Rebalance | TxKind::Liquidation | TxKind::Redeploy => {
        if safe { write_order_row(&fenced, bot, &intent.plan, RowKind::Failed { errors: errors.to_vec() }, intent.at)?; }
        match intent.plan.kind {
            TxKind::Rebalance => set_intent(tx, bot.id, None)?,
            TxKind::Liquidation | TxKind::Redeploy => { if safe { set_intent(tx, bot.id, None)?; } }
            TxKind::Regular => unreachable!(),
        }
        let settlement = if safe { Settlement::NotPlaced(Reason::Rejected { safe, unknown: false }) }
            else { Settlement::Halt(match intent.plan.kind {
                TxKind::Rebalance => format!("{} placement failed: {}", intent.plan.side.as_str(), crate::v2::to_sentence(errors)),
                TxKind::Liquidation | TxKind::Redeploy => format!("placement failed: {}", crate::v2::to_sentence(errors)),
                TxKind::Regular => unreachable!(),
            }) };
        settle(tx, bot.id, intent, settlement, now)?;
        return Ok(safe);
      }
      TxKind::Regular => {}
    }
    // 2.x restores a composition sale's claim unless Exchange#ambiguous_placement_error?; its
    // HTTP/acknowledgement half is already Sent::Ambiguous here (add_outcome_unknown), its text half is #transient_error?.
    let unknown = !safe && super::venue_rules::for_exchange(&model::exchange_type(tx, bot)?).is_some_and(|rules| rules.is_transient(errors));
    // Before the failed row, as 2.x rolls the claim back before create_failed_order!.
    settle(tx, bot.id, intent, Settlement::NotPlaced(Reason::Rejected { safe, unknown }), now)?;
    if !safe {
        let id = write_order_row(&fenced, bot, &intent.plan, RowKind::Failed { errors: errors.to_vec() }, intent.at)?;
        tx.execute("UPDATE transactions SET run_identity=?2 WHERE id=?1", params![id, intent.run.as_ref().map(|r| r.order_json().to_string())])?;
    }
    set_intent(tx, bot.id, None)?;
    Ok(!safe)
}

/// Nothing reached the venue (VenueError::Transient, or the send window refused the send).
pub fn drop_intent(c: &Connection, bot_id: i64) -> Result<(), EngineError> { set_intent(c, bot_id, None) }

#[derive(Debug)]
pub enum Recovery { NoIntent, Recorded(i64), NotPlaced, Pending }

/// Legacy intents cannot identify their producing run. Settling one must conservatively
/// retain 2.x's ambiguous-placement checkpoint wait; this does not grant dispatch ownership.
pub fn pending_requires_checkpoint(bot: &Bot) -> Result<bool, EngineError> {
    let Some(raw) = bot.rust_placement() else { return Ok(false) };
    // A REBALANCE order belongs to no DCA run (begin_rebalance).
    match raw.get("transaction_type").and_then(Value::as_str).and_then(TxKind::parse) {
        Some(TxKind::Rebalance | TxKind::Liquidation | TxKind::Redeploy) => return Ok(false),
        Some(TxKind::Regular) | None => {}
    }
    let Some(run) = raw.get("run_identity").filter(|v| !v.is_null()) else { return Ok(true) };
    let run = model::RunIdentity::from_json(run).ok_or_else(||EngineError::Data("unreadable intent run identity".into()))?;
    Ok(run == bot.run_identity()?)
}

/// Why this venue must not be asked about an intent: it would ask another host (an Alpaca key's mode changed) or another
/// account (the key id changed). Either would truthfully answer not-found, and past the absence margin that would clear an
/// order that exists. An intent from before the mode was recorded was sent paper (that build sent every Alpaca order to
/// the paper host); one without a fingerprint or a host is compared on what it has. A venue that states no identity (no
/// key: 2.x's unsaved fallback) is not compared.
fn identity_mismatch(intent: &Value, now: Option<Value>) -> Option<&'static str> {
    let now = now?;
    let mode = |v: &Value| v["alpaca_live"].as_bool().unwrap_or(false);
    if mode(intent) != mode(&now) { return Some(if mode(intent) { "in Alpaca live mode and the key is now paper" } else { "in Alpaca paper mode and the key is now live" }); }
    if let (Some(sent), Some(host)) = (intent["host"].as_str(), now["host"].as_str()) {
        if sent != host { return Some("to another host than the venue is now reached at"); }
    }
    match intent["key_fingerprint"].as_str() {
        Some(sent) if Some(sent) != now["key_fingerprint"].as_str() => Some("under another API key id than the key now holds"),
        _ => None,
    }
}

/// One line per unresolved order per process: recovery runs every tick.
pub(crate) fn log_once(cl_ord_id: &str, line: &str) {
    static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> = std::sync::OnceLock::new();
    if SEEN.get_or_init(Default::default).lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(cl_ord_id.to_string()) { super::log(line); }
}

pub async fn recover<V: Venue>(c: &Connection, venue: &V, bot: &Bot, clock: &dyn Clock) -> Result<Recovery, EngineError> {
    recover_since(c, venue, bot, clock, DateTime::<Utc>::MIN_UTC).await
}

/// `recover` by a process that started at `process_start`.
pub async fn recover_since<V: Venue>(c: &Connection, venue: &V, bot: &Bot, clock: &dyn Clock, process_start: DateTime<Utc>) -> Result<Recovery, EngineError> {
    let Some(raw) = bot.rust_placement() else { return Ok(Recovery::NoIntent) };
    let handle=crate::venue::Handle::for_bot(venue,c,bot)?;
    let venue=&handle;
    let intent = Intent::from_json(c, bot, &raw,venue.producer())?;
    // D-KUCOIN-HF-RETENTION: a KuCoin intent is asked on its own family's route (Venue::recovery_with), so no preparation
    // and no comparison with the account's mode now; its host and key must still be this venue's.
    if let Some(why) = identity_mismatch(&raw, venue.placement_identity()) {
        log_once(&intent.cl_ord_id, &format!("[engine] bot {}: its unresolved order was sent {why}; it is not looked up anywhere else; settle it with `deltabadger resolve-placement`", bot.id));
        return Ok(Recovery::Pending);
    }
    let rules = venue.rules();
    // Kraken drops an order after the deadline it was sent with, so absence is provable from deadline + 60 s whatever the
    // process start. A venue without one (VenueRules::absence_margin_secs): the lookup must start a full margin after the
    // intent AND after this process started, because a process suspended (or killed and restarted) after its send cannot
    // vouch for when that send left.
    let absent_from = if rules.deadline_sent { intent.deadline.checked_add_signed(Duration::seconds(ABSENCE_AFTER_SECONDS)).ok_or_else(super::schedule::time_range_error)? }
                      else { intent.at.max(process_start).checked_add_signed(Duration::try_seconds(rules.absence_margin_secs).ok_or_else(super::schedule::time_range_error)?).ok_or_else(super::schedule::time_range_error)? };
    let started = clock.now(); // only a scan that starts after the cutoff can prove absence
    match venue.recovery_result(&raw, &intent.cl_ord_id, &intent.symbol, intent.at.checked_sub_signed(Duration::hours(1)).ok_or_else(super::schedule::time_range_error)?).await.value {
        // Another order is no answer about this one: incomplete, so the intent stays.
        Ok(Some(state)) if another_order(&state, &intent, &raw).is_some() => {
            log_once(&intent.cl_ord_id, &format!("[engine] bot {}: the venue answered for its unresolved {} order with an order {}; it stays unresolved", bot.id, intent.plan.side.as_str(), another_order(&state, &intent, &raw).unwrap_or_default()));
            Ok(Recovery::Pending)
        }
        Ok(Some(state)) => {
            let now = clock.now();
            // D-KUCOIN-ZERO-FILL-FUNDS: an old zero-fill answer is Closed; a young one leaves the row waiting for its polls.
            let state = state.settled(now);
            let tx = model::immediate(c)?;
            let fenced=model::check_credential_result(&tx, &intent.credential_version)?;
            if !still_pending(&tx, bot.id, &intent.cl_ord_id)? { return Ok(Recovery::NoIntent); }
            answer_overtaken(&tx, bot.id, now)?;
            let id = record_found(&tx, &fenced, bot, &intent, &state, now)?;
            tx.commit()?;
            Ok(Recovery::Recorded(id))
        }
        Ok(None) if rules.absence_provable && started >= absent_from => {
            let tx = model::immediate(c)?;
            let fenced=model::check_credential_result(&tx, &intent.credential_version)?;
            if !still_pending(&tx, bot.id, &intent.cl_ord_id)? { return Ok(Recovery::NoIntent); }
            answer_overtaken(&tx, bot.id, started)?;
            set_intent(&tx, bot.id, None)?;
            // Absence proven: the claim stays, as a 2.x worker crash leaves it.
            settle(&tx, bot.id, &intent, Settlement::NotPlaced(Reason::Absent), started)?;
            defer_recovered(&fenced, &intent, started)?;
            model::log_activity(&tx, bot.id, "placement_ambiguous", Level::Warning,
                json!({ "error": format!("the order never reached {}", rules.name), "resolution": "not_placed", "source": "rust", "cl_ord_id": intent.cl_ord_id }), started)?;
            tx.commit()?;
            Ok(Recovery::NotPlaced)
        }
        Ok(None) | Err(_) => Ok(Recovery::Pending),
    }
}

/// A found order (by recovery, or named by the owner) becomes its row, with its fill, in the write that removes its intent.
fn record_found(tx: &rusqlite::Transaction<'_>, fenced: &model::FencedTransaction<'_>, bot: &Bot, intent: &Intent, state: &OrderState, now: DateTime<Utc>) -> Result<i64, EngineError> {
    let id = write_accepted_order(tx, bot, &intent.plan, &state.txid, intent.at, intent.run.as_ref())?;
    // The intent goes before the fill is applied: the amount cap counts an unresolved intent as spent, and this one is
    // now its row, which polling's stop trigger must not count twice.
    set_intent(tx, bot.id, None)?;
    settle(tx, bot.id, intent, Settlement::Accepted(id), now)?;
    // As FetchAndUpdateOrderJob would, after placement; its amount-limit stop lands with the fill (the tick ends here).
    // The base cap's too: a recovered sell fill that uses it up stops the bot (amount_sold) and owes its mail.
    if let Some(cap) = polling::apply_in(fenced, bot.id, id, state, true, now)? {
        super::amount_limit::owe_mail(tx, bot.id, cap, now)?;
        super::tick::stop_for_amount_limit(tx, bot.id, cap, now)?;
    }
    // A REBALANCE order belongs to no DCA run, and a signal bot has no schedule: neither is deferred.
    defer_recovered(fenced, intent, now)?;
    Ok(id)
}

/// PLAN-okx A2: an unresolved intent is never cleared while its venue may still accept the order. OKX accepts until the
/// order's `expTime` (at most the intent's deadline), so a clear waits for the deadline + 60 s. Every path that clears an
/// intent without a venue answer calls this (the operator's, and the liquidation and redeploy pages').
pub fn venue_may_still_accept(c: &Connection, bot: &Bot, intent: &Intent, now: DateTime<Utc>) -> Result<(), EngineError> {
    let until = intent.deadline + Duration::seconds(60);
    if now < until && model::exchange_type(c, bot)? == crate::venue::okx::OKX {
        return Err(EngineError::Data(format!("OKX may still accept this order until {}; try again after", until.to_rfc3339())));
    }
    Ok(())
}

/// What the owner (on the bot's page) or the operator (`deltabadger resolve-placement`) says became of an unresolved order,
/// bound to the order they were shown: its client order id and the account it was placed on.
#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    pub cl_ord_id: String, pub account_id: Option<i64>,
    /// The exchange's id of the order; None: it was not placed.
    pub order_id: Option<String>,
}

/// What became of an `Answer`. Only the first two change anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    Placed(i64), NotPlaced,
    /// The named order could not be read: no such id, or the exchange could not be asked or did not answer.
    Unread,
    /// "Not placed" could not be checked with the exchange first, so it settled nothing.
    Unreached,
    /// The operator's "not placed" went through although the exchange could not be checked.
    NotPlacedUnchecked,
    /// The order is not this one: another reference, pair, side or size, or it is recorded already.
    Mismatch,
    /// The bot's unresolved order is no longer the one the answer is about.
    Gone,
    /// The order may still be on its way, or recovery has not had its turn.
    TooEarly,
}

/// When unresolved order `raw` may be answered for: after the venue's absence margin (longer than any send, its deadline and
/// OKX's `expTime` + 60 s included), and a minute more, in which recovery's own lookup comes first.
fn answerable_from(c: &Connection, bot: &Bot, raw: &Value) -> Result<DateTime<Utc>, EngineError> {
    let unreadable = || EngineError::Data("rust_placement.at is unreadable".into());
    let at = crate::codec::optional_time(raw.get("at")).map_err(|_| unreadable())?.ok_or_else(unreadable)?;
    let margin = super::venue_rules::for_exchange(&model::exchange_type(c, bot)?).map_or(1200, |rules| rules.absence_margin_secs);
    at.checked_add_signed(Duration::seconds(margin.max(DEADLINE_SECONDS + ABSENCE_AFTER_SECONDS) + 60)).ok_or_else(super::schedule::time_range_error)
}

/// When the owner is first asked about `bot`'s unresolved order, and its client order id. None: never (`asked`).
pub fn asked_from(c: &Connection, bot: &Bot) -> Result<Option<(String, DateTime<Utc>)>, EngineError> {
    let Some(raw) = bot.rust_placement() else { return Ok(None) };
    let Some(cl_ord_id) = raw["cl_ord_id"].as_str() else { return Ok(None) };
    if intent_kind(&raw) != Some(TxKind::Regular) || !matches!(crate::codec::optional_time(raw.get("at")), Ok(Some(_))) { return Ok(None); }
    Ok(Some((cl_ord_id.into(), answerable_from(c, bot, &raw)?)))
}

/// `bot`'s unresolved order `raw` when the owner is asked about it: a REGULAR one (a rebalance, a liquidation and a redeploy
/// have their own resume) with a readable time, old enough to answer for. True: their answer waits for the engine.
pub fn asked(c: &Connection, bot: &Bot, now: DateTime<Utc>) -> Result<Option<(Answer, bool)>, EngineError> {
    let (Some(raw), Some((cl_ord_id, from))) = (bot.rust_placement(), asked_from(c, bot)?) else { return Ok(None) };
    if now < from { return Ok(None); }
    Ok(Some((Answer { cl_ord_id, account_id: placed_account(c, bot, &raw)?, order_id: None }, raw["answer"].is_object())))
}

/// Files `a` inside the intent it is about, for the engine to carry out between sends (run::run_answers): it leaves with the
/// order. False: that order is not asked about (any more). An answer already waiting stays as it is.
pub fn queue_answer(tx: &rusqlite::Transaction<'_>, bot_id: i64, a: &Answer, now: DateTime<Utc>) -> Result<bool, EngineError> {
    let bot = model::load_bot(tx, bot_id)?;
    match asked(tx, &bot, now)? {
        Some((shown, waiting)) if shown.cl_ord_id == a.cl_ord_id && shown.account_id == a.account_id => {
            if !waiting {
                tx.execute("UPDATE bots SET transient_data = json_set(transient_data, '$.rust_placement.answer', json(?1)) WHERE id = ?2",
                           params![json!({ "account_id": a.account_id, "order_id": a.order_id }).to_string(), bot_id])?;
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// The answer waiting with `bot`'s unresolved order. Only what `queue_answer` writes is one: "not placed" is its explicit
/// null, and a missing or malformed field says nothing.
pub fn queued_answer(bot: &Bot) -> Option<Answer> {
    let raw = bot.rust_placement()?;
    let a = raw.get("answer").filter(|a| a.is_object())?;
    let account_id = match a.get("account_id")? { Value::Null => None, v => Some(v.as_i64()?) };
    let order_id = match a.get("order_id")? { Value::Null => None, v => Some(v.as_str()?.to_string()) };
    Some(Answer { cl_ord_id: raw["cl_ord_id"].as_str()?.into(), account_id, order_id })
}

/// Takes a stored answer off its order, which stays unresolved.
pub fn forget_answer(c: &Connection, bot_id: i64) -> Result<(), EngineError> {
    model::locked(c, |c| Ok(c.execute("UPDATE bots SET transient_data = json_remove(transient_data, '$.rust_placement.answer') WHERE id = ?1", [bot_id]).map(|_| ())?))
}

/// An answer that settled nothing leaves its order, which stays unresolved, and says why (`event`).
pub fn drop_answer(c: &Connection, bot_id: i64, a: &Answer, event: &str, now: DateTime<Utc>) -> Result<(), EngineError> {
    model::locked(c, |c| {
        if still_pending(c, bot_id, &a.cl_ord_id)? {
            c.execute("UPDATE bots SET transient_data = json_remove(transient_data, '$.rust_placement.answer') WHERE id = ?1", [bot_id])?;
        }
        let bot = model::load_bot(c, bot_id)?;
        model::log_activity(c, bot_id, event, Level::Warning, json!({ "cl_ord_id": a.cl_ord_id, "order_id": a.order_id, "venue": venue_name(c, &bot)? }), now)
    })
}

/// The order settled by itself while the owner's answer waited: the answer does nothing, and that is said.
fn answer_overtaken(tx: &Connection, bot_id: i64, now: DateTime<Utc>) -> Result<(), EngineError> {
    match queued_answer(&model::load_bot(tx, bot_id)?) {
        Some(a) => model::log_activity(tx, bot_id, "order_answer_stale", Level::Info, json!({ "cl_ord_id": a.cl_ord_id }), now),
        None => Ok(()),
    }
}

fn venue_name(c: &Connection, bot: &Bot) -> Result<String, EngineError> {
    Ok(super::venue_rules::for_exchange(&model::exchange_type(c, bot)?).map(|r| r.name.to_string()).unwrap_or_default())
}

/// The bot and its unresolved order when `a` is about it and may be carried out now.
fn answered(c: &Connection, bot_id: i64, a: &Answer, now: DateTime<Utc>) -> Result<Result<(Bot, Value), Settled>, EngineError> {
    let bot = model::load_bot(c, bot_id)?;
    let Some(raw) = bot.rust_placement().filter(|v| v["cl_ord_id"] == a.cl_ord_id.as_str()) else { return Ok(Err(Settled::Gone)) };
    if placed_account(c, &bot, &raw)? != a.account_id { return Ok(Err(Settled::Gone)); }
    if now < answerable_from(c, &bot, &raw)? { return Ok(Err(Settled::TooEarly)); }
    Ok(Ok((bot, raw)))
}

/// `typed` as rows of `exchange_type` keep an order id on pair `symbol` (Hyperliquid: on `base`); None when it cannot be
/// one there. It goes into a request path, so only an id's own characters pass, and an id with a dash too many is refused
/// where the adapter sends one part of it: the rest would stay in the row and name no order.
fn typed_order_id(exchange_type: &str, symbol: &str, base: &str, typed: &str) -> Option<String> {
    use crate::venue::{binance::{BINANCE, BINANCE_US}, bingx::BINGX, bitget::BITGET, bitrue::BITRUE, bitvavo::BITVAVO, hyperliquid::HYPERLIQUID, mexc::MEXC, okx::OKX};
    let prefix = match exchange_type {
        BINANCE | BINANCE_US | MEXC | BITGET | BITVAVO | BINGX | BITRUE | OKX => format!("{symbol}-"),
        HYPERLIQUID => format!("{base}-"),
        _ => String::new(),
    };
    let one_part = !prefix.is_empty() && exchange_type != BITVAVO;
    let id = typed.trim();
    let id = id.strip_prefix(prefix.as_str()).unwrap_or(id);
    if !(1..=64).contains(&id.len()) || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') || (one_part && id.contains('-')) { return None; }
    // "12x" and "012" would be read as order 12 by the adapters that send a number, and recorded under another name.
    let digits = id.bytes().all(|b| b.is_ascii_digit());
    if (digits && id.starts_with('0')) || (!digits && matches!(exchange_type, BINANCE | BINANCE_US | HYPERLIQUID | OKX)) { return None; }
    // The exchanges that name orders by UUID write it in lower case.
    let id = if id.contains('-') { uuid::Uuid::parse_str(id).map_or_else(|_| id.to_string(), |u| u.to_string()) } else { id.to_string() };
    Some(format!("{prefix}{id}"))
}

/// Two spellings of one client order id: Hyperliquid's `0x` and OKX's form without dashes are the UUID's own digits.
fn same_reference(a: &str, b: &str) -> bool {
    let digits = |s: &str| s.trim_start_matches("0x").replace('-', "").to_lowercase();
    digits(a) == digits(b)
}

/// Whether `state` names the pair `intent` was sent for. Alpaca names a crypto pair with or without its slash.
fn same_pair(c: &Connection, state: &OrderState, intent: &Intent, exchange_id: i64, rules: &super::venue_rules::VenueRules) -> Result<bool, EngineError> {
    if rules.exchange_type == super::venue_rules::ALPACA.exchange_type {
        return Ok(model::alpaca_order_ticker(c, exchange_id, state.pair.as_deref(), state.asset_class.as_deref())?.is_some_and(|t| t.id == intent.plan.ticker.id));
    }
    Ok(state.pair.as_deref().is_some_and(|p| p.eq_ignore_ascii_case(&intent.symbol)))
}

/// An order of the other side, or (D-KUCOIN-HF-ORDERS, an HF or UTA intent) of the other type, is not `intent`'s, whatever
/// reference it carries.
fn another_order(state: &OrderState, intent: &Intent, raw: &Value) -> Option<&'static str> {
    if state.sell != (intent.plan.side == Side::Sell) { return Some("of the other side"); }
    (state.limit != intent.plan.limit && crate::venue::kucoin::routed_mode(&raw["kucoin_account_mode"])).then_some("of another type")
}

/// Whether `state` is the size `intent` sent in the unit it went out in.
/// Where the exchange no longer states the ordered size, what was executed must fit in it.
fn matches_sent(state: &OrderState, intent: &Intent, rules: &super::venue_rules::VenueRules) -> bool {
    let Ok(order) = intent.plan.to_order(intent.cl_ord_id.clone(), intent.deadline, rules) else { return false };
    let Ok(sent) = BigDec::parse(&order.volume) else { return false };
    let (stated, executed) = if order.quote_volume {
        // Bybit names a market buy's quote amount `qty`, as every other size.
        (if rules.exchange_type == crate::venue::bybit::BYBIT { &state.amount } else { &state.quote_amount }, state.quote_amount_exec.as_ref())
    } else { (&state.amount, Some(&state.amount_exec)) };
    match stated.as_ref().filter(|s| s.is_positive()) { Some(stated) => *stated == sent, None => executed.is_some_and(|e| *e <= sent) }
}

/// What the exchange says of our own reference.
enum Known { Order(Box<OrderState>), Absent, Unanswered }

/// Recovery's lookup of `intent` by our client order id. It is asked whatever key the bot holds now: an order carrying our
/// reference is ours, and an exchange that finds none decides nothing by itself.
async fn by_reference<V: Venue>(venue: &crate::venue::Handle<V>, raw: &Value, intent: &Intent) -> Result<Known, EngineError> {
    let since = intent.at.checked_sub_signed(Duration::hours(1)).ok_or_else(super::schedule::time_range_error)?;
    Ok(match venue.recovery_result(raw, &intent.cl_ord_id, &intent.symbol, since).await.value {
        Ok(Some(state)) if another_order(&state, intent, raw).is_none() => Known::Order(Box::new(state)),
        Ok(None) => Known::Absent,
        Err(VenueError::Ambiguous(m)) if crate::venue::found_none(&m) => Known::Absent,
        Ok(Some(_)) | Err(_) => Known::Unanswered,
    })
}

/// Asks the venue for order `id` and accepts it only when it is the one `intent` sent: the exchange's own id is the one
/// asked for, it carries our client order id (or, where the answer names none, the venue finds that very order by it), and
/// its pair, side and size are what went out.
async fn read_named<V: Venue>(c: &Connection, bot: &Bot, venue: &crate::venue::Handle<V>, raw: &Value, intent: &Intent, id: String) -> Result<Result<OrderState, Settled>, EngineError> {
    let order = crate::venue::OrderRef { external_id: id, record: crate::venue::kucoin::record_of(raw) };
    let state = match venue.named_order(raw, &order).await {
        Ok(Some(state)) => state,
        Err(VenueError::Rejected(m)) if m.iter().any(|m| m.starts_with(crate::venue::okx::NOT_OURS)) => return Ok(Err(Settled::Mismatch)),
        Ok(None) | Err(_) => return Ok(Err(Settled::Unread)),
    };
    // Our rows put the pair before the id on some exchanges (typed_order_id); the rest is the exchange's own.
    let own = state.own_id.as_deref().and_then(|own| typed_order_id(venue.rules().exchange_type, &intent.symbol, &intent.plan.ticker.base_code, own));
    if own.as_deref() != Some(order.external_id.as_str()) {
        return Ok(Err(Settled::Unread));
    }
    let ours = match &state.client_id {
        Some(theirs) => same_reference(theirs, &intent.cl_ord_id),
        None => match by_reference(venue, raw, intent).await? {
            Known::Order(found) => found.txid == state.txid,
            Known::Absent => false,
            Known::Unanswered => return Ok(Err(Settled::Unread)),
        },
    };
    let same = ours && another_order(&state, intent, raw).is_none() && matches_sent(&state, intent, venue.rules()) && same_pair(c, &state, intent, bot.exchange_id, venue.rules())?;
    Ok(if same { Ok(state) } else { Err(Settled::Mismatch) })
}

/// Carries out `a`: the one path of the bot page's answer and of `deltabadger resolve-placement` (`operator`). Nothing is
/// ever sent but reads. "Not placed" asks the exchange for our reference first: an order it has is recorded, whatever was
/// answered, and an exchange that cannot be asked settles nothing, except for the operator. The order the answer is about is
/// checked before the read and again under the write lock, so an answer settles its own order once, and no other.
pub async fn settle_answered<V: Venue>(c: &Connection, bot_id: i64, a: &Answer, venue: impl FnOnce(&Bot) -> Result<V, EngineError>, operator: bool, clock: &dyn Clock) -> Result<Settled, EngineError> {
    let (bot, raw) = match answered(c, bot_id, a, clock.now())? { Ok(found) => found, Err(why) => return Ok(why) };
    let mut intent = Intent::from_json(c, &bot, &raw, None)?;
    let named = match &a.order_id {
        None => None,
        Some(typed) => match typed_order_id(&model::exchange_type(c, &bot)?, &intent.symbol, &intent.plan.ticker.base_code, typed) { Some(id) => Some(id), None => return Ok(Settled::Unread) },
    };
    let mut unchecked = false;
    let found = match (venue(&bot).and_then(|v| crate::venue::Handle::for_bot(v, c, &bot)), named) {
        (Err(err @ (EngineError::Lease(_) | EngineError::Store(_))), _) | (Err(err), Some(_)) => return Err(err),
        (Err(err), None) => {
            super::log(&format!("[engine] bot {bot_id}: its exchange could not be asked about its unresolved order: {err:?}"));
            unchecked = true;
            None
        }
        (Ok(venue), named) => {
            intent.credential_version = venue.producer();
            match named {
                Some(id) => match read_named(c, &bot, &venue, &raw, &intent, id).await? { Ok(state) => Some(state), Err(why) => return Ok(why) },
                None => match by_reference(&venue, &raw, &intent).await? {
                    Known::Order(state) => Some(*state),
                    Known::Absent => None,
                    Known::Unanswered => { unchecked = true; None }
                },
            }
        }
    };
    if unchecked && !operator { return Ok(Settled::Unreached); }
    let found = found.map(|state| (state, intent.credential_version));
    let now = clock.now();
    let tx = model::immediate(c)?;
    let (bot, raw) = match answered(&tx, bot_id, a, now)? { Ok(found) => found, Err(why) => return Ok(why) };
    let (settled, event) = match found {
        Some((state, version)) => {
            let fenced = model::check_credential_result(&tx, &version)?;
            let intent = Intent::from_json(&tx, &bot, &raw, version)?;
            // #710: where the account the intent was placed on keeps its venue ids.
            let scope = match a.account_id { Some(account) => crate::identity::order_scope_on(&tx, bot_id, account)?, None => crate::identity::order_scope(&tx, bot_id)? };
            if crate::venue_ids::order_by_id(&tx, &scope, &state.txid)?.is_some() { return Ok(Settled::Mismatch); }
            (Settled::Placed(record_found(&tx, &fenced, &bot, &intent, &state.settled(now), now)?), "order_confirmed_placed")
        }
        None => {
            let intent = Intent::from_json(&tx, &bot, &raw, None)?;
            set_intent(&tx, bot_id, None)?;
            settle(&tx, bot_id, &intent, Settlement::NotPlaced(Reason::Absent), now)?;
            match intent.plan.kind {
                TxKind::Regular if intent.signal() => super::signal::clear_marker(&tx, bot_id, &intent.cl_ord_id)?,
                TxKind::Regular => { if intent.run.is_none() || intent_owned(&tx, &intent)? { defer_to_next_checkpoint(&tx, &bot, now)?; } }
                TxKind::Rebalance | TxKind::Liquidation | TxKind::Redeploy => {}
            }
            (if unchecked { Settled::NotPlacedUnchecked } else { Settled::NotPlaced }, "order_confirmed_not_placed")
        }
    };
    model::log_activity(&tx, bot_id, event, Level::Info, json!({ "cl_ord_id": a.cl_ord_id, "order_id": a.order_id, "venue": venue_name(&tx, &bot)? }), now)?;
    tx.commit()?;
    Ok(settled)
}

/// The rows and settings an order was sized from. Read again under the intent's write lock.
pub fn composition_snapshot(c: &Connection, bot: &Bot) -> Result<Value, EngineError> {
    let members: String = c.query_row("SELECT json_group_array(json_array(asset_id,ticker_id,target_allocation,in_index)) FROM (SELECT asset_id,ticker_id,target_allocation,in_index FROM bot_index_assets WHERE bot_id=?1 ORDER BY id)", [bot.id], |r| r.get(0))?;
    let members: Value = serde_json::from_str(&members).map_err(|_| EngineError::Data("unreadable composition".into()))?;
    let mut snapshot = json!({"type":bot.bot_type,"exchange":bot.exchange_id,"settings":bot.settings,"members":members});
    // PLAN index-as-ingredient §3.3: a bot stored with `index_groups` also fences its group rows; no other bot's changes.
    if bot.stored_groups() {
        // Read as f64 and written by serde_json: SQLite's json_array would round 0.5000000000000001 to 0.5.
        let mut s = c.prepare("SELECT index_external_id,asset_id,ticker_id,composed,weight FROM rust_bot_group_members WHERE bot_id=?1 ORDER BY index_external_id,asset_id")?;
        let rows = s.query_map([bot.id], |r| Ok(json!([r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, f64>(4)?])))?
            .collect::<Result<Vec<Value>, _>>()?;
        snapshot["groups"] = Value::Array(rows);
        // Codex 2b r1: and the revision of the refresh that wrote them, so rows from another refresh (even equal ones) refuse.
        let rev: Option<String> = c.query_row(&format!("SELECT json_extract(transient_data, '$.{}.rev') FROM bots WHERE id = ?1", super::composition::COMPOSED_OF_KEY),
                                              [bot.id], |r| r.get(0))?;
        snapshot["rev"] = json!(rev);
    }
    Ok(snapshot)
}

/// What a manual liquidation's intent fences of the composition: a sale is sized from the held quantity and the live free
/// balance, never from member weights, so a grouped bot's group rows and refresh revision (another pass's refresh, or its
/// refusal's `forget`) do not hold it. The rest of the snapshot (type, venue, settings, flat members) stays fenced.
pub(crate) fn liquidation_fence(snapshot: &Value) -> Value {
    let mut v = snapshot.clone();
    if let Some(o) = v.as_object_mut() { o.remove("groups"); o.remove("rev"); }
    v
}

/// The composition snapshot an intent of `kind` records and is fenced by.
fn snapshot_for(c: &Connection, bot: &Bot, kind: TxKind) -> Result<Value, EngineError> {
    let snapshot = composition_snapshot(c, bot)?;
    Ok(if kind == TxKind::Liquidation { liquidation_fence(&snapshot) } else { snapshot })
}

fn defer_recovered(c: &model::FencedTransaction<'_>, intent: &Intent, now: DateTime<Utc>) -> Result<(), EngineError> {
    match intent.plan.kind {
        TxKind::Regular => {
            if intent.signal() { super::signal::clear_marker(c, intent.bot_id, &intent.cl_ord_id)?; }
            else if intent.run.is_none() || intent_owned(c, intent)? { defer_failure(c, &model::load_bot(c, intent.bot_id)?, now)?; }
        }
        TxKind::Rebalance | TxKind::Liquidation | TxKind::Redeploy => {}
    }
    Ok(())
}

/// A still-unanswered composition order becomes clearable after the venue's absence margin.
/// The comparison and state transition share a write lock; a recovered or cleared intent wins exclusively.
pub fn halt_unknown(c: &Connection, bot_id: i64, kind: TxKind, rules: &super::venue_rules::VenueRules, now: DateTime<Utc>) -> Result<bool, EngineError> {
    match kind {
        TxKind::Regular => return Ok(false),
        TxKind::Rebalance | TxKind::Liquidation | TxKind::Redeploy => {}
    }
    model::locked(c, |c| {
        let bot = model::load_bot(c, bot_id)?;
        let Some(raw) = bot.rust_placement() else { return Ok(false) };
        if raw["transaction_type"].as_str() != Some(kind.as_str()) { return Ok(false); }
        let at = crate::codec::optional_time(raw.get("at")).map_err(|_| EngineError::Data("rust_placement.at is unreadable".into()))?;
        let margin = Duration::seconds(rules.absence_margin_secs.max(DEADLINE_SECONDS + ABSENCE_AFTER_SECONDS));
        if at.is_none_or(|at| now < at + margin) { return Ok(false); }
        let reason = format!("{} placement outcome unknown: the venue has not answered for order {}", raw["side"].as_str().unwrap_or("buy"), raw["cl_ord_id"].as_str().unwrap_or_default());
        match kind {
            TxKind::Regular => Ok(false),
            TxKind::Rebalance => {
                if super::rebalance::pending(&bot.transient)?.is_some_and(|p| p.phase == super::rebalance::PHASE_AMBIGUOUS) { return Ok(false); }
                super::rebalance::halt(c, bot_id, &reason, now)?;
                Ok(true)
            }
            TxKind::Liquidation | TxKind::Redeploy => super::composition::halt(c, bot_id, kind, &reason, json!({}), now),
        }
    })
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;
    use crate::engine::{amount::Origin, venue_rules::TEST_BROKER};
    use crate::v2::BigDec;
    use crate::venue::{alpaca::{AlpacaVenue, Urls}, http::ScriptedTransport, Handle};

    /// The last check before a request, whoever built the plan: a buy-only broker is asked nothing it does not take. One
    /// share stays one share although its plan carries a quote volume (sizing marks every buy a quote budget).
    #[tokio::test(flavor = "current_thread")]
    async fn a_buy_only_broker_is_sent_market_buys_for_usd_and_nothing_else() {
        let n = |s: &str| BigDec::parse(s).unwrap();
        let ticker = model::Ticker { id: 1, ticker: "AAPL".into(), base_code: "AAPL".into(), quote_code: "USD".into(), base_symbol: "AAPL".into(), quote_symbol: "USD".into(),
            exchange_name: "Test Broker".into(), base_asset_id: 1, quote_asset_id: 2, base_decimals: 9, quote_decimals: 2, price_decimals: 2, minimum_base_size: n("0.000000001"),
            minimum_quote_size: n("1"), trading_enabled: true, available: true, crypto: false };
        let buy = OrderPlan { ticker: ticker.clone(), side: Side::Buy, limit: false, price: n("200"), amount: n("0.25"), quote_amount: n("50"), quote_type: true, volume: n("50"),
            kind: TxKind::Regular, origin: Origin::QuoteBudget, wire_price: None };
        let with = |f: &dyn Fn(&mut OrderPlan)| { let mut p = buy.clone(); f(&mut p); p };
        let refused = [
            with(&|p| p.side = Side::Sell), with(&|p| p.limit = true), with(&|p| { p.quote_type = false; p.volume = n("0.25") }), with(&|p| p.origin = Origin::Base),
            with(&|p| p.kind = TxKind::Rebalance), with(&|p| p.kind = TxKind::Redeploy), with(&|p| p.ticker.crypto = true), with(&|p| p.ticker.quote_symbol = "EUR".into()),
        ];
        for (rules, plans, sends) in [(&TEST_BROKER, &refused[..], 0), (&TEST_BROKER, std::slice::from_ref(&buy), 1), (&crate::engine::venue_rules::ALPACA, &refused[..1], 1)] {
            for plan in plans {
                let t = ScriptedTransport::from_script(&json!({ "POST /v2/orders": [{ "status": 200, "body": { "id": "OTX-1", "status": "accepted" } }] }));
                let venue = AlpacaVenue::new(t.clone(), Urls::for_passphrase(Some("paper"))).with_rules(rules);
                let sent = dispatch(&Handle::new(&venue, None), plan, "id".into(), Utc::now() + Duration::seconds(30), false).await;
                assert_eq!((t.requests().len(), matches!(sent, Sent::NotSent(_))), (sends, sends == 0), "{plan:?}: {sent:?}");
            }
        }
    }

    /// A typed id becomes the name the bot's rows keep on that venue, and can never leave its place in a request path.
    #[test]
    fn a_typed_order_id_is_named_as_the_venues_rows_are() {
        for (venue, typed, stored) in [
            ("Exchanges::Kraken", " OABC12-DEFGH-IJKLMN ", Some("OABC12-DEFGH-IJKLMN")), ("Exchanges::Alpaca", "9B1D2C3E-0000-4000-8000-00000000000A", Some("9b1d2c3e-0000-4000-8000-00000000000a")),
            ("Exchanges::Binance", "28457", Some("BTC-USDT-28457")), ("Exchanges::Binance", "BTC-USDT-28457", Some("BTC-USDT-28457")), ("Exchanges::Mexc", "C02__4419", Some("BTC-USDT-C02__4419")),
            ("Exchanges::Hyperliquid", "91490942", Some("BTC-91490942")), ("Exchanges::Bitvavo", "1be6d0df-d5dc-4b53-a250-3376f3b393e6", Some("BTC-USDT-1be6d0df-d5dc-4b53-a250-3376f3b393e6")),
            ("Exchanges::Binance", "28457x", None), ("Exchanges::Okx", "028457", None), ("Exchanges::Coinbase", "../accounts", None), ("Exchanges::Coinbase", "a?b", None), ("Exchanges::Coinbase", "", None),
        ] { assert_eq!(typed_order_id(venue, "BTC-USDT", "BTC", typed).as_deref(), stored, "{venue} {typed}"); }
        // These send one part of the row's id: a part more would be dropped on the way and kept in the row.
        for venue in ["Binance", "BinanceUs", "Mexc", "Bitrue", "Bingx", "Bitget", "Okx", "Hyperliquid"] {
            let venue = format!("Exchanges::{venue}");
            assert!(typed_order_id(&venue, "BTC-USDT", "BTC", "28457").is_some(), "{venue}");
            for typed in ["28457-9", "9-28457", "28457-", "-28457", "BTC-USDT-28457-9"] { assert_eq!(typed_order_id(&venue, "BTC-USDT", "BTC", typed), None, "{venue} {typed}"); }
        }
    }

    #[test]
    fn one_reference_in_every_spelling_the_venues_repeat_it_in() {
        let ours = "9b1d2c3e-0000-4000-8000-00000000000a";
        for theirs in [ours, "0x9b1d2c3e00004000800000000000000a", "9b1d2c3e00004000800000000000000a", "9B1D2C3E-0000-4000-8000-00000000000A"] { assert!(same_reference(theirs, ours), "{theirs}"); }
        for other in ["", "9b1d2c3e-0000-4000-8000-00000000000b", "9b1d2c3e"] { assert!(!same_reference(other, ours), "{other}"); }
    }
}
