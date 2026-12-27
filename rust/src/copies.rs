//! An account that only repeats another one joins it on its own. A user connects one venue account twice and deletes
//! the second key: the second account keeps its copy of the history, its balances and its snapshots, so its tab stays,
//! with no key to read it again. Here such an account K is removed when everything it holds is already on another live
//! account W of the same exchange, record for record: nothing of K moves to W, K's copies are deleted and K is
//! tombstoned (its number never reused). An account with a key, a bot, an order, a rule or anything else of its own is
//! never touched. Two accounts with keys that a stored standing proves one are merged by the same job, after the copies
//! (`merge::auto_one`): nothing is offered to the user, who sees a reason in Settings only while the pair waits on them.
use crate::identity::{self, AccountRow};
use chrono::{DateTime, Duration, Utc};
use rusqlite::{params, Connection};

pub const JOB: &str = "account_copies";

/// The venues whose ledger ids are venue-native and unique across accounts (`identity::OVERLAP_VENUES`) and whose keys
/// read no account id (not `identity::VENUES`): there, which key reads balances never depends on how many live accounts
/// the exchange has (`sync::readable_keys`), so removing K changes nothing W's keys do.
pub const VENUES: [&str; 6] = ["Exchanges::Kraken", "Exchanges::Bitvavo", "Exchanges::Gemini", "Exchanges::Bitget", "Exchanges::Hyperliquid", "Exchanges::Bitrue"];

/// The tables whose rows of K are copies, deleted with it (beside `identity::BOOKKEEPING`, which `tombstone` clears).
const COPIES: [&str; 3] = ["exchange_account_rows", "exchange_account_balances", "exchange_account_snapshots"];

/// Why a candidate was not joined (logged; the job tries again at its next run).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kept { Gone, Named(String), Unmatched, Differs, Linked, Unproven, Balances, Snapshots, Uncounted, Reader }

