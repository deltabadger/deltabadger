//! Bot::Reversible's ⇄ flip, split as plan Revision r4 rules. The web's one write transaction (web::bot::write::reverse)
//! rotates the bot and records the work; it never calls a venue. The engine then cancels each captured order
//! (`cancel_captured`), and credits a cancelled buy's unspent reserve to the carry exactly once, when the order's final
//! state is known (`settle`). The pending credits are kept in 2.x's own representation (`flip_reserve_pending`, PR #597),
//! so a handback leaves 2.x able to finish them; the cancels are Rust's alone, and a handback waits for them.
use super::model::{self, Level};
use super::{accounting, EngineError};
use crate::enums::TxExternalStatus;
use crate::v2::{BigDec, Num};
use crate::venue::{Attributed, OrderStatus, Venue, VenueError};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

/// Bot::Reversible::FLIP_RESERVE_PENDING: ids of buys a flip cancelled whose unspent reserve is credited once final.
pub const RESERVE_PENDING: &str = "flip_reserve_pending";
/// Rust-only: the orders a reversal captured whose cancel outcome is not recorded yet, as
/// `[{"id": transaction id, "registered": this reversal put it in RESERVE_PENDING, "sent": a cancel may have reached the venue}]`.
pub const CANCELS: &str = "rust_reversal_cancels";

fn ids(v: Option<&Value>) -> Vec<i64> { v.and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_i64).collect()).unwrap_or_default() }
fn entries(bot: &model::Bot) -> Vec<Value> { bot.transient.get(CANCELS).and_then(Value::as_array).cloned().unwrap_or_default() }

/// Writes both keys; an empty one goes, as 2.x's `.presence` + `compact` drops an empty pending list.
fn write(c: &Connection, bot_id: i64, pending: &[i64], cancels: &[Value]) -> Result<(), EngineError> {
    for (key, value) in [(RESERVE_PENDING, json!(pending)), (CANCELS, json!(cancels))] {
        let path = format!("$.{key}");
        if value.as_array().is_some_and(Vec::is_empty) {
            c.execute("UPDATE bots SET transient_data = json_remove(transient_data, ?1) WHERE id = ?2", params![path, bot_id])?;
        } else {
            c.execute("UPDATE bots SET transient_data = json_set(transient_data, ?1, json(?2)) WHERE id = ?3", params![path, value.to_string(), bot_id])?;
        }
    }
    Ok(())
}

/// In the reverse's own transaction: every captured order is to be cancelled, and, when the flip leaves the buy side, every
/// captured buy is registered for its reserve (`register_flip_reserves!`: a union, so a repeated reversal never registers an
/// order twice). An order still awaiting an earlier reversal's cancel keeps that entry.
pub fn record(c: &Connection, bot_id: i64, captured: &[(i64, bool)], leaving_buy: bool) -> Result<(), EngineError> {
    let bot = model::load_bot(c, bot_id)?;
    let mut pending = ids(bot.transient.get(RESERVE_PENDING));
    let mut cancels = entries(&bot);
    for &(id, buy) in captured {
        if cancels.iter().any(|e| e["id"] == id) { continue; }
        let registered = leaving_buy && buy && !pending.contains(&id);
        if registered { pending.push(id); }
        cancels.push(json!({ "id": id, "registered": registered, "sent": false }));
    }
    write(c, bot_id, &pending, &cancels)
}

/// Bots holding a cancel the engine has not recorded yet, whatever their status: a STOP does not withdraw a reversal's cancels.
/// The bots holding a reserve a reversal registered whose buy has not reached its final state yet.
pub fn pending_settlements(c: &Connection) -> Result<Vec<i64>, EngineError> {
    let mut s = c.prepare("SELECT id FROM bots WHERE json_array_length(transient_data, ?1) > 0 ORDER BY id")?;
    let rows = s.query_map([format!("$.{RESERVE_PENDING}")], |r| r.get(0))?.collect::<Result<Vec<i64>, _>>()?;
    Ok(rows)
}

pub fn unrecorded(c: &Connection) -> Result<Vec<i64>, EngineError> {
    let mut s = c.prepare("SELECT id FROM bots WHERE json_array_length(transient_data, ?1) > 0 ORDER BY id")?;
    let rows = s.query_map([format!("$.{CANCELS}")], |r| r.get(0))?.collect::<Result<Vec<i64>, _>>()?;
    Ok(rows)
}

