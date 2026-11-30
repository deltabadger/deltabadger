//! Never two engines on one install.
//! - One lifetime lock: flock on `<primary dir>/.engine.lock`. Every 2.x process from the floor
//!   release on holds it SHARED; Rust holds it EXCLUSIVE from
//!   before it reads or writes any database until it exits. A paused process keeps its lock.
//! - 2.x releases older than the floor do not take it, so a Solid Queue heartbeat under 120 s old
//!   also refuses. That only catches a running one; against those the guarantee stays external
//!   (one container per instance).
//! - The handover row app_configs['engine_lease'] says who last owned the install. 2.x refuses to boot
//!   while it says "rust", i.e. until `deltabadger handback` has run.
use crate::codec::{format_time, parse_time};
use crate::crypto::Cipher;
use crate::store::Paths;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use std::fs::{File, OpenOptions};

pub const KEY: &str = "engine_lease";
const V2_ALIVE_WITHIN_SECONDS: i64 = 120;

#[derive(Debug)]
pub enum LeaseError {
    Locked,
    V2Alive { seconds_ago: i64 },
    Unreadable,
    BinanceIdentityWritten,
    Sqlite(rusqlite::Error),
    Io(std::io::Error),
}
impl From<rusqlite::Error> for LeaseError { fn from(e: rusqlite::Error) -> Self { Self::Sqlite(e) } }
impl From<std::io::Error> for LeaseError { fn from(e: std::io::Error) -> Self { Self::Io(e) } }

#[derive(Debug)]
pub enum Claim {
    FromV2,
    AfterHandback,
    AfterCrash,
}

/// Proof that this process holds the exclusive engine lock. A clone is the same lock: `serve` keeps one until the
/// process exits, after the engine that owned the first has returned. The lock is released when the last clone drops.
#[derive(Clone)]
pub struct EngineLock {
    _file: std::sync::Arc<File>,
}

pub fn lock(paths: &Paths, now: DateTime<Utc>) -> Result<EngineLock, LeaseError> {
    let path = paths.lock_file();
    if let Some(dir) = path.parent() { std::fs::create_dir_all(dir)?; }
    // Read-only when it exists: under Docker the 2.x entrypoint may have created it as root (0644),
    // and flock needs no write access. Create it only when missing.
    let file = match File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => OpenOptions::new().write(true).create(true).truncate(false).open(&path)?,
        Err(e) => return Err(e.into()),
    };
    file.try_lock().map_err(|e| match e {
        std::fs::TryLockError::WouldBlock => LeaseError::Locked,
        std::fs::TryLockError::Error(io) => LeaseError::Io(io),
    })?;

    if paths.queue.exists() {
        let q = Connection::open_with_flags(&paths.queue, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let has_table: bool = q.query_row("SELECT count(*) FROM sqlite_master WHERE name = 'solid_queue_processes'", [], |r| r.get::<_, i64>(0))? > 0;
        if has_table {
            let latest: Option<String> = q.query_row("SELECT max(last_heartbeat_at) FROM solid_queue_processes", [], |r| r.get(0))?;
            if let Some(at) = latest.as_deref().and_then(|s| parse_time(s).ok()) {
                let ago = (now - at).num_seconds();
                if ago < V2_ALIVE_WITHIN_SECONDS { return Err(LeaseError::V2Alive { seconds_ago: ago }); }
            }
        }
    }
    let file = std::sync::Arc::new(file);
    HELD.lock().unwrap_or_else(|e| e.into_inner()).push(std::sync::Arc::downgrade(&file));
    Ok(EngineLock { _file: file })
}

/// `run` and `serve` (PLAN-B2 R1, r1.13): a 2.x heartbeat under 120 s old is, in 3.0, most likely a 2.x container that
/// was just stopped, so they wait it out once and then check again exactly as `lock` does. `lock` has dropped its file,
/// and with it the flock, before it returns V2Alive, so nothing is held during `wait(seconds_ago, wait_seconds)`
/// (at most 121 s). A heartbeat in the future (clock skew), a second V2Alive, or any other error is returned as is.
pub async fn lock_waiting_once<F: std::future::Future<Output = ()>>(paths: &Paths, now: impl Fn() -> DateTime<Utc>,
                                                                   wait: impl FnOnce(i64, u64) -> F) -> Result<EngineLock, LeaseError> {
    match lock(paths, now()) {
        Err(LeaseError::V2Alive { seconds_ago }) if (0..V2_ALIVE_WITHIN_SECONDS).contains(&seconds_ago) => {
            wait(seconds_ago, (V2_ALIVE_WITHIN_SECONDS - seconds_ago + 1) as u64).await;
            lock(paths, now())
        }
        other => other,
    }
}