/// The user's candidates (K, W), cheap to list: K a live account 2+ of an exchange in `VENUES` with no key row at all,
/// W another live account of that exchange with a live non-withdrawal key; each K's lowest-numbered W first.
pub fn candidates(c: &Connection, user_id: i64) -> rusqlite::Result<Vec<(i64, i64)>> {
    if !identity::numbered(c)? || !crate::venue_ids::ready(c)? { return Ok(vec![]); }
    let venues = VENUES.iter().map(|v| format!("'{v}'")).collect::<Vec<_>>().join(",");
    let mut q = c.prepare(&format!(
        "SELECT k.id, w.id FROM exchange_accounts k JOIN exchanges e ON e.id = k.exchange_id AND e.type IN ({venues}) \
         JOIN exchange_accounts w ON w.user_id = k.user_id AND w.exchange_id = k.exchange_id AND w.id <> k.id AND w.removed_at IS NULL \
         WHERE k.user_id = ?1 AND k.number > 1 AND k.removed_at IS NULL \
           AND NOT EXISTS (SELECT 1 FROM exchange_account_keys m WHERE m.account_id = k.id) \
         ORDER BY k.id, w.number"))?;
    let pairs: Vec<(i64, i64)> = q.query_map([user_id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut out = vec![];
    for (k, w) in pairs {
        let Some(rw) = AccountRow::by_id(c, w)? else { continue };
        let live: bool = c.query_row(&format!("SELECT EXISTS(SELECT 1 FROM api_keys k WHERE {} AND k.status = 1 AND k.key_type != 1)", rw.keys("k")), [], |r| r.get(0))?;
        if live { out.push((k, w)); }
    }
    Ok(out)
}

/// Whether K is a copy of W now (every rule read in the caller's transaction), or why not.
pub fn check(c: &Connection, k: i64, w: i64, now: DateTime<Utc>) -> rusqlite::Result<Result<(AccountRow, AccountRow), Kept>> {
    let (Some(rk), Some(rw)) = (AccountRow::by_id(c, k)?, AccountRow::by_id(c, w)?) else { return Ok(Err(Kept::Gone)) };
    let live = |id: i64| c.query_row("SELECT removed_at IS NULL FROM exchange_accounts WHERE id = ?1", [id], |r| r.get::<_, bool>(0));
    if rk.number < 2 || rk.user_id != rw.user_id || rk.exchange_id != rw.exchange_id || !live(k)? || !live(w)? { return Ok(Err(Kept::Gone)); }
    let kind: String = c.query_row("SELECT COALESCE(type, '') FROM exchanges WHERE id = ?1", [rk.exchange_id], |r| r.get(0))?;
    if !VENUES.contains(&kind.as_str()) { return Ok(Err(Kept::Gone)); }
    let (user, exchange) = (rk.user_id, rk.exchange_id);
    // No key row of K at all (of any status), and W still read by a live key.
    let keyed = |a: &AccountRow, live: &str| c.query_row(&format!("SELECT EXISTS(SELECT 1 FROM api_keys k WHERE {}{live})", a.keys("k")), [], |r| r.get::<_, bool>(0));
    if keyed(&rk, "")? { return Ok(Err(Kept::Named("api_keys".into()))); }
    if !keyed(&rw, " AND k.status = 1 AND k.key_type != 1")? { return Ok(Err(Kept::Gone)); }
    // W is counted: a standing duplicate's rows are not, so K's would go from one counted copy to none.
    if identity::duplicate_ids(c, user)?.contains(&w) { return Ok(Err(Kept::Uncounted)); }
    // Nothing but copies names K: every Rust-owned table with an account id (read from the schema, so a table added later
    // keeps K by default), then what names an account elsewhere.
    for t in identity::naming_tables(c)? {
        if COPIES.contains(&t.as_str()) { continue; }
        let held: bool = c.query_row(&format!("SELECT EXISTS(SELECT 1 FROM \"{t}\" WHERE account_id = ?1)"), [k], |r| r.get(0))?;
        if held { return Ok(Err(Kept::Named(t))); }
    }
    let account = rk.account();
    let bots: bool = c.query_row(&format!("SELECT EXISTS(SELECT 1 FROM bots b WHERE {} AND b.status <> 3)", account.bots("b")), [], |r| r.get(0))?;
    if bots { return Ok(Err(Kept::Named("bots".into()))); }
    let orders: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM exchange_account_transactions WHERE account_id = ?1)", [k], |r| r.get(0))?;
    if orders { return Ok(Err(Kept::Named("transactions".into()))); }
    let intent: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM bots WHERE json_valid(transient_data) AND json_extract(transient_data, '$.rust_placement.account_id') = ?1)", [k], |r| r.get(0))?;
    if intent { return Ok(Err(Kept::Named("rust_placement".into()))); }
    let binance: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM app_configs WHERE (key LIKE 'rust_binance_a12_v1:%' OR key LIKE 'rust_job.binance_history_repair_account:%') \
                                     AND (instr(key, ?1) > 0 OR substr(key, -length(?2)) = ?2))",
                                    [format!(":{user}:{exchange}@{k}:"), format!(":{user}:{exchange}@{k}")], |r| r.get(0))?;
    if binance { return Ok(Err(Kept::Named("app_configs".into()))); }

    // The ledger: every row of K has a usable venue id (a placeholder identifies no record) and a row on W under it (one indexed pass, out at the first miss) ...
    let theirs = rw.venue_ids();
    let twin = |b: &str| format!("SELECT {b}.id FROM account_transactions {b} WHERE {b}.user_id = {user} AND {b}.exchange_id = {exchange} AND {}", theirs.id_is(b, "m.venue_tx_id"));
    let unmatched: bool = c.query_row(&format!("SELECT EXISTS(SELECT 1 FROM exchange_account_rows m WHERE m.account_id = ?1 AND (m.venue_tx_id IS NULL OR NOT {} OR NOT EXISTS ({})))",
                                               crate::venue_ids::native("m.venue_tx_id"), twin("b")),
                                      [k], |r| r.get(0))?;
    if unmatched { return Ok(Err(Kept::Unmatched)); }
    // ... with the same facts, both written by a venue sync (no file's or restore's row, no file origin), and K's row
    // carrying nothing its twin lacks: deleting it loses nothing and promotes nothing (one statement).
    let origins = if crate::tracker::import::origins_ready(c)? { "EXISTS(SELECT 1 FROM import_row_origins o WHERE o.transaction_id IN (a.id, b.id))" } else { "0" };
    // An empty JSON object is no manual value; a note or a group is any non-blank text, `null` and `{}` included.
    let manual = "(a.manual_values IS NULL OR trim(a.manual_values) IN ('', '{}', 'null') OR a.manual_values IS b.manual_values)";
    let text = |x: &str| format!("(a.{x} IS NULL OR trim(a.{x}) = '' OR a.{x} IS b.{x})");
    let differs: bool = c.query_row(&format!(
        "SELECT EXISTS(SELECT 1 FROM exchange_account_rows m JOIN account_transactions a ON a.id = m.account_transaction_id \
           JOIN account_transactions b ON b.id = ({}) WHERE m.account_id = ?1 AND NOT ( \
             a.entry_type IS b.entry_type AND a.base_currency IS b.base_currency AND a.base_amount IS b.base_amount \
             AND a.quote_currency IS b.quote_currency AND a.quote_amount IS b.quote_amount AND a.fee_currency IS b.fee_currency \
             AND a.fee_amount IS b.fee_amount AND a.transacted_at IS b.transacted_at \
             AND CASE WHEN json_valid(a.raw_data) AND json_valid(b.raw_data) THEN json(a.raw_data) IS json(b.raw_data) ELSE 0 END \
             AND NOT {} AND NOT {} AND NOT {origins} \
             AND {} AND {} AND {} AND (a.base_asset_id IS NULL OR a.base_asset_id IS b.base_asset_id) \
             AND (a.transaction_id IS NULL OR a.transaction_id IS b.transaction_id) \
             AND (COALESCE(a.transfer_link_rejected, 0) = 0 OR COALESCE(b.transfer_link_rejected, 0) = 1) \
             AND (a.linked_transaction_id IS NULL OR EXISTS (SELECT 1 FROM exchange_account_rows lt JOIN account_transactions bl ON bl.id = b.linked_transaction_id \
                  WHERE lt.account_transaction_id = a.linked_transaction_id AND lt.account_id = ?1 AND bl.user_id = {user} AND bl.exchange_id = {exchange} AND {} AND {} = lt.venue_tx_id))))",
        twin("b2"), crate::merge::not_synced("a"), crate::merge::not_synced("b"), manual, text("description"), text("group_id"),
        theirs.rows("bl"), theirs.row_id("bl")), [k], |r| r.get(0))?;
    if differs { return Ok(Err(Kept::Differs)); }
    // A transfer link of K's stays inside K and W holds the same link between the twins (above); no other row links to one
    // of K's, or the link would point at a deleted row.
    let linked: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM account_transactions x WHERE x.linked_transaction_id IN (SELECT account_transaction_id FROM exchange_account_rows WHERE account_id = ?1) \
                                    AND NOT EXISTS (SELECT 1 FROM exchange_account_rows mx WHERE mx.account_transaction_id = x.id AND mx.account_id = ?1))",
                                   [k], |r| r.get(0))?;
    if linked { return Ok(Err(Kept::Linked)); }
    // One venue account: at least `identity::MATCHES` distinct venue-native trade ids among those twins.
    let trades: i64 = c.query_row(&format!("SELECT count(DISTINCT m.venue_tx_id) FROM exchange_account_rows m JOIN account_transactions a ON a.id = m.account_transaction_id \
                                            WHERE m.account_id = ?1 AND a.entry_type IN (0, 1, 2, 3) AND {}", crate::venue_ids::native("m.venue_tx_id")), [k], |r| r.get(0))?;
    if trades < identity::MATCHES as i64 { return Ok(Err(Kept::Unproven)); }
    // Known fingerprints that differ are two accounts, whatever the rows say.
    let prints: bool = c.query_row("SELECT k.fingerprint IS NOT NULL AND w.fingerprint IS NOT NULL AND k.fingerprint <> w.fingerprint FROM exchange_accounts k, exchange_accounts w WHERE k.id = ?1 AND w.id = ?2",
                                   [k, w], |r| r.get(0))?;
    if prints { return Ok(Err(Kept::Unproven)); }

    // Balances: W's current key read them, complete, at its current credential (so the account W reads today is the one
    // K repeats, not only the one W's older rows came from). K's were read last before its key went and never again:
    // asset for asset (both directions) the totals agree within the venues' rounding, or W's ledger moved that asset
    // after K's read (a fill, a transfer). Free against locked is not compared: an order opened since moves it. K holds
    // no price W lacks. A movement not yet in W's ledger keeps K until the next ledger sync brings it.
    if crate::sync::cache::balances_read_at(c, &rw).map_err(|e| rusqlite::Error::InvalidParameterName(format!("{e:?}")))?.is_none() { return Ok(Err(Kept::Balances)); }
    type Held = std::collections::HashMap<i64, (String, f64, bool)>;
    let held = |a: i64| -> rusqlite::Result<Held> {
        let mut q = c.prepare("SELECT b.asset_id, coalesce(max(s.symbol), ''), sum(CAST(b.free AS REAL) + CAST(b.locked AS REAL)), max(b.usd_price IS NOT NULL) \
                               FROM exchange_account_balances b LEFT JOIN assets s ON s.id = b.asset_id WHERE b.account_id = ?1 GROUP BY b.asset_id")?;
        let out = q.query_map([a], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))?.collect();
        out
    };
    let (hk, hw) = (held(k)?, held(w)?);
    let read: Option<String> = c.query_row("SELECT max(synced_at) FROM exchange_account_balances WHERE account_id = ?1", [k], |r| r.get(0))?;
    let moved = |symbol: &str| -> rusqlite::Result<bool> {
        let Some(read) = read.as_deref() else { return Ok(false) };
        if symbol.is_empty() { return Ok(false); }
        c.query_row(&format!("SELECT EXISTS(SELECT 1 FROM account_transactions t WHERE t.user_id = {user} AND t.exchange_id = {exchange} AND {} \
                              AND julianday(t.transacted_at) > julianday(?1) AND ?2 IN (t.base_currency, t.quote_currency, t.fee_currency))", theirs.rows("t")),
                    params![read, symbol], |r| r.get(0))
    };
    let near = |a: f64, b: f64| (a - b).abs() <= identity::ROUNDING * a.abs().max(b.abs());
    for asset in hk.keys().chain(hw.keys()) {
        let (a, b) = (hk.get(asset).cloned().unwrap_or_default(), hw.get(asset).cloned().unwrap_or_default());
        if a.2 && !b.2 { return Ok(Err(Kept::Balances)); }
        if !near(a.1, b.1) && !moved(if a.0.is_empty() { &b.0 } else { &a.0 })? { return Ok(Err(Kept::Balances)); }
    }
    // Snapshots: every day K has, W has, with the same figures; a partial day of the last two is the day's live point (a
    // read's, each account's own moment), whose figures may differ (W keeps its own of that day).
    let recent = (now - Duration::days(2)).date_naive().to_string();
    let snapshots: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM exchange_account_snapshots a WHERE a.account_id = ?1 AND NOT EXISTS ( \
           SELECT 1 FROM exchange_account_snapshots b WHERE b.account_id = ?2 AND b.date = a.date AND ((a.partial AND a.date >= ?3) OR (a.value_usd IS b.value_usd \
           AND a.invested_usd IS b.invested_usd AND a.held_value_usd IS b.held_value_usd AND a.held_cost_usd IS b.held_cost_usd AND a.partial IS b.partial))))",
        params![k, w, recent], |r| r.get(0))?;
    if snapshots { return Ok(Err(Kept::Snapshots)); }
    Ok(Ok((rk, rw)))
}

