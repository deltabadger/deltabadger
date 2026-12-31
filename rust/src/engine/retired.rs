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
    tx.execute("UPDATE exchanges SET available = 0 WHERE id = ?1 AND available IS NOT 0", [exchange])?;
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
    if !keys.is_empty() { super::log(&format!("[start] {} Interactive Brokers connection(s) removed: Interactive Brokers isn't supported", keys.len())); }
    Ok(())
}

/// Why the install is not handed back: 2.x would run an Interactive Brokers bot whose connection is gone, or wait for its
/// order. One line per bot that is not deleted and per `open_orders`.
pub fn handback_refusals(c: &Connection) -> Result<Vec<String>, EngineError> {
    let mut s = c.prepare("SELECT b.id FROM bots b JOIN exchanges e ON e.id = b.exchange_id WHERE e.type = ?1 AND b.status <> 3 ORDER BY b.id")?;
    let bots = s.query_map([IBKR], |r| r.get::<_, i64>(0))?.collect::<Result<Vec<_>, _>>()?;
    let mut out: Vec<String> = bots.into_iter().map(|id| format!("bot {id}: an Interactive Brokers bot, whose connection was removed; delete it before handing back")).collect();
    out.extend(open_orders(c)?.into_iter().map(|(line, _)| line));
    Ok(out)
}

/// The Interactive Brokers orders still open, by the order's own exchange (its bot may have moved to another since), and the
/// unresolved intents of its bots. Neither engine is given an install that has one: this one could never settle it. Each
/// with whether 2.x settles it on the bot's page: it asks only for the orders of the bot's current exchange, and shows no
/// deleted bot.
pub fn open_orders(c: &Connection) -> Result<Vec<(String, bool)>, EngineError> {
    let mut s = c.prepare(
        "SELECT t.bot_id, COALESCE(t.external_id, 'of row ' || t.id), b.exchange_id = t.exchange_id AND b.status <> 3 \
         FROM transactions t JOIN exchanges e ON e.id = t.exchange_id JOIN bots b ON b.id = t.bot_id WHERE e.type = ?1 AND t.status = 0 AND t.external_status IN (0, 1) \
         UNION ALL SELECT b.id, 'not confirmed', 0 FROM bots b JOIN exchanges e ON e.id = b.exchange_id \
         WHERE e.type = ?1 AND json_extract(b.transient_data, '$.rust_placement') IS NOT NULL ORDER BY 1, 2")?;
    let rows = s.query_map([IBKR], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?)))?.collect::<Result<Vec<_>, _>>()?;
    rows.into_iter().map(|(bot, order, settles)| Ok((format!("{}: Interactive Brokers order {order} is still open", super::set_aside::name(c, bot)?), settles))).collect()
}

/// The exchange as 2.x keeps it, in the handback's transaction.
pub fn restore(tx: &Connection) -> rusqlite::Result<()> {
    tx.execute("UPDATE exchanges SET available = 1 WHERE type = ?1", params![IBKR]).map(drop)
}