/// Whether this bot may not place: an order a reversal captured has no recorded cancel outcome (the placement barrier,
/// checked inside the placement intent's own transaction).
pub fn barred(bot: &model::Bot) -> bool { !entries(bot).is_empty() }

enum Outcome { Cancelled, Failed }

/// Bot::Reversible#cancel_unfilled_orders for one bot's captured orders, best effort as there: a cancel the venue refuses is
/// logged as `order_cancel_failed` and the flip goes on. Each entry is marked `sent` (committed) before its cancel goes out,
/// so after a crash a repeated cancel that the venue refuses is checked against the order itself: one the venue reports
/// cancelled was cancelled by the first attempt. Returns the orders cancelled, for their follow-up poll.
pub async fn cancel_captured<V: Venue + Attributed>(c: &Connection, venue: &V, bot_id: i64, now: DateTime<Utc>) -> Result<Vec<i64>, EngineError> {
    let mut cancelled = vec![];
    let bot = model::load_bot(c, bot_id)?;
    // D-KUCOIN-CANCEL-OBLIGATION, which OKX shares (PLAN-okx D5a): an accepted cancel there is only a request, so a cancel is
    // resolved only by the order's final state.
    let venue_type = model::exchange_type(c, &bot)?;
    let final_cancel = matches!(venue_type.as_str(), crate::venue::kucoin::KUCOIN | crate::venue::okx::OKX);
    let okx = venue_type == crate::venue::okx::OKX;
    for entry in entries(&bot) {
        let mut booked: Option<crate::venue::OrderState> = None;
        let Some(id) = entry["id"].as_i64() else { return Err(EngineError::Data(format!("bot {bot_id}: unreadable {CANCELS} entry {entry}"))) };
        let external: Option<String> = c.query_row(&format!("SELECT {} FROM transactions WHERE id = ?1", crate::venue_ids::order_id(c, "transactions")?), [id], |r| r.get(0)).unwrap_or(None);
        let was_sent = entry["sent"] == true;
        let outcome = match external {
            None => Outcome::Failed, // no order to cancel: nothing is restored for it
            Some(ext) => {
                if !was_sent { mark_sent(c, bot_id, id)?; }
                let order = crate::venue::OrderRef::load(c, id, &ext)?;
                // D-KUCOIN-HF-RETENTION: an HF or UTA cancel ends only in the order's settlement (reconcile::admit), never here.
                if order.protected() {
                    if hf_cancel(c, venue, bot_id, id, &order, was_sent, now).await? { cancelled.push(id); }
                    continue;
                }
                // D-KUCOIN-CANCEL-OBLIGATION (UTA r5, r6.1): on KuCoin a cancel that may have gone out is resolved only by a
                // final state, the venue's or the row's own; anything else keeps the cancel entry and the reserve. 2.x drops
                // both, so a lost status read could drop the reserve of an order that filled.
                let uncertain = |e: &VenueError| (final_cancel || order.record.is_some()) && !matches!(e, VenueError::Rejected(_));
                let row_final = || c.query_row("SELECT external_status IN (2, 3) FROM transactions WHERE id = ?1", [id], |r| r.get::<_, bool>(0)).unwrap_or(false);
                match venue.cancel_with(&order).await {
                    // PLAN-okx B1 (Codex r4.1, r5.1): on OKX a cancel ends only in a final state, the venue's (booked in the
                    // write that ends the entry, so no restart finds the entry gone and the fill unbooked) or the row's own,
                    // whatever this attempt answered (a 5xx or a refusal may follow a cancel OKX already did); anything else
                    // keeps the entry and the reserve.
                    Ok(()) if okx => match okx_final(venue, &order, &ext, now).await {
                        Some(state) => { booked = Some(state); Outcome::Cancelled }
                        None => continue,
                    },
                    Err(_) if okx => match okx_final(venue, &order, &ext, now).await {
                        Some(state) => { booked = Some(state); Outcome::Cancelled }
                        None if row_final() => Outcome::Cancelled,
                        None => continue,
                    },
                    Ok(()) => Outcome::Cancelled,
                    Err(e) if was_sent => match venue.order_result(&order, |_, _, _| Ok(true)).await.value {
                        Ok((found, _)) if found.iter().any(|o| o.txid == ext && o.status == OrderStatus::Cancelled) => Outcome::Cancelled,
                        Ok((found, _)) if final_cancel && found.iter().any(|o| o.txid == ext && o.status == OrderStatus::Closed) => Outcome::Cancelled,
                        _ if final_cancel && row_final() => Outcome::Cancelled,
                        _ if final_cancel || uncertain(&e) => continue,
                        _ => { super::log(&format!("[engine] bot {bot_id}: could not cancel order {ext} while reversing: {e:?}")); Outcome::Failed }
                    },
                    Err(e) if uncertain(&e) => continue,
                    Err(e) => { super::log(&format!("[engine] bot {bot_id}: could not cancel order {ext} while reversing: {e:?}")); Outcome::Failed }
                }
            }
        };
        let ext: String = c.query_row(&format!("SELECT coalesce({}, '') FROM transactions WHERE id = ?1", crate::venue_ids::order_id(c, "transactions")?), [id], |r| r.get(0)).unwrap_or_default();
        model::credential_write(c, &venue.producer(), |tx| {
            let bot = model::load_bot(tx, bot_id)?;
            let mut cancels = entries(&bot);
            cancels.retain(|e| e["id"] != id);
            let mut pending = ids(bot.transient.get(RESERVE_PENDING));
            if let Outcome::Failed = outcome {
                // 2.x never registers a buy whose cancel failed: it may still be live on the exchange.
                if entry["registered"] == true { pending.retain(|p| *p != id); }
                tx.execute("INSERT INTO bot_activity_logs (bot_id, event, level, message, details, created_at) VALUES (?1, 'order_cancel_failed', ?2, ?3, ?4, ?5)",
                    params![bot_id, Level::Warning as i64, format!("Could not cancel order {ext} while reversing — it may still be open on the exchange."),
                            json!({ "order_id": ext }).to_string(), crate::codec::format_time(now)])?;
            }
            write(tx, bot_id, &pending, &cancels)?;
            if let Some(state) = &booked {
                if let Some(cap) = super::polling::apply_in(tx, bot_id, id, state, true, now)? {
                    super::amount_limit::owe_mail(tx, bot_id, cap, now)?;
                    super::tick::stop_for_amount_limit(tx, bot_id, cap, now)?;
                }
            }
            if let Outcome::Cancelled = outcome { settle(tx, bot_id, id)?; }
            Ok(())
        })?;
        if let Outcome::Cancelled = outcome { cancelled.push(id); }
    }
    Ok(cancelled)
}