/// Joins K to W in the caller's immediate transaction when `check` holds: K's copies go and K is tombstoned. Ok(Err(kept)):
/// nothing was meant to change, and the caller rolls back (a reader change is found after the writes).
pub fn join(c: &Connection, k: i64, w: i64, now: DateTime<Utc>) -> Result<Result<usize, Kept>, crate::engine::EngineError> {
    let (rk, rw) = match check(c, k, w, now)? { Ok(pair) => pair, Err(kept) => return Ok(Err(kept)) };
    let reader = crate::sync::cache::reading_key(c, &rw)?;
    let rows = c.execute("DELETE FROM account_transactions WHERE id IN (SELECT account_transaction_id FROM exchange_account_rows WHERE account_id = ?1)", [k])?;
    // Memberships go with their rows (ON DELETE CASCADE); whatever is left of K's copies goes too.
    for t in COPIES { c.execute(&format!("DELETE FROM {t} WHERE account_id = ?1"), [k])?; }
    c.execute("DELETE FROM app_configs WHERE key = ?1", [crate::sync::cache::balance_origin_key_of(&rk)])?;
    c.execute("DELETE FROM app_configs WHERE key LIKE ?1", [crate::jobs::state::key("snapshot_origin", Some(&format!("{}:{}:{k}:%", rk.user_id, rk.exchange_id)))])?;
    // The figures read the ledger anew; history up to today stays (only K's own snapshots went).
    crate::tracker::invalidate_derived(c, rk.user_id, now.date_naive())?;
    identity::tombstone(c, k, now)?;
    // W's keys and reader are untouched: the venue's reader never depends on the account count (`VENUES`); checked.
    if crate::sync::cache::reading_key(c, &rw)? != reader { return Ok(Err(Kept::Reader)); }
    Ok(Ok(rows))
}

