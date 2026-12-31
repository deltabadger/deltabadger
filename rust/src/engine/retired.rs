//! Interactive Brokers, which this engine does not support. An install 2.x made can hold its keys, bots, orders, rows and
//! balances: the history stays, under the exchange's own row, and what was a connection goes once this engine owns the
//! install (`retire`).
use super::EngineError;
use rusqlite::{params, Connection, OptionalExtension};

/// 2.x's `exchanges.type` of Interactive Brokers.
pub const IBKR: &str = "Exchanges::Ibkr";

/// Every stored credential and balance of Interactive Brokers goes, and its exchange is no longer available, in one
/// transaction. Run at every start after the claim (`handover::take_over`), so never on an install 2.x owns; a repeat
/// finds nothing. Its bots, orders, ledger rows and snapshots stay.
pub fn retire(c: &Connection, now: chrono::DateTime<chrono::Utc>) -> Result<(), EngineError> {
    use crate::sync::balance_store::{BALANCES, V2_BALANCES};
    let tx = super::model::immediate(c)?;
    let Some(exchange) = tx.query_row("SELECT id FROM exchanges WHERE type = ?1", [IBKR], |r| r.get::<_, i64>(0)).optional()? else { return Ok(()) };
    // Once per takeover: what stays open there is a deleted bot's or no bot's.
    let untracked: Vec<i64> = if tx.execute("UPDATE exchanges SET available = 0 WHERE id = ?1 AND available IS NOT 0", [exchange])? == 0 { vec![] } else {
        tx.prepare("SELECT id FROM transactions WHERE exchange_id = ?1 AND status = 0 AND external_status IN (0, 1) ORDER BY id")?.query_map([exchange], |r| r.get(0))?.collect::<Result<_, _>>()?
    };
    // What a connection left beside its key; before the keys, so none of it names an account the last key empties.
    for t in ["ibkr_registrations", "ibkr_bindings", "ibkr_login_reads", "ibkr_account_evidence"] {
        if super::rules::table_exists(&tx, t)? { tx.execute(&format!("DELETE FROM {t}"), [])?; }
    }
    // The store and 2.x's own table: a takeover refills the one from the other (`balance_store::refill_number_one`).
    for t in [BALANCES, V2_BALANCES] {
        if super::rules::table_exists(&tx, t)? { tx.execute(&format!("DELETE FROM {t} WHERE exchange_id = ?1"), [exchange])?; }
    }
    let keys: Vec<i64> = tx.prepare("SELECT id FROM api_keys WHERE exchange_id = ?1 ORDER BY id")?.query_map([exchange], |r| r.get(0))?.collect::<Result<_, _>>()?;
    for key in &keys { crate::identity::drop_key(&tx, *key, now)?; }
    // A second account only a balance named: nothing names it now, and a live one refuses the handback.
    if super::rules::table_exists(&tx, "exchange_accounts")? {
        let mut s = tx.prepare("SELECT id FROM exchange_accounts WHERE exchange_id = ?1 AND number > 1 AND removed_at IS NULL")?;
        let accounts = s.query_map([exchange], |r| r.get::<_, i64>(0))?.collect::<Result<Vec<_>, _>>()?;
        for id in accounts { if !crate::identity::named(&tx, id)? { crate::identity::tombstone(&tx, id, now)?; } }
    }
    tx.commit()?;
    if !untracked.is_empty() { super::log(&format!("[start] Interactive Brokers orders no longer tracked, their bots are gone: transactions {untracked:?}")); }
    if !keys.is_empty() { super::log(&format!("[start] {} Interactive Brokers connection(s) removed: Interactive Brokers isn't supported", keys.len())); }
    Ok(())
}

/// SQL: a `transactions` row this engine still answers for. An Interactive Brokers order left open is either a deleted
/// bot's or no bot's (`refusal`), and no longer tracked.
pub(crate) const TRACKED: &str = "NOT EXISTS (SELECT 1 FROM exchanges x WHERE x.id = exchange_id AND x.type = 'Exchanges::Ibkr')";