/// D-KUCOIN-HF-RETENTION: the cancel entry of an order whose terminal state is proven (reconcile::admit), in the caller's
/// transaction: nothing is left to cancel. A reserve the reversal registered stays for `settle`, which then credits it.
pub(crate) fn drop_cancel(c: &Connection, bot_id: i64, tx_id: i64) -> Result<(), EngineError> {
    let bot = model::load_bot(c, bot_id)?;
    let mut cancels = entries(&bot);
    let before = cancels.len();
    cancels.retain(|e| e["id"] != tx_id);
    if cancels.len() == before { return Ok(()); }
    write(c, bot_id, &ids(bot.transient.get(RESERVE_PENDING)), &cancels)
}

/// One HF row's cancel pass: true when its row is to be polled. An acknowledged cancel is a request: the entry and its
/// reserve stay for the poll that reads the final state. Only the venue refusing the first request is a failed cancel (as
/// 2.x reads one); once one may have gone out, a refusal tells nothing of it. Otherwise the order is read: a final
/// state settles it through the gate, which ends the entry and credits the reserve; anything else keeps both.
async fn hf_cancel<V: Venue + Attributed>(c: &Connection, venue: &V, bot_id: i64, id: i64, order: &crate::venue::OrderRef, was_sent: bool, now: DateTime<Utc>) -> Result<bool, EngineError> {
    match venue.cancel_with(order).await {
        Ok(()) => return Ok(true),
        Err(VenueError::Rejected(e)) if !was_sent => {
            super::log(&format!("[engine] bot {bot_id}: could not cancel order {} while reversing: {e:?}", order.external_id));
            model::credential_write(c, &venue.producer(), |tx| {
                let bot = model::load_bot(tx, bot_id)?;
                let mut cancels = entries(&bot);
                let registered = cancels.iter().any(|e| e["id"] == id && e["registered"] == true);
                cancels.retain(|e| e["id"] != id);
                let mut pending = ids(bot.transient.get(RESERVE_PENDING));
                if registered { pending.retain(|p| *p != id); }
                tx.execute("INSERT INTO bot_activity_logs (bot_id, event, level, message, details, created_at) VALUES (?1, 'order_cancel_failed', ?2, ?3, ?4, ?5)",
                    params![bot_id, Level::Warning as i64, format!("Could not cancel order {} while reversing — it may still be open on the exchange.", order.external_id),
                            json!({ "order_id": order.external_id }).to_string(), crate::codec::format_time(now)])?;
                write(tx, bot_id, &pending, &cancels)
            })?;
            return Ok(false);
        }
        Err(_) => {}
    }
    let Ok((found, _)) = venue.order_result(order, |_, _, _| Ok(true)).await.value else { return Ok(false) };
    let Some(state) = found.into_iter().find(|o| o.txid == order.external_id).map(|o| o.settled(now)) else { return Ok(false) };
    if !matches!(state.status, OrderStatus::Closed | OrderStatus::Cancelled) { return Ok(false); }
    model::credential_write(c, &venue.producer(), |tx| {
        // As recovery applies a fill: its amount-limit stop and mail land with it.
        if let Some(cap) = super::polling::apply_in(tx, bot_id, id, &state, true, now)? {
            super::amount_limit::owe_mail(tx, bot_id, cap, now)?;
            super::tick::stop_for_amount_limit(tx, bot_id, cap, now)?;
        }
        Ok(())
    })?;
    Ok(true)
}

