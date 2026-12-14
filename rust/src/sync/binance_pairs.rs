//! Which pairs a Binance sync asks. Binance lists trades per pair only, 20 request weight each whether or not it has any,
//! from a limit every install on the IP shares; a held USDT or BTC makes ~1,000 pairs an account's. A spot trade changes the
//! balance of both its coins, so most runs (`Scope::Selective`) ask the pairs already traded, the bots' pairs and those whose
//! two coins both moved since the last whole read. What that cannot see (a new pair's round trip that leaves every balance as it
//! was) a wide read finds, every NIGHTS nights. The snapshot the runs compare with: `rust_sync.binance_pairs:<key>`.

use super::SyncError;
use crate::engine::model::CredentialVersion;
use chrono::{DateTime, Duration, Utc};
use rusqlite::{Connection, OptionalExtension};
use std::collections::{BTreeMap, BTreeSet};

/// A key is read wide once in so many nights.
const NIGHTS: i64 = 5;
/// The nightly sync's hour (`sync::jobs::LedgerSync`): a night begins with it, so a press before it is not the wide one.
const NIGHT_HOUR: i64 = 2;

/// How much a run asks. `Full`: the first import under a credential. `Wide`: every trading pair of a held coin, and what may
/// have traded and halted since the last one. `Narrow`: an order-woken run, the traded and the bots' pairs only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope { Full, Wide, Selective, Narrow }
impl Scope {
    /// Whether it read every pair a trade may be on (`LEDGER_SYNC_WIDE`).
    pub(crate) fn whole(self) -> bool { matches!(self, Self::Full | Self::Wide) }
}

/// What the last complete run that was not narrow saw. `rows_to`: the highest ledger row id before it read anything, so the
/// rows it stored itself are above it. `halted`: the symbols halted at every read since the last wide
/// one, that one included. `held`: every coin in spot at one of those reads. (An order-woken
/// run adds what it saw to those two and leaves the rest: it asked no pair the balances point at.)
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Snapshot {
    pub stamp: serde_json::Value, pub account: Option<i64>, pub rows_to: i64,
    pub balances: BTreeMap<String, String>, pub halted: BTreeSet<String>, pub held: BTreeSet<String>,
}
impl Snapshot {
    /// This snapshot with what a later read saw, none of them wide: halted at every one, held at any.
    pub(crate) fn seen(mut self, halted: &BTreeSet<String>, balances: &BTreeMap<String, String>) -> Self {
        self.halted.retain(|n| halted.contains(n));
        self.held.extend(balances.keys().cloned());
        self
    }
}

fn key(id: i64) -> String { format!("rust_sync.binance_pairs:{id}") }
fn wanted_key(id: i64) -> String { format!("rust_sync.binance_wide_wanted:{id}") }

/// The key's snapshot, if this credential and account wrote it and it reads.
pub(crate) fn snapshot(c: &Connection, id: i64, version: &CredentialVersion, account: Option<i64>) -> Result<Option<Snapshot>, SyncError> {
    Ok(crate::app_config::get_plain(c, &key(id)).map_err(SyncError)?.and_then(|text| serde_json::from_str::<Snapshot>(&text).ok())
        .filter(|s| s.account == account && crate::engine::model::stamp_current_for(&s.stamp, &version.cache_stamp()).is_fresh()))
}

/// The coins whose amount differs between two reads; one a read does not list is zero there.
pub(crate) fn moved(before: &BTreeMap<String, String>, now: &BTreeMap<String, String>) -> BTreeSet<String> {
    before.keys().chain(now.keys()).filter(|coin| before.get(*coin) != now.get(*coin)).cloned().collect()
}

/// Whether the key's wide night has come since its last wide read `last`. The credential's digest draws the night, so the keys
/// that share an IP take turns. By age alone: a wide read that failed stays due, and no wake can lose it.
pub fn due(version: &CredentialVersion, last: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    let stamp = version.cache_stamp();
    let phase = stamp["ciphertext_digest"].as_str().unwrap_or_default().bytes().map(i64::from).sum::<i64>() % NIGHTS;
    let turn = |t: DateTime<Utc>| ((t - Duration::hours(NIGHT_HOUR)).timestamp().div_euclid(86_400) + phase).div_euclid(NIGHTS);
    last.is_none_or(|last| turn(now) > turn(last))
}

/// A Merge needs a wide read that begins now or later: the key's next run is one. A request already waiting stands. Only a
/// Binance or Binance.US key has one.
pub fn want_wide(c: &Connection, id: i64, now: DateTime<Utc>) -> Result<(), SyncError> {
    let venue: Option<String> = c.query_row("SELECT e.type FROM api_keys k JOIN exchanges e ON e.id = k.exchange_id WHERE k.id = ?1", [id], |r| r.get(0)).optional()?.flatten();
    if !venue.is_some_and(|v| [crate::venue::binance::BINANCE, crate::venue::binance::BINANCE_US].contains(&v.as_str())) || wanted(c, id)?.is_some() { return Ok(()); }
    crate::app_config::set_plain(c, &wanted_key(id), &now.to_rfc3339(), now).map_err(SyncError)
}
pub(crate) fn wanted(c: &Connection, id: i64) -> Result<Option<DateTime<Utc>>, SyncError> {
    Ok(crate::app_config::get_plain(c, &wanted_key(id)).map_err(SyncError)?.map(|t| t.parse().unwrap_or(DateTime::<Utc>::MIN_UTC)))
}

/// In the transaction that completes a run which began at `began`: its snapshot, and for a whole read its record as one
/// (`LEDGER_SYNC_WIDE`, which Merge and the 2.x order recovery read) and the end of a request it answers.
pub(crate) fn complete(c: &Connection, id: i64, scope: Scope, snapshot: Option<&Snapshot>, began: DateTime<Utc>) -> Result<(), SyncError> {
    if let Some(s) = snapshot {
        crate::app_config::set_plain(c, &key(id), &serde_json::to_string(s).map_err(|e| SyncError(e.to_string()))?, began).map_err(SyncError)?;
    }
    if !scope.whole() { return Ok(()); }
    crate::jobs::state::record_success(c, super::jobs::LEDGER_SYNC_WIDE, Some(&id.to_string()), began).map_err(SyncError)?;
    if wanted(c, id)?.is_some_and(|t| t <= began) { crate::app_config::delete(c, &wanted_key(id)).map_err(SyncError)?; }
    Ok(())
}

/// The key's secrets changed: nothing read with the old ones is compared with.
pub(crate) fn forget(c: &Connection, id: i64) -> rusqlite::Result<()> {
    c.execute("DELETE FROM app_configs WHERE key IN (?1, ?2)", [key(id), wanted_key(id)]).map(drop)
}