/// A deleted bot of Interactive Brokers: nothing it left there is judged or tracked.
pub(crate) fn dropped(c: &Connection, bot: i64) -> rusqlite::Result<bool> {
    c.query_row("SELECT EXISTS (SELECT 1 FROM bots b JOIN exchanges e ON e.id = b.exchange_id WHERE b.id = ?1 AND b.status = 3 AND e.type = ?2)", params![bot, IBKR], |r| r.get(0))
}

/// Why the install is not handed back: 2.x would run an Interactive Brokers bot whose connection is gone, or wait for its
/// order. One line per bot that is not deleted and per `open_orders`.
pub fn handback_refusals(c: &Connection) -> Result<Vec<String>, EngineError> {
    let mut s = c.prepare("SELECT b.id FROM bots b JOIN exchanges e ON e.id = b.exchange_id WHERE e.type = ?1 AND b.status <> 3 ORDER BY b.id")?;
    let bots = s.query_map([IBKR], |r| r.get::<_, i64>(0))?.collect::<Result<Vec<_>, _>>()?;
    let mut out: Vec<String> = bots.into_iter().map(|id| format!("bot {id}: an Interactive Brokers bot, whose connection was removed; delete it before handing back")).collect();
    out.extend(open_orders(c)?.into_iter().map(|(_, line)| format!("{line}; check it there, then delete the bot before handing back")));
    Ok(out)
}

/// (bot, line) of each Interactive Brokers order still open, by the order's own exchange (its bot may have moved to another
/// since). Not a deleted bot's, nor one without a bot, nor an imported row, which was never an order there.
fn open_orders(c: &Connection) -> Result<Vec<(i64, String)>, EngineError> {
    let mut s = c.prepare(&format!(
        "SELECT t.bot_id, COALESCE({o}, 'of row ' || t.id) FROM transactions t JOIN exchanges e ON e.id = t.exchange_id JOIN bots b ON b.id = t.bot_id \
         WHERE e.type = ?1 AND b.status <> 3 AND t.status = 0 AND t.external_status IN (0, 1) AND ({o} IS NULL OR {o} NOT LIKE 'imported_%') ORDER BY t.bot_id, t.id",
        o = crate::venue_ids::order_id(c, "t")?))?;
    let rows = s.query_map([IBKR], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?.collect::<Result<Vec<_>, _>>()?;
    rows.into_iter().map(|(bot, order)| Ok((bot, format!("{}: Interactive Brokers order {order} is still open", super::set_aside::name(c, bot)?)))).collect()
}

/// Why an install 2.x owns is not taken over: an Interactive Brokers order that is open, or that one of `unknown`'s bots
/// may have sent (`handover::start_refusal`): the connection that could still show it goes with the takeover. Deleting the
/// bot in 2.x always clears it.
pub(crate) fn refusal(c: &Connection, unknown: &std::collections::BTreeSet<i64>) -> Result<Option<String>, EngineError> {
    let open = open_orders(c)?;
    let mut lines: Vec<String> = open.iter().map(|(_, line)| format!("{line}.")).collect();
    for bot in unknown.iter().filter(|b| !open.iter().any(|(o, _)| o == *b)) {
        lines.push(format!("{}: an order may have been placed on Interactive Brokers, and its result isn't known.", super::set_aside::name(c, *bot)?));
    }
    if lines.is_empty() { return Ok(None); }
    Ok(Some(format!("Deltabadger didn't start: it doesn't support Interactive Brokers, and these bots have orders there that aren't settled:\n{}\n\
                     Check them at Interactive Brokers, then delete the bot in the earlier version and start this one again. Deltabadger won't track those orders any more. \
                     Nothing was bought or sold.", lines.join("\n"))))
}

/// The exchange as 2.x keeps it, in the handback's transaction.
pub fn restore(tx: &Connection) -> rusqlite::Result<()> {
    tx.execute("UPDATE exchanges SET available = 1 WHERE type = ?1", params![IBKR]).map(drop)
}