/// The order's final state as OKX reads it now (closed or cancelled), else None (open, unread or not found).
async fn okx_final<V: Venue + Attributed>(venue: &V, order: &crate::venue::OrderRef, ext: &str, now: DateTime<Utc>) -> Option<crate::venue::OrderState> {
    let (found, _) = venue.order_result(order, |_, _, _| Ok(true)).await.value.ok()?;
    found.into_iter().find(|o| o.txid == ext && matches!(o.status, OrderStatus::Closed | OrderStatus::Cancelled)).map(|o| o.settled(now))
}

fn mark_sent(c: &Connection, bot_id: i64, id: i64) -> Result<(), EngineError> {
    model::locked(c, |tx| {
        let mut cancels = entries(&model::load_bot(tx, bot_id)?);
        for e in &mut cancels { if e["id"] == id { e["sent"] = json!(true); } }
        tx.execute("UPDATE bots SET transient_data = json_set(transient_data, ?1, json(?2)) WHERE id = ?3", params![format!("$.{CANCELS}"), json!(cancels).to_string(), bot_id])?;
        Ok(())
    })
}

/// Bot::Reversible#final_buy_remainder: what a stopped buy left unspent, or None while it is not final (or its fill is not known).
fn final_buy_remainder(row: &crate::figures::fill::StoredOrder) -> Option<BigDec> {
    if !matches!(row.external_status, Some(s) if s == TxExternalStatus::Closed as i64 || s == TxExternalStatus::Cancelled as i64) { return None; }
    let exec = row.amount_exec.clone().unwrap_or_else(BigDec::zero);
    if row.quote_amount_exec.is_none() && row.price.is_none() && exec.is_positive() { return None; }
    let price = row.price.clone().unwrap_or_else(BigDec::zero);
    let filled = row.quote_amount_exec.clone().unwrap_or_else(BigDec::zero).max(&exec * &price);
    // `quote_amount || (amount * price)`: 2.x raises on a nil there; such a row is never settled.
    // D-WAITING-RESERVE-ZERO-QUOTE: a quote of 0 (a venue's limit-order answer) asks for amount × price.
    let requested = match (row.quote_amount.as_ref().filter(|q| q.is_positive()), &row.amount, &row.price) { (Some(q), _, _) => q.clone(), (None, Some(a), Some(p)) => a * p, _ => return None };
    Some((&requested - &filled).max(BigDec::zero()))
}