/// Every user's candidates (`candidates`), the users with an account 2+.
pub fn all_candidates(c: &Connection) -> rusqlite::Result<Vec<(i64, i64, i64)>> {
    if !identity::numbered(c)? { return Ok(vec![]); }
    let mut q = c.prepare("SELECT DISTINCT user_id FROM exchange_accounts WHERE number > 1 AND removed_at IS NULL ORDER BY user_id")?;
    let users: Vec<i64> = q.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    let mut out = vec![];
    for user in users { for (k, w) in candidates(c, user)? { out.push((user, k, w)); } }
    Ok(out)
}

/// One candidate in its own immediate transaction, logged. Some(rows) when joined.
pub fn join_one(c: &Connection, user: i64, k: i64, w: i64, now: DateTime<Utc>) -> Result<Option<usize>, crate::engine::EngineError> {
    // Named as the user saw them, before K goes (`Kraken 2`, `Kraken`).
    let names = (identity::label(c, k)?.plain(), identity::label(c, w)?.plain());
    let tx = crate::engine::model::immediate(c)?;
    match join(&tx, k, w, now)? {
        Ok(rows) => {
            tx.commit()?;
            crate::engine::log(&format!("[accounts] {} joined {} (user {user}): {rows} copied rows removed", names.0, names.1));
            Ok(Some(rows))
        }
        Err(kept) => {
            drop(tx);
            // The kind only: a named record carries its date and amount.
            let kind = match &kept { Kept::Named(_) => "Named".to_string(), k => format!("{k:?}") };
            if kept != Kept::Gone { crate::engine::log(&format!("[accounts] {} kept beside {} (user {user}): {kind}", names.0, names.1)); }
            Ok(None)
        }
    }
}