/// `deltabadger export` (PLAN-B4b §2, D-EXPORT-FLOCK): the engine flock on an existing lock file, opened read-only and
/// held while the returned file lives. An absent file is never created: every engine and every 2.x from the floor on
/// creates it before locking it, so absent means nobody holds it (None). Held by anyone: Locked. No heartbeat check.
pub fn flock_existing(path: &std::path::Path) -> Result<Option<File>, LeaseError> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    file.try_lock().map_err(|e| match e {
        std::fs::TryLockError::WouldBlock => LeaseError::Locked,
        std::fs::TryLockError::Error(io) => LeaseError::Io(io),
    })?;
    Ok(Some(file))
}

/// Every engine lock this process took, for `release_all`.
static HELD: std::sync::Mutex<Vec<std::sync::Weak<File>>> = std::sync::Mutex::new(Vec::new());

/// Gives up every engine lock this process still holds, for a process that will never touch the install again but does
/// not exit yet: `serve` showing its refusal page (web::refused) before it has claimed anything. The handles stay open;
/// only the flock goes, so 2.x or another engine may start on the install.
pub fn release_all() {
    for file in HELD.lock().unwrap_or_else(|e| e.into_inner()).drain(..).filter_map(|f| f.upgrade()) { let _ = file.unlock(); }
}

pub fn read(primary: &Connection, cipher: &Cipher) -> Result<Option<Value>, LeaseError> {
    let raw: Option<String> = primary.query_row("SELECT value FROM app_configs WHERE key = ?1", [KEY], |r| r.get(0)).optional()?;
    raw.map(|r| {
        cipher.decrypt(&r).ok()
            .and_then(|p| serde_json::from_str::<Value>(&p).ok())
            .filter(|v| v.get("engine").and_then(Value::as_str).is_some())
            .ok_or(LeaseError::Unreadable)
    }).transpose()
}

/// When this engine last handed the install back (`handover::hand_back_since`, in the handback's transaction) and last
/// began an ownership (`claim`, with the lease row). Plain `app_configs` rows: `check` reads them without keys
/// (engine::staleness), and 2.x never reads them (its adoption deletes only `engine_lease`).
pub const HANDED_BACK_AT: &str = "rust_handed_back_at";
pub const TAKEN_OVER_AT: &str = "rust_taken_over_at";