/// Bot::Reversible#settle_flip_reserve!, in the caller's write transaction: a registered buy whose final state is known
/// returns its unspent reserve to the carry, capped at effective_quote_amount, and leaves the list in the same write, so a
/// repeated poll credits nothing. An abandoned order's fill is unknown: it leaves the list and nothing returns. Not before
/// the reversal's cancel of it is recorded: a cancel that then fails takes it off the list instead.
pub fn settle(c: &Connection, bot_id: i64, tx_id: i64) -> Result<bool, EngineError> {
    let bot = model::load_bot(c, bot_id)?;
    let mut pending = ids(bot.transient.get(RESERVE_PENDING));
    if !pending.contains(&tx_id) || entries(&bot).iter().any(|e| e["id"] == tx_id) { return Ok(false); }
    let row = crate::figures::fill::stored_order(c, tx_id)?;
    let remainder = final_buy_remainder(&row);
    if remainder.is_none() && row.external_status != Some(TxExternalStatus::Abandoned as i64) { return Ok(false); }
    let stored = accounting::carry_num(bot.transient.get("missed_quote_amount"))?.to_dec().map_err(EngineError::Arithmetic)?;
    let carry = match remainder.filter(BigDec::is_positive) {
        Some(r) => accounting::minimum(Num::Dec(&stored + &r), bot.effective_quote_amount_num()?)?,
        None => Num::Dec(stored),
    };
    pending.retain(|p| *p != tx_id);
    c.execute("UPDATE bots SET transient_data = json_set(transient_data, '$.missed_quote_amount', json(?1)) WHERE id = ?2",
              params![accounting::serialized(carry)?.to_string(), bot_id])?;
    write(c, bot_id, &pending, &entries(&bot))?;
    Ok(true)
}

#[derive(Default)]
pub struct Scan {
    pub waiting: Vec<(i64, i64)>,
    pub status_changed: Vec<i64>,
}

/// The startup and periodic scan: every registered reserve whose order is already final is settled now; those whose order
/// still waits are returned (bot, transaction) to be polled again, so a settlement survives a STOP, further rotations and a
/// follow-up chain that ran out of attempts.
/// A rotation's deferred base-cap decision (amount_limit::ROTATION_PENDING) is scanned the same way: a final order settles
/// it, an open one is polled again. Bots stopped by that decision are returned for their status broadcasts.
pub fn scan(c: &Connection, now: DateTime<Utc>) -> Result<Scan, EngineError> {
    let mut s = c.prepare("SELECT id FROM bots WHERE json_array_length(transient_data, ?1) > 0 ORDER BY id")?;
    let bots = s.query_map([format!("$.{RESERVE_PENDING}")], |r| r.get(0))?.collect::<Result<Vec<i64>, _>>()?;
    drop(s);
    let mut result = Scan::default();
    for bot_id in bots {
        for tx_id in ids(model::load_bot(c, bot_id)?.transient.get(RESERVE_PENDING)) {
            if model::locked(c, |tx| settle(tx, bot_id, tx_id))? { continue; }
            let open: bool = c.query_row("SELECT status = 0 AND external_status IN (0, 1) FROM transactions WHERE id = ?1", [tx_id], |r| r.get(0)).unwrap_or(false);
            if open { result.waiting.push((bot_id, tx_id)); }
        }
    }
    for (bot_id, txs) in super::amount_limit::rotation_pending(c)? {
        for tx_id in txs {
            let open: bool = c.query_row("SELECT status = 0 AND external_status IN (0, 1) FROM transactions WHERE id = ?1", [tx_id], |r| r.get(0)).unwrap_or(false);
            if open { if !result.waiting.contains(&(bot_id, tx_id)) { result.waiting.push((bot_id, tx_id)); } }
            else {
                let changed = model::locked(c, |tx| {
                    let before = model::load_bot(tx, bot_id)?.status;
                    super::amount_limit::settle_rotation(tx, bot_id, tx_id, now, false)?;
                    Ok(before != model::load_bot(tx, bot_id)?.status)
                })?;
                if changed && !result.status_changed.contains(&bot_id) { result.status_changed.push(bot_id); }
            }
        }
    }
    Ok(result)
}

/// Tests only: a reversal's recorded work, as (pending reserve ids, unrecorded cancel ids).
pub fn work(bot: &model::Bot) -> (Vec<i64>, Vec<i64>) {
    (ids(bot.transient.get(RESERVE_PENDING)), entries(bot).iter().filter_map(|e| e["id"].as_i64()).collect())
}