/// Every candidate, one after another (tests, and the job's order). Returns the joins made, as (user, K, W, rows).
pub fn run_all(c: &Connection, now: DateTime<Utc>) -> Result<Vec<(i64, i64, i64, usize)>, crate::engine::EngineError> {
    let mut done: Vec<(i64, i64, i64, usize)> = vec![];
    for (user, k, w) in all_candidates(c)? {
        if done.iter().any(|d| d.1 == k || d.1 == w) { continue; }
        if let Some(rows) = join_one(c, user, k, w, now)? { done.push((user, k, w, rows)); }
    }
    Ok(done)
}

/// The job: hourly, at every start, after a completed ledger sync and after a balance read of a user with a standing
/// (`sync::jobs`). The copies first (local, cheap), then the proved pairs (`merge_phase`). Each candidate is its own
/// database unit (a stop lands between them); a join or a merge wakes its user's tracker and history at once.
/// `venues`: the pre-flight's (tests: mock hosts); None reads through the install's own (`LiveFactory::for_install`).
#[derive(Default)]
pub struct Copies { pub venues: Option<crate::venue::alpaca::LiveFactory> }
/// Time a pair's pre-flight may take in one run; a pair cut short goes to the back (`merge::TRIED`).
const PAIR_BUDGET: std::time::Duration = std::time::Duration::from_secs(180);
/// What a run leaves of its deadline unspent: no pair starts, no venue read leaves, inside it.
const RESERVE: std::time::Duration = std::time::Duration::from_secs(120);
impl crate::jobs::Job for Copies {
    fn spec(&self) -> crate::jobs::Spec {
        crate::jobs::Spec { name: JOB, scope: None, schedule: Some(crate::jobs::schedule::Schedule::EveryHours { every: 1, minute: 41 }),
                            jitter: crate::jobs::schedule::Jitter::NONE, retry: crate::jobs::Retry::None, deadline: crate::jobs::DEADLINE }
    }
    fn run<'a>(&'a self, cx: crate::jobs::Cx<'a>, _wakes: Vec<crate::jobs::Wake>) -> crate::jobs::JobFuture<'a> {
        Box::pin(async move {
            use crate::jobs::Outcome;
            let budget = std::time::Instant::now() + crate::jobs::DEADLINE.saturating_sub(RESERVE);
            let listed = match cx.db.run(|c, _| all_candidates(c).map_err(|e| e.to_string())).await { Ok(l) => l, Err(e) => return Outcome::Failed(e) };
            let mut joined: Vec<i64> = vec![];
            for (user, k, w) in listed {
                if joined.contains(&k) || joined.contains(&w) { continue; }
                let now = cx.clock.now();
                match cx.db.run(move |c, _| join_one(c, user, k, w, now).map_err(|e| format!("{e:?}"))).await {
                    Ok(Some(_)) => {
                        joined.push(k);
                        for job in [crate::tracker::jobs::TRACKER_LEDGER, crate::tracker::jobs::PORTFOLIO_BACKFILL] { cx.wakers.wake(job, Some(&user.to_string()), None); }
                    }
                    Ok(None) => {}
                    Err(e) => return Outcome::Failed(e),
                }
            }
            // A copy a merge makes joinable joins at the next run.
            let merged = match self.merge_phase(&cx, budget).await { Ok(n) => n, Err(e) => return Outcome::Failed(e) };
            if joined.is_empty() && merged == 0 { Outcome::NothingNew } else { Outcome::Done }
        })
    }
}