fn upsert(primary: &Connection, key: &str, value: &str, now: DateTime<Utc>) -> Result<(), LeaseError> {
    primary.execute(
        "INSERT INTO app_configs (key, value, created_at, updated_at) VALUES (?1, ?2, ?3, ?3) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        (key, value, format_time(now)))?;
    Ok(())
}

fn write(primary: &Connection, cipher: &Cipher, value: &Value, now: DateTime<Utc>) -> Result<(), LeaseError> {
    upsert(primary, KEY, &cipher.encrypt(&value.to_string()), now)
}

/// A plain `app_configs` time (HANDED_BACK_AT, TAKEN_OVER_AT); unparseable reads as absent.
pub fn plain_at(c: &Connection, key: &str) -> Result<Option<DateTime<Utc>>, LeaseError> {
    let raw: Option<Option<String>> = c.query_row("SELECT value FROM app_configs WHERE key = ?1", [key], |r| r.get(0)).optional()?;
    Ok(raw.flatten().and_then(|t| t.parse().ok()))
}

/// The marker of an install this engine created (store::bootstrap), plain and never deleted: `handback` refuses on it
/// (PLAN-B1 r2.1), since there is no earlier version to hand it back to.
pub const CREATED_AT: &str = "rust_created_at";

fn owned(version: &str, now: DateTime<Utc>) -> Value { json!({ "engine": "rust", "version": version, "since": now.to_rfc3339() }) }

/// A new install's ownership, in store::bootstrap's transaction (PLAN-B1 r1.1): the lease row and TAKEN_OVER_AT as a new
/// ownership writes them, and CREATED_AT. 2.x refuses to boot on the file from its first commit, and the first `claim`
/// is AfterCrash, continuing this ownership without a new TAKEN_OVER_AT.
pub fn begin_created(_proof: &EngineLock, primary: &Connection, cipher: &Cipher, version: &str, now: DateTime<Utc>) -> Result<(), LeaseError> {
    let at = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    write(primary, cipher, &owned(version, now), now)?;
    upsert(primary, TAKEN_OVER_AT, &at, now)?;
    upsert(primary, CREATED_AT, &at, now)
}

/// Two statements, so the takeover runs it inside its own transaction (handover::take_over): the lease row and the end of
/// 2.x's ownership window commit together, and a crash can never leave that window open.
pub fn claim(_proof: &EngineLock, primary: &Connection, cipher: &Cipher, version: &str, now: DateTime<Utc>) -> Result<Claim, LeaseError> {
    let from = match read(primary, cipher)? {
        None => Claim::FromV2,
        Some(v) if v["engine"] == "rust" => Claim::AfterCrash,
        Some(v) if v["released_by"] == "rust" && v["handed_back"] == true => Claim::AfterHandback,
        Some(_) => Claim::FromV2, // `none` written by a 2.x-side tool: 2.x owned it last
    };
    write(primary, cipher, &owned(version, now), now)?;
    // A new ownership closes 2.x's window. A restart after a crash continues this engine's own, unless the window it would
    // close is still open (a claim by a build that did not stamp).
    let new_ownership = match from {
        Claim::FromV2 | Claim::AfterHandback => true,
        Claim::AfterCrash => match plain_at(primary, HANDED_BACK_AT)? {
            Some(back) => plain_at(primary, TAKEN_OVER_AT)?.is_none_or(|taken| taken < back),
            None => false,
        },
    };
    if new_ownership {
        upsert(primary, TAKEN_OVER_AT, &now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true), now)?;
        // A17-4: 2.x rewrote `indices` rows in place while it owned the install, so no ranking attested before survives.
        // The table exists wherever Rust's migrations ran; a claim on an unmigrated copy (a parity scratch) has none.
        let ranked: bool = primary.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'rust_index_rankings')", [], |r| r.get(0))?;
        if ranked { primary.execute("DELETE FROM rust_index_rankings", [])?; }
        // With no ranking left, the provider's index catalogue is not synced either: the Index view waits for its next
        // full sync (jobs::categories::READY, FIRST_PASS).
        primary.execute("DELETE FROM app_configs WHERE key IN ('rust_job.indices_ready', 'rust_job.indices_first_pass')", [])?;
        // Index groups (rust_bot_group_members): that a group's rows are this engine's composition (`composed`) is
        // forgotten, as the marker below is; the rows stay as the members' seats (`index::incumbents` reads them with the
        // flat row's ticker), as a legacy index bot keeps its `in_index` rows (PLAN index-as-ingredient slice 4a). The
        // start's conversion seeds them before this claim.
        let grouped: bool = primary.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'rust_bot_group_members')", [], |r| r.get(0))?;
        if grouped { primary.execute("UPDATE rust_bot_group_members SET composed = 0 WHERE composed <> 0", [])?; }
        // A17-4 r18: 2.x may have changed any bot's membership while it owned the install, so no composition marker
        // (engine::index::COMPOSED_KEY) survives either. Retirements (rust_index_retired) do.
        // Nor the grouped composition's (engine::composition::COMPOSED_OF_KEY): its provenance went above.
        primary.execute("UPDATE bots SET transient_data = json_remove(transient_data, '$.rust_composed_index', '$.rust_composed_of') \
                         WHERE json_valid(transient_data) AND (json_type(transient_data, '$.rust_composed_index') IS NOT NULL \
                         OR json_type(transient_data, '$.rust_composed_of') IS NOT NULL)", [])?;
    }
    Ok(from)
}

/// The engine calls this inside the same transaction that leaves every working bot `scheduled`.
pub fn hand_back(_proof: &EngineLock, primary: &Connection, cipher: &Cipher, now: DateTime<Utc>) -> Result<(), LeaseError> {
    if primary.is_autocommit() {
        let tx=rusqlite::Transaction::new_unchecked(primary,rusqlite::TransactionBehavior::Immediate)?;
        hand_back(_proof,&tx,cipher,now)?;tx.commit()?;return Ok(());
    }
    if crate::sync::binance_writer::written(primary)? {return Err(LeaseError::BinanceIdentityWritten)}
    write(primary, cipher, &json!({ "engine": "none", "released_by": "rust", "handed_back": true, "at": now.to_rfc3339() }), now)
}