impl Copies {
    /// Every proved pair (`merge::auto_pairs`, least recently tried first), each stamped tried before any venue read: the
    /// pre-flight on a connection of its own, then `merge::auto_one`, then the after-commit work. A refusal writes nothing;
    /// one only the user can resolve is kept for Settings (`merge::block`), any other is tried again next run. Returns the
    /// merges made.
    async fn merge_phase(&self, cx: &crate::jobs::Cx<'_>, budget: std::time::Instant) -> Result<usize, String> {
        use crate::merge::{self, Auto, Preflight, Refusal};
        let pairs = cx.db.run(|c, _| merge::auto_pairs(c).map_err(|e| e.to_string())).await?;
        let mut merged = 0;
        for (user, d, s, tag) in pairs {
            // A pair that could not finish one venue read is left untried, at the front for the next run.
            if std::time::Instant::now() + crate::venue::http::TOTAL_TIMEOUT >= budget { break; }
            cx.db.run({ let now = cx.clock.now(); move |c, _| merge::stamp_tried(c, d, s, now) }).await?;
            let until = budget.min(std::time::Instant::now() + PAIR_BUDGET);
            // The reads planned on the job's connection; each venue read awaited here (a stopped run drops it and sends
            // nothing more), each record its own unit.
            let venues = self.venues.clone();
            let planned = cx.db.run(move |c, cipher| {
                let factory = venues.unwrap_or_else(|| crate::venue::alpaca::LiveFactory::for_install(c, cipher));
                merge::preflight_reads(c, cipher, &factory, d, s).map_err(|e| format!("{e:?}"))
            }).await?;
            let checked = match planned {
                Err(answer) => answer,
                Ok(reads) => {
                    let mut answer = Preflight::Clear;
                    for read in reads {
                        let open = std::time::Instant::now() + crate::venue::http::TOTAL_TIMEOUT > until;
                        let Some(terminal) = (if open { None } else { merge::read_terminal(&read, cx.clock.now()).await }) else { answer = Preflight::InFlight; break };
                        if !cx.db.run(move |c, _| merge::record_read(c, &read, terminal).map_err(|e| format!("{e:?}"))).await? { answer = Preflight::InFlight; break; }
                    }
                    answer
                }
            };
            // The time the Merge and what follows it are written at, read after the venue reads.
            let now = cx.clock.now();
            let block = |kind: &'static str, lines: Vec<String>| { let tag = tag.clone(); cx.db.run(move |c, _| merge::block(c, user, d, &tag, kind, &lines, now)) };
            match checked {
                Preflight::Clear => {}
                Preflight::InFlight => { cx.db.run(move |c, _| merge::unblock(c, d)).await?; continue; }
                Preflight::Unchecked(account, order) => { block("unchecked", vec![account, order]).await?; continue; }
            }
            let attempt = tag.clone();
            match cx.db.run(move |c, cipher| merge::auto_one(c, cipher, user, d, s, &attempt, now).map_err(|e| format!("{e:?}"))).await? {
                Auto::Merged { merged: done, wakes } => {
                    merged += 1;
                    for key in &done.deleted_keys { crate::venue::ibkr::forget(*key); }
                    cx.wakers.wake_engine();
                    for (key, ledger, balances) in wakes {
                        if ledger { cx.wakers.wake(crate::sync::jobs::LEDGER_SYNC, Some(&key.to_string()), None); }
                        if balances { cx.wakers.wake(crate::sync::jobs::BALANCE_SYNC, Some(&key.to_string()), None); }
                    }
                    for job in [crate::tracker::jobs::TRACKER_LEDGER, crate::tracker::jobs::PORTFOLIO_BACKFILL] { cx.wakers.wake(job, Some(&user.to_string()), None); }
                }
                Auto::Gone => { cx.db.run(move |c, _| merge::unblock(c, d)).await?; }
                Auto::Refused(Refusal::InFlight) => { cx.db.run(move |c, _| merge::unblock(c, d)).await?; }
                // The syncs the live check needs, each at most hourly per standing; a Binance ledger is read whole.
                Auto::Refused(Refusal::Stale(wake)) => {
                    let due = cx.db.run(move |c, _| {
                        merge::unblock(c, d)?;
                        let tx = crate::engine::model::immediate(c).map_err(|e| format!("{e:?}"))?;
                        let mut due = vec![];
                        for (job, key) in wake {
                            if !merge::wake_due(&tx, user, d, job, key, now)? { continue; }
                            if job == crate::sync::jobs::LEDGER_SYNC { crate::sync::binance_pairs::want_wide(&tx, key, now).map_err(|e| e.0)?; }
                            due.push((job, key));
                        }
                        tx.commit().map_err(|e| e.to_string())?;
                        Ok(due)
                    }).await?;
                    for (job, key) in due { cx.wakers.wake(job, Some(&key.to_string()), None); }
                }
                // KuCoin's routed orders: their bots asked again under the placing key (still live), committed apart from the
                // Merge, so a stopped bot's order is read again and the wait ends.
                Auto::Refused(Refusal::Routed(bots)) => {
                    cx.db.run(move |c, _| {
                        merge::unblock(c, d)?;
                        let tx = crate::engine::model::immediate(c).map_err(|e| format!("{e:?}"))?;
                        for bot in bots { merge::refresh_bot(&tx, bot, false).map_err(|e| format!("{e:?}"))?; }
                        tx.commit().map_err(|e| e.to_string())
                    }).await?;
                    cx.wakers.wake_engine();
                }
                Auto::Refused(Refusal::TradingKey(account)) => block("trading_key", vec![account.to_string()]).await?,
                Auto::Refused(Refusal::Unreadable(account)) => block("unreadable", vec![account.to_string()]).await?,
                Auto::Refused(Refusal::WithdrawalKeys(rules)) => block("withdrawal_keys", rules).await?,
                Auto::Refused(Refusal::Conflict(rows)) => block("conflict", rows).await?,
                Auto::Refused(Refusal::Db(e)) => return Err(format!("{e:?}")),
                // A check that could not complete is tried again; a bot the merged account could not run is the user's to fix.
                Auto::Guard(crate::engine::eligibility::Refusal::Failed(_)) => {}
                Auto::Guard(refusal) => block("guard", vec![refusal.reason()]).await?,
            }
        }
        Ok(merged)
    }
}
