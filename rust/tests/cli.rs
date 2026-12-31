mod common;
use common::seed::{self, BotSpec};
use std::io::BufRead;
use std::path::Path;
use std::process::{Command, Stdio};

fn cli(dir: &Path, args: &[&str]) -> Command {
    if args.first().is_some_and(|arg| ["run", "serve"].contains(arg)) && dir.join("production.sqlite3").exists() { quiet_venue_jobs(dir) }
    bare(dir, args)
}

/// These process tests exercise takeover/reference jobs, not Alpaca. Keep newly registered venue jobs
/// outside their short lifetime; their network behavior is tested through sync's scripted factory.
fn quiet_venue_jobs(dir: &Path) {
    {
        let c = rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
        if let Ok(mut stmt) = c.prepare("SELECT id FROM api_keys") {
            for key in stmt.query_map([], |r| r.get::<_,i64>(0)).unwrap() {
                let scope=key.unwrap().to_string();
                for job in ["ledger_sync", "balance_sync"] {
                    // A serve already holding this install answers the command with a refusal, so the seed is moot; its
                    // engine keeps the database, and the write is refused at once.
                    if let Err(e) = deltabadger::jobs::state::record_success(&c,job,Some(&scope),chrono::Utc::now()) {
                        assert!(e.contains("database is locked"), "{e}");
                    }
                }
            }
        };
    }
}

/// `cli` without quiet_venue_jobs' write, for tests that compare the install's state across starts.
fn bare(dir: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_deltabadger"));
    c.args(args).env("STORAGE_DIR", dir).env("SECRET_KEY_BASE", "engine-test-secret")
        .env("IBKR_CATALOGUE_URL", "off") // no public snapshot fetch from a process test
        .env_remove("DATABASE_URL").env_remove("ACTIVE_RECORD_ENCRYPTION_PRIMARY_KEY").env_remove("ACTIVE_RECORD_ENCRYPTION_KEY_DERIVATION_SALT");
    c
}
fn lease_of(dir: &Path) -> Option<serde_json::Value> {
    deltabadger::lease::read(&rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap(), &seed::cipher()).unwrap()
}
fn stderr(out: &std::process::Output) -> String { String::from_utf8_lossy(&out.stderr).to_string() }

#[test]
fn resolve_placement_refuses_a_database_url_before_touching_any_database() {
    for var in ["DATABASE_URL", "PRIMARY_DATABASE_URL", "QUEUE_DATABASE_URL"] {
        let dir = tempfile::tempdir().unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_deltabadger"))
            .args(["resolve-placement", "1", "--not-placed"])
            .env("STORAGE_DIR", dir.path())
            .env(var, "sqlite3:/elsewhere.sqlite3")
            .output()
            .unwrap();
        assert!(!out.status.success(), "{var}: must exit non-zero");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(var) && err.contains("*_DATABASE_PATH"), "{var}: unclear message: {err}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "{var}: no lock or database file may be created");
    }
}

#[test]
fn run_and_handback_refuse_a_database_url_and_a_missing_secret_before_touching_anything() {
    for cmd in ["run", "handback"] {
        let dir = tempfile::tempdir().unwrap();
        let out = cli(dir.path(), &[cmd]).env("QUEUE_DATABASE_URL", "sqlite3:/elsewhere.sqlite3").output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{cmd}");
        assert!(stderr(&out).contains("QUEUE_DATABASE_URL"), "{cmd}: {}", stderr(&out));
        let out = cli(dir.path(), &[cmd]).env_remove("SECRET_KEY_BASE").output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{cmd}");
        assert!(stderr(&out).contains("SECRET_KEY_BASE"), "{cmd}: {}", stderr(&out));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "{cmd}: no lock or database file may be created");
    }
}

#[test]
fn run_refuses_a_key_no_secret_reads_and_claims_nothing() {
    // A working bot without a key is set aside (tests/set_aside.rs, and serve below); one whose key no secret reads is not.
    let (dir, o, s) = common::install_alpaca();
    seed::insert_bot(&o.primary, &s, &BotSpec::weekly(60.0, "2026-09-01 10:00:00"));
    drop(o);
    // A key no secret reads is a wrong secret: refused before preflight (PLAN-B2 r2.4), with C9.
    let out = cli(dir.path(), &["run"]).env("SECRET_KEY_BASE", "another-instance").output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains(WRONG_SECRET), "{}", stderr(&out));
    assert!(lease_of(dir.path()).is_none());
}

#[test]
fn run_refuses_a_stopped_bot_whose_orders_it_could_not_poll() {
    // Stopped bots are not "eligible", but the loop still polls their outstanding orders: preflight checks them too.
    let open = |c: &rusqlite::Connection, s: &seed::Seeded, bot: i64| seed::insert_tx(c, s, bot, &seed::TxSpec { status: 0, external_status: Some(1),
        external_id: Some("OPEN-STOPPED".into()), order_type: 1, amount: Some("0.001"), quote_amount: None, price: Some("50000"),
        quote_amount_exec: Some("0"), amount_exec: Some("0"), created_at: "2026-09-01 10:00:01".into() });

    let (dir, o, s) = common::install(); // Kraken
    let bot = seed::insert_bot(&o.primary, &s, &BotSpec { status: 2, ..BotSpec::weekly(60.0, "2026-09-01 10:00:00") });
    open(&o.primary, &s, bot);
    o.primary.execute("DELETE FROM api_keys", []).unwrap();
    drop(o);
    let out = cli(dir.path(), &["run"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains(&format!("bot {bot}: no Kraken API key")), "support's line: {}", stderr(&out));
    assert!(stderr(&out).contains(&format!("Bot {bot}: It has open orders, and there's no Kraken API key to look after them.")), "C6: {}", stderr(&out));
    assert!(lease_of(dir.path()).is_none());
}

#[test]
fn run_takes_over_and_stops_cleanly_on_sigterm_then_handback_returns_the_install() {
    let (dir, o, s) = common::install_alpaca();
    // Not due for decades: the loop takes over and idles without calling Alpaca.
    seed::insert_bot(&o.primary, &s, &BotSpec::weekly(60.0, "2099-01-01 00:00:00"));
    drop(o);
    let mut child = cli(dir.path(), &["run"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
    assert!(lines.next().expect("a log line").unwrap().contains("Saved a copy of your data to"), "C5a comes first");
    let took = lines.next().expect("a log line").unwrap();
    assert!(took.contains("took over"), "{took}");
    let running = lines.next().expect("a log line").unwrap();
    assert!(running.contains("running"), "{running}"); // signal handlers are registered before this line
    assert_eq!(lease_of(dir.path()).unwrap()["engine"], "rust");
    assert!(Command::new("kill").args(["-TERM", &child.id().to_string()]).status().unwrap().success());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() { break s; }
        assert!(std::time::Instant::now() < deadline, "run did not exit on SIGTERM");
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(0));
    let before = files_of(dir.path());
    let wrong = cli(dir.path(), &["handback"]).env("SECRET_KEY_BASE", "another-instance").output().unwrap();
    assert_eq!(wrong.status.code(), Some(1), "a wrong secret is refused before anything is written");
    assert!(stderr(&wrong).contains(WRONG_SECRET), "{}", stderr(&wrong));
    assert_eq!(files_of(dir.path()), before, "the lease row is untouched and still Rust's");
    let out = cli(dir.path(), &["handback"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    // C8: an operator command, so it names the release to start.
    assert!(String::from_utf8_lossy(&out.stdout).contains("handed back: 1 bot(s) scheduled. You can start Deltabadger 2.70.21 now.\n"), "{}", String::from_utf8_lossy(&out.stdout));
    let row = lease_of(dir.path()).unwrap();
    assert_eq!((row["engine"].as_str(), row["handed_back"].as_bool()), (Some("none"), Some(true)));
}

#[test]
fn check_names_each_bot_it_would_stop_and_its_reason() {
    let (dir, o, s) = common::install_alpaca();
    let id = seed::insert_bot(&o.primary, &s, &BotSpec::weekly(60.0, "2026-09-01 10:00:00").with("future_price_drop_limited", serde_json::json!(true)));
    drop(o);
    let out = cli(dir.path(), &["check"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(said.contains(&format!("\nBot {id} will be stopped at the next start: It uses a setting that isn't supported on this bot yet. Check its settings, then start the bot again.\n")), "{said}");
    assert!(said.contains("ready: 0 bot(s) this engine can run"), "{said}");
}

fn free_port() -> u16 { std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port() }

/// GET /up; `None` when nothing listens.
fn http_up(port: u16) -> Option<String> {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).ok()?;
    write!(stream, "GET /up HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").ok()?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).ok()?;
    Some(answer)
}

/// A child process killed when the test ends, passed or failed: a failing assertion must not leave a server running.
struct Running(std::process::Child);
impl Drop for Running {
    fn drop(&mut self) { let _ = self.0.kill(); let _ = self.0.wait(); }
}

/// Runs `cmd` to its end. One still running after 20 s is killed and fails the test: it should have refused.
fn finished(cmd: &mut Command) -> std::process::Output {
    use std::io::Read;
    let mut child = Running(cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while child.0.try_wait().unwrap().is_none() {
        assert!(std::time::Instant::now() < deadline, "still running after 20 s: it should have refused");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let mut out = std::process::Output { status: child.0.wait().unwrap(), stdout: vec![], stderr: vec![] };
    child.0.stderr.take().unwrap().read_to_end(&mut out.stderr).unwrap();
    out
}

#[test]
fn serve_takes_the_install_over_holds_the_one_lock_until_sigterm_stops_both_then_handback_returns_it() {
    let (dir, o, s) = common::install_alpaca(); // seeds an admin user
    seed::insert_bot(&o.primary, &s, &BotSpec::weekly(60.0, "2099-01-01 00:00:00")); // never due: no call to Alpaca
    drop(o);
    let port = free_port();
    let mut child = Running(cli(dir.path(), &["serve"]).env("PORT", port.to_string()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    let stdout = child.0.stdout.take().unwrap();
    std::thread::spawn(move || for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) { let _ = tx.send(line); });
    let next = || rx.recv_timeout(std::time::Duration::from_secs(20)).expect("a log line within 20 s");
    assert!(next().contains("Saved a copy of your data to"), "C5a comes first");
    let took = next();
    assert!(took.contains("took over"), "{took}");
    let running = next();
    assert!(running.contains("running") && running.contains(&format!("port {port}")), "{running}"); // signal handlers are registered before this line
    assert!(http_up(port).is_some_and(|a| a.starts_with("HTTP/1.1 200")), "the web answers in the same process");
    assert_eq!(lease_of(dir.path()).unwrap()["engine"], "rust", "serve claimed the install, as run does");
    for cmd in ["check", "run", "handback", "serve"] {
        let out = cli(dir.path(), &[cmd]).env("PORT", free_port().to_string()).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{cmd}");
        assert!(stderr(&out).contains("another Deltabadger engine is running"), "{cmd}: {}", stderr(&out));
    }
    assert_eq!(lease_of(dir.path()).unwrap()["engine"], "rust", "a refused handback wrote nothing");

    assert!(Command::new("kill").args(["-TERM", &child.0.id().to_string()]).status().unwrap().success());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let status = loop {
        if let Some(s) = child.0.try_wait().unwrap() { break s; }
        assert!(std::time::Instant::now() < deadline, "serve did not exit on SIGTERM");
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(0));
    assert!(http_up(port).is_none(), "the web stopped with the engine");
    assert_eq!(lease_of(dir.path()).unwrap()["engine"], "rust", "stopping serve is not a handback");
    let out = cli(dir.path(), &["handback"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let row = lease_of(dir.path()).unwrap();
    assert_eq!((row["engine"].as_str(), row["handed_back"].as_bool()), (Some("none"), Some(true)));
}

/// A refused `serve` (PLAN-B2 r1.0): what it printed, the page's answer for `/`, `/health-check`, `/up` and
/// `/ui-ready`, and its exit status once SIGTERM stops it. While the page is up the install's engine lock is free.
struct Refused { stderr: String, page: String, health: String, up: String, ready: String, lock_free: bool, writable: bool, status: Option<i32> }

fn refused(dir: &Path, cmd: &mut Command) -> Refused {
    use std::io::Read;
    let port = free_port();
    let mut child = Running(cmd.env("PORT", port.to_string()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let ready = loop {
        if let Some(answer) = http_get(port, "/ui-ready") { break answer; }
        assert!(child.0.try_wait().unwrap().is_none(), "serve exited instead of showing the refusal page");
        assert!(std::time::Instant::now() < deadline, "no refusal page after 20 s");
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let (page, health, up) = (http_get(port, "/").unwrap(), http_get(port, "/health-check").unwrap(), http_get(port, "/up").unwrap());
    let lock_free = std::fs::File::open(dir.join(".engine.lock")).unwrap().try_lock().is_ok();
    // No write transaction left open behind the page: another process can write the install.
    let writable = rusqlite::Connection::open(dir.join("production.sqlite3")).is_ok_and(|c| c.execute_batch("BEGIN IMMEDIATE; ROLLBACK;").is_ok());
    // A client that sent half a request and keeps the socket open must not hold the stop (at most 5 s).
    let mut half = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    std::io::Write::write_all(&mut half, b"GET / HTTP/1.1\r\nHost: loc").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    let stopping = std::time::Instant::now();
    assert!(Command::new("kill").args(["-TERM", &child.0.id().to_string()]).status().unwrap().success());
    while child.0.try_wait().unwrap().is_none() {
        assert!(std::time::Instant::now() < deadline + std::time::Duration::from_secs(20), "the refusal page did not stop on SIGTERM");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(stopping.elapsed() < std::time::Duration::from_secs(10), "a half-sent request held the stop for {:?}", stopping.elapsed());
    drop(half);
    let mut stderr = String::new();
    child.0.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
    Refused { stderr, page, health, up, ready, lock_free, writable, status: child.0.wait().unwrap().code() }
}

fn http_get(port: u16, path: &str) -> Option<String> {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).ok()?;
    write!(stream, "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").ok()?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).ok()?;
    Some(answer)
}

/// Every file of the install, byte for byte. Not writes: the lock file, the -shm index any open of a WAL database makes
/// (no data), and an empty -wal.
fn files_of(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let incidental = |p: &Path| p.ends_with(".engine.lock") || p.extension().is_some_and(|e| e == "sqlite3-shm")
        || (p.extension().is_some_and(|e| e == "sqlite3-wal") && p.metadata().is_ok_and(|m| m.len() == 0));
    std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).filter(|p| p.is_file() && !incidental(p))
        .map(|p| (p.file_name().unwrap().to_string_lossy().into_owned(), std::fs::read(&p).unwrap())).collect()
}

#[test]
fn serve_refusals_come_before_the_claim() {
    // What the engine cannot set aside (PLAN-B2 R4): a working Kraken bot with an open order and no key to poll it. The
    // refusal page says why in C6; nothing is claimed.
    let (dir, o, s) = common::install();
    let bot = seed::insert_bot(&o.primary, &s, &BotSpec::weekly(60.0, "2026-09-01 10:00:00"));
    open_order(&o.primary, &s, bot);
    o.primary.execute("DELETE FROM api_keys", []).unwrap();
    drop(o);
    let r = refused(dir.path(), &mut cli(dir.path(), &["serve"]));
    assert_eq!(r.status, Some(0), "stopped as asked");
    let line = format!("Bot {bot}: It has open orders, and there&#39;s no Kraken API key to look after them.");
    assert!(r.stderr.contains(&format!("bot {bot}: no Kraken API key")), "{}", r.stderr);
    assert!(r.page.starts_with("HTTP/1.1 503") && r.page.contains(&line) && r.page.contains("didn't start"), "{}", r.page);
    assert!(!r.page.contains(&format!("bot {bot}: no Kraken API key")), "support's line stays off the page");
    assert!(r.writable, "the early check's transaction rolled back before the page");
    assert!(lease_of(dir.path()).is_none(), "nothing claimed");

    // What the web refuses: a port already taken.
    let (dir, o, _) = common::install_alpaca();
    drop(o);
    let taken = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let out = finished(cli(dir.path(), &["serve"]).env("PORT", taken.local_addr().unwrap().port().to_string()));
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("cannot listen on port"), "{}", stderr(&out));
    assert!(lease_of(dir.path()).is_none(), "nothing claimed");
}

/// Starts `serve` and reads its log until it runs; then stops it. Returns the log.
fn serve_until_running(dir: &Path) -> Vec<String> {
    let (mut child, rx) = spawn_logged(bare(dir, &["serve"]).env("PORT", free_port().to_string()));
    let mut lines = vec![];
    while let Ok(line) = rx.recv_timeout(std::time::Duration::from_secs(30)) {
        let running = line.contains("running");
        lines.push(line);
        if running { break; }
    }
    assert!(lines.last().is_some_and(|l| l.contains("running")), "serve did not start: {lines:?}");
    assert!(Command::new("kill").args(["-TERM", &child.0.id().to_string()]).status().unwrap().success());
    assert_eq!(exited(&mut child, std::time::Duration::from_secs(20)).code(), Some(0));
    lines
}

/// PLAN-B2 R3, r1.9, r1.4 (B2-5): on a 2.x install, `check` names each bot `serve` will stop and writes nothing; `serve`
/// then stops exactly those, with the same reasons, stops the withdrawal rule, and runs the rest. A later start (lease
/// `rust`) sets aside a bot that became refused, and a working bot whose key is gone, instead of refusing.
#[test]
fn check_says_what_serve_then_sets_aside_and_every_start_sets_aside_what_it_refuses() {
    let dir = common::v2_install_unmigrated();
    let c = rusqlite::Connection::open(dir.path().join(DATABASES[0])).unwrap();
    let s = seed::seed_kraken(&c, &seed::cipher());
    let spec = || BotSpec::weekly(60.0, "2099-01-01 00:00:00");
    let healthy = seed::insert_bot(&c, &s, &spec());
    let later = seed::insert_bot(&c, &s, &spec());
    let feature = seed::insert_bot(&c, &s, &spec().with("future_price_drop_limited", serde_json::json!(true)));
    let flip = seed::insert_bot(&c, &s, &spec().with("price_limited", serde_json::json!(true)).with("price_limit_action", serde_json::json!("start_selling"))
        .with("sell_interval", serde_json::json!("nonsense")));
    c.execute("INSERT INTO exchanges (type, name, created_at, updated_at) VALUES ('Exchanges::Bitrue', 'Bitrue', '2026-01-01', '2026-01-01')", []).unwrap();
    c.execute("INSERT INTO rules (type, status, user_id, exchange_id, settings, created_at, updated_at) VALUES ('Rules::Withdrawal', 1, ?1, last_insert_rowid(), '{}', '2026-01-01', '2026-01-01')", [s.user_id]).unwrap();
    let rule = c.last_insert_rowid();
    quiet_venue_jobs(dir.path());
    drop(c);
    // A connection per use: one opened before serve turned the file to WAL must not write after it.
    let db = || rusqlite::Connection::open(dir.path().join(DATABASES[0])).unwrap();
    let status = |bot: i64| db().query_row("SELECT status FROM bots WHERE id = ?1", [bot], |r| r.get::<_, i64>(0)).unwrap();

    let before = files_of(dir.path());
    let checked = bare(dir.path(), &["check"]).output().unwrap();
    assert_eq!(checked.status.code(), Some(0), "{}", stderr(&checked));
    assert_eq!(files_of(dir.path()), before, "check writes nothing");
    let would: Vec<String> = String::from_utf8_lossy(&checked.stdout).lines().filter(|l| l.contains("will be stopped at the next start")).map(str::to_string).collect();
    assert_eq!(would.len(), 2, "{would:?}");

    let said = serve_until_running(dir.path());
    let stopped: Vec<String> = said.iter().filter_map(|l| l.split_once(" stopped Bot ").map(|(_, rest)| format!("Bot {rest}"))).collect();
    let expected: Vec<String> = would.iter().map(|l| l.replace(" will be stopped at the next start:", ":")).collect();
    assert_eq!(stopped, expected, "serve stops what check said, in its words: {said:?}");
    assert!(said.iter().any(|l| l.contains(&format!("stopped rule {rule}"))), "{said:?}");
    assert_eq!([healthy, later, feature, flip].map(status), [1, 1, 2, 2]);
    assert_eq!(db().query_row("SELECT status FROM rules WHERE id = ?1", [rule], |r| r.get::<_, i64>(0)).unwrap(), 2);
    assert_eq!(lease_of(dir.path()).unwrap()["engine"], "rust");

    // A restart on an install the engine owns: a newly refused bot is set aside, not the whole install refused.
    db().execute("UPDATE bots SET settings = json_set(settings, '$.future_price_drop_limited', json('true')) WHERE id = ?1", [healthy]).unwrap();
    let said = serve_until_running(dir.path());
    assert!(said.iter().any(|l| l.contains(&format!("stopped Bot {healthy}: It uses a setting"))), "{said:?}");
    assert_eq!([healthy, later].map(status), [2, 1]);
    // And a working bot whose key is gone.
    db().execute("DELETE FROM api_keys", []).unwrap();
    let said = serve_until_running(dir.path());
    assert!(said.iter().any(|l| l.contains(&format!("stopped Bot {later}: There's no Kraken API key. Add your key in Settings, then start the bot again."))), "{said:?}");
    assert_eq!(status(later), 2);
    // On an install the engine owns, `check` reads it as the start does: a flip target is checked per tick and by the guard,
    // not at a restart (R2, r1.8), so `check` names no stop that `serve` would not make.
    db().execute("UPDATE bots SET settings = json_set(settings, '$.price_limited', json('true'), '$.price_limit_action', 'start_selling', '$.sell_interval', 'nonsense'), \
                  status = 1 WHERE id = ?1", [later]).unwrap();
    db().execute("UPDATE bots SET settings = json_remove(settings, '$.future_price_drop_limited'), status = 1 WHERE id = ?1", [healthy]).unwrap();
    let checked = bare(dir.path(), &["check"]).env("SECRET_KEY_BASE", "engine-test-secret").output().unwrap();
    let said = String::from_utf8_lossy(&checked.stdout);
    assert!(said.contains(&format!("Bot {later} will be stopped")) && !said.contains("When the price condition is met"), "the key, not the flip: {said}");
}

/// `run` and `serve` with the mail sender as a service of the supervisor, as processes: what a bot is owed goes out
/// through the SMTP server the environment names, the marker goes only once the server took the mail, and no credential
/// is sent in the clear or printed.
#[test]
fn run_and_serve_send_the_mail_a_bot_is_owed_and_neither_send_nor_print_a_credential_in_the_clear() {
    use common::smtp::{self, Behaviour};
    use deltabadger::engine::notice;
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    for command in ["run", "serve"] {
        let (dir, o, s) = common::install_alpaca();
        // Not due for decades: the engine idles, the mail does not wait for a tick.
        let bot = seed::insert_bot(&o.primary, &s, &BotSpec::weekly(60.0, "2099-01-01 00:00:00"));
        o.primary.execute("UPDATE bots SET label = 'Weekly BTC', transient_data = json_set(transient_data, ?1, json(?2)) WHERE id = ?3",
                          (format!("$.{}", notice::STOPPED), notice::stopped_marker("unauthorized.", chrono::Utc::now()).to_string(), bot)).unwrap();
        drop(o);
        let owed = || notice::all_pending(&rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap()).unwrap().len();
        // The server lives in this test's runtime, so every wait here is a tokio sleep that lets it answer.
        let run_until = |server: &smtp::Fake, credentials: Option<(&str, &str)>, done: &dyn Fn(&smtp::Fake) -> bool| -> (Option<i32>, String) {
            let mut process = cli(dir.path(), &[command]);
            process.stdout(Stdio::piped()).stderr(Stdio::piped()).env("PORT", free_port().to_string())
                .env("SMTP_ADDRESS", "127.0.0.1").env("SMTP_PORT", server.port.to_string()).env("NOTIFICATIONS_SENDER", "bots@example.com");
            if let Some((user, password)) = credentials { process.env("SMTP_USER_NAME", user).env("SMTP_PASSWORD", password); }
            let child = process.spawn().unwrap();
            let reached = rt.block_on(async {
                for _ in 0..400 { if done(server) { return true; } tokio::time::sleep(std::time::Duration::from_millis(50)).await; }
                false
            });
            // Stopped before anything is asserted, so a failure here leaves no engine running.
            assert!(Command::new("kill").args(["-TERM", &child.id().to_string()]).status().unwrap().success());
            let out = child.wait_with_output().unwrap();
            assert!(reached, "{command}: the sender never got that far");
            (out.status.code(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
        };

        // A user name and a password, and a server that offers no STARTTLS: two attempts, no AUTH on the wire, the
        // marker stays, and the log says why without naming a credential.
        let plain = rt.block_on(smtp::start(Behaviour { auth: true, ..Default::default() }));
        let (code, printed) = run_until(&plain, Some(("alice", "s3cret-pw")), &|server| server.sessions().len() >= 2);
        assert_eq!(code, Some(0), "{command}: {printed}");
        assert!(printed.contains(&format!("[mail] stopped_by_error for bot {bot}: not sent: tls: 127.0.0.1 offers no STARTTLS")), "{command}: {printed}");
        for secret in ["s3cret-pw", "alice", "AGFsaWNlAHMzY3JldC1wdw=="] { assert!(!printed.contains(secret), "{command}: {printed}"); }
        assert!(plain.sessions().iter().all(|s| !s.lines.iter().any(|l| l.starts_with("AUTH"))), "{command}: {:?}", plain.sessions());
        assert_eq!(owed(), 1, "{command}");

        // The next start, the same relay used without credentials (plain text is then allowed, as in 2.x): the mail
        // goes out and the marker with it, through eligibility::guard.
        let (code, printed) = run_until(&plain, None, &|server| server.messages().len() == 1 && owed() == 0);
        assert_eq!(code, Some(0), "{command}: {printed}");
        assert!(printed.contains(&format!("[mail] stopped_by_error for bot {bot}: sent")), "{command}: {printed}");
        let mail = &plain.messages()[0];
        assert!(mail.contains("\r\nFrom: bots@example.com\r\nTo: o@example.com\r\n") && mail.contains("\r\nSubject: Weekly BTC has been stopped\r\n"), "{command}: {mail}");
        // D-SMTP-NO-AUTH: no credentials, so no AUTH (2.x sends AUTH PLAIN with empty ones).
        assert_eq!(plain.sessions().last().unwrap().lines[..2], ["EHLO localhost", "MAIL FROM:<bots@example.com>"], "{command}");
    }
}

#[test]
fn check_reports_each_jobs_last_run_and_each_reference_sources_age() {
    let (dir, o, _s) = common::install_alpaca();
    deltabadger::jobs::state::record_success(&o.primary, "sync_alpaca_crypto_from_deltabadger_job", None, "2026-09-01T10:15:04Z".parse().unwrap()).unwrap();
    drop(o);
    let out = cli(dir.path(), &["check"]).env_remove("SECRET_KEY_BASE").output().unwrap(); // check needs no keys, job state included
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stdout.contains("job sync_alpaca_crypto_from_deltabadger_job: last success 2026-09-01T10:15:04Z"), "{stdout}");
    assert!(stdout.contains("reference Alpaca crypto tickers"), "{stdout}");
    assert!(stdout.contains("reference Indices: no row"), "{stdout}");
}


async fn scheduler_process(command: &str, restart: bool) -> Result<(), Box<dyn std::error::Error>> {
    use rusqlite::OptionalExtension;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/api/v2/listings")).and(query_param("venue", "alpaca_crypto"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "data": [] })))
        .expect(1..).mount(&server).await;
    let (dir, o, s) = common::install_alpaca();
    seed::insert_bot(&o.primary, &s, &BotSpec::weekly(60.0, "2099-01-01 00:00:00"));
    // The tracker backfill (daily 03:00) runs before the crypto job (10:15) at start, one job at a time; with no current
    // rate it downloads the ECB history from the internet first (tracker::fx::ensure_loaded), which on CI outran the wait.
    o.primary.execute("INSERT INTO fx_rates (currency, date, rate) VALUES ('USD', ?1, 1.1)", [chrono::Utc::now().date_naive().to_string()])?;
    if restart {
        let paths = deltabadger::store::Paths::from_env(&|_| None, dir.path());
        let lock = deltabadger::lease::lock(&paths, chrono::Utc::now()).map_err(|e| format!("{e:?}"))?;
        deltabadger::engine::handover::take_over(&lock, &o, &seed::cipher(), "test", chrono::Utc::now()).map_err(|e| format!("{e:?}"))?;
        o.primary.execute("UPDATE app_configs SET value = json_set(value, '$.last_success_at', '2020-01-01T00:00:00Z', '$.v2_at', NULL, '$.incomplete_since', '2020-01-01T00:00:00Z') WHERE key = ?1",
            ["rust_job.sync_alpaca_crypto_from_deltabadger_job"])?;
        assert!(deltabadger::engine::eligibility::check_install_at(&o.primary, chrono::Utc::now())
            .map_err(|e| format!("{e:?}"))?.notes.iter().any(|m| m.contains("reference data stale")));
    }
    drop(o);
    // No update check: between 10:15 and 12:00 UTC its overdue midnight run comes before the crypto job and asks GitHub.
    let mut child = Running(cli(dir.path(), &[command]).env("MARKET_DATA_URL", server.uri()).env("MARKET_DATA_TOKEN", "tok")
        .env("DELTABADGER_UPDATE_CHECK", "false")
        .env("PORT", free_port().to_string()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?);
    // Both streams drained the whole run (a full pipe would block the child), and printed with any failure below.
    let printed = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let drain = |r: Box<dyn std::io::Read + Send>| { let printed = printed.clone();
        std::thread::spawn(move || for l in std::io::BufReader::new(r).lines().map_while(Result::ok) { let mut p = printed.lock().unwrap(); p.push_str(&l); p.push('\n'); }) };
    let drains = [drain(Box::new(child.0.stdout.take().unwrap())), drain(Box::new(child.0.stderr.take().unwrap()))];
    let printed = || printed.lock().unwrap().clone();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let state = loop {
        if child.0.try_wait()?.is_some() {
            for d in drains { let _ = d.join(); } // the child is gone: its pipes close and both readers finish
            panic!("{command} exited before the scheduler ran (restart={restart}):\n{}", printed());
        }
        let c = rusqlite::Connection::open(dir.path().join("production.sqlite3"))?;
        let row: Option<String> = c.query_row("SELECT value FROM app_configs WHERE key = ?1",
            ["rust_job.sync_alpaca_crypto_from_deltabadger_job"], |r| r.get(0)).optional()?;
        if let Some(v) = row.filter(|v| serde_json::from_str::<serde_json::Value>(v).is_ok_and(|j| j["last_error"].is_string())) { break v; }
        assert!(std::time::Instant::now() < deadline, "the crypto job never recorded its run:\n{}", printed());
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    assert!(state.contains("degraded listings payload"), "{state}\n{}", printed());
    assert!(Command::new("kill").args(["-TERM", &child.0.id().to_string()]).status()?.success());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let status = loop {
        if let Some(st) = child.0.try_wait()? { break st; }
        assert!(std::time::Instant::now() < deadline, "{command} did not exit on SIGTERM:\n{}", printed());
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert_eq!(status.code(), Some(0), "the scheduler stops and the engine drains:\n{}", printed());
    Ok(())
}

/// A chart that waits for a recalculation (an upgrade's newer calculation) is swept from the start: no visit to /tracker
/// wakes it. The user has no reading key, so no backfill of theirs is registered and due on its daily schedule: only
/// the start's wake sweeps it.
#[test]
fn run_sweeps_at_start_a_history_an_older_calculation_swept() {
    use deltabadger::tracker::backfill::{calculation_key, CALCULATION};
    let (dir, o, _s) = common::install_alpaca();
    // No key at all: no start job asks a venue anything (account_identity would), so only the sweep is waited for.
    o.primary.execute("DELETE FROM api_keys", []).unwrap();
    o.primary.execute("INSERT INTO users (email, encrypted_password, admin, created_at, updated_at) VALUES ('h@example.com', 'x', 0, '2026-01-01 00:00:00', '2026-01-01 00:00:00')", []).unwrap();
    let user = o.primary.last_insert_rowid();
    deltabadger::app_config::set(&o.primary, &seed::cipher(), &calculation_key(user), "8", chrono::Utc::now()).unwrap();
    // No ECB download: the sweep finds today's rate held.
    o.primary.execute("INSERT INTO fx_rates (currency, date, rate) VALUES ('USD', ?1, 1.1)", [chrono::Utc::now().date_naive().to_string()]).unwrap();
    drop(o);
    let mut child = Running(cli(dir.path(), &["run"]).env("DELTABADGER_UPDATE_CHECK", "false").stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    let stamp = || -> Option<String> {
        let c = rusqlite::Connection::open(dir.path().join("production.sqlite3")).ok()?;
        deltabadger::app_config::get(&c, &seed::cipher(), &calculation_key(user)).ok().flatten()
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while stamp().as_deref() != Some(CALCULATION) {
        assert!(child.0.try_wait().unwrap().is_none(), "run exited before the sweep");
        assert!(std::time::Instant::now() < deadline, "the start never swept user {user}: {:?}", stamp());
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(Command::new("kill").args(["-TERM", &child.0.id().to_string()]).status().unwrap().success());
}

#[tokio::test(flavor = "current_thread")]
async fn run_pulls_reference_data_at_start_records_each_jobs_state_and_stops_on_sigterm() -> Result<(), Box<dyn std::error::Error>> {
    scheduler_process("run", false).await
}

#[tokio::test(flavor = "current_thread")]
async fn serve_pulls_reference_data_at_start_and_stops_on_sigterm() -> Result<(), Box<dyn std::error::Error>> {
    scheduler_process("serve", false).await
}

#[tokio::test(flavor = "current_thread")]
async fn run_and_serve_restart_a_stale_engine_owned_install_and_start_the_scheduler() -> Result<(), Box<dyn std::error::Error>> {
    for command in ["run", "serve"] { scheduler_process(command, true).await?; }
    Ok(())
}

#[test]
fn run_and_serve_take_over_an_install_v2_left_stale_and_note_the_staleness() -> Result<(), Box<dyn std::error::Error>> {
    // D-UPGRADE-FRESHNESS-AT-TICK (PLAN-B2 R2): only this engine's scheduler, which starts after the claim, can refresh the
    // data, so the takeover admits the bot and notes the staleness; the tick refuses it (tests/tick_basket.rs).
    for command in ["run", "serve"] {
        let (dir, o, s) = common::install_alpaca();
        let id = seed::insert_bot(&o.primary, &s, &BotSpec::weekly(60.0, "2099-01-01 00:00:00")); // never due: no call to Alpaca
        o.primary.execute("UPDATE exchange_assets SET updated_at = '2020-01-01 00:00:00'", [])?;
        drop(o);

        let out = cli(dir.path(), &["check"]).output()?;
        assert_eq!(out.status.code(), Some(0), "check: {}", stderr(&out));
        let said = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(said.lines().any(|l| l.starts_with(&format!("note: bot {id} (scheduled): reference data stale: Alpaca crypto tickers"))), "{said}");
        assert!(said.contains("ready: 1 bot(s) this engine can run"), "{said}");

        let mut child = Running(cli(dir.path(), &[command]).env("PORT", free_port().to_string()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?);
        let (tx, rx) = std::sync::mpsc::channel();
        let stdout = child.0.stdout.take().unwrap();
        std::thread::spawn(move || for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) { let _ = tx.send(line); });
        let mut before = vec![];
        let took = loop {
            let line = rx.recv_timeout(std::time::Duration::from_secs(20)).map_err(|_| format!("{command}: no takeover within 20 s after {before:?}"))?;
            if line.contains("took over") { break line; }
            before.push(line);
        };
        assert!(took.contains("1 bot(s)"), "{command}: {took}");
        assert!(before.iter().any(|l| l.contains(&format!("[check] bot {id} (scheduled): reference data stale"))), "{command}: {before:?}");
        // "took over" comes before the SIGTERM handler; this line comes after it, so the signal below is never the default kill.
        loop {
            let line = rx.recv_timeout(std::time::Duration::from_secs(20)).map_err(|_| format!("{command}: not running within 20 s"))?;
            if line.contains("SIGTERM finishes") { break; }
        }
        assert_eq!(lease_of(dir.path()).unwrap()["engine"], "rust", "{command} took the install over");
        assert!(Command::new("kill").args(["-TERM", &child.0.id().to_string()]).status()?.success());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let status = loop {
            if let Some(st) = child.0.try_wait()? { break st; }
            assert!(std::time::Instant::now() < deadline, "{command} did not exit on SIGTERM");
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        assert_eq!(status.code(), Some(0), "{command}");
    }
    Ok(())
}

#[test]
fn binance_repair_requires_explicit_mode_approval_and_rust_ownership() {
    let (dir,o,_)=common::install();
    for args in [vec!["repair-binance-history"],vec!["repair-binance-history","--apply","--manifest","missing"],
        vec!["repair-binance-history","--dry-run","--key","1","--manifest","m","--backup","b","--apply"]] {
        let out=cli(dir.path(),&args).output().unwrap();assert!(!out.status.success());assert!(stderr(&out).contains("usage:"));
    }
    let out=cli(dir.path(),&["repair-binance-history","--inventory"]).output().unwrap();
    assert!(!out.status.success());assert!(stderr(&out).contains("Rust ownership required"));
    assert!(deltabadger::lease::read(&o.primary,&seed::cipher()).unwrap().is_none());
}

/// binance-backfill writes ledger rows: it holds the engine lock, so it refuses while an engine (whose ledger reads may be
/// in hand) holds the install, and refuses a malformed request before opening anything.
#[test]
fn binance_backfill_refuses_while_an_engine_holds_the_install() {
    let (dir,_o,s)=common::install();
    for args in [vec!["binance-backfill"],vec!["binance-backfill","x","BTCUSDT"],vec!["binance-backfill","1"],vec!["binance-backfill","1","btc-usdt"]] {
        let out=cli(dir.path(),&args).output().unwrap();assert!(!out.status.success());assert!(stderr(&out).contains("usage:"),"{args:?}");
    }
    let paths=deltabadger::store::Paths::from_env(&|_: &str| None, dir.path());
    let held=deltabadger::lease::lock(&paths,chrono::Utc::now()).unwrap();
    let key=s.api_key_id.to_string();
    let out=cli(dir.path(),&["binance-backfill",&key,"BTCUSDT"]).output().unwrap();
    assert!(!out.status.success());
    assert!(stderr(&out).contains("another Deltabadger engine is running"),"{}",stderr(&out));
    drop(held);
}

/// PLAN-B2 B2-0 (r1.0, r2.8): a store refusal (here Behind: the newest 2.x migration missing) keeps `serve` up on the
/// refusal page. Every path shows the refusal with 503, `/health-check` and `/up` are 503, `/ui-ready` is 200, the engine
/// lock is free while it shows, no file changes, and SIGTERM stops it with 0. `run` and `check` still just exit 1.
#[test]
fn a_refused_serve_shows_why_on_its_port_and_writes_nothing() {
    let dir = common::v2_install_unmigrated();
    let c = rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap();
    c.execute("DELETE FROM schema_migrations WHERE version = (SELECT max(version) FROM schema_migrations)", []).unwrap();
    drop(c);
    let before = files_of(dir.path());
    let r = refused(dir.path(), cli(dir.path(), &["serve"]).env_remove("DELTABADGER_PLATFORM"));
    assert_eq!(r.status, Some(0), "stopped as asked: {}", r.stderr);
    // C1: the user's words on the page and first on stderr; the operator's detail (the release to run) on stderr only.
    assert!(r.stderr.contains(&format!("deltabadger: {BEHIND}\ndeltabadger: this data is behind this build (1 migration(s) missing): run Deltabadger 2.70.21's `migrate` on it once (or start 2.70.21 until it has finished starting), then start this again")), "{}", r.stderr);
    for answer in [&r.page, &r.health, &r.up] { assert!(answer.starts_with("HTTP/1.1 503"), "{answer}"); }
    assert!(r.page.contains(&BEHIND.replace('\'', "&#39;")) && r.page.contains("<h1"), "{}", r.page);
    assert!(!r.page.contains("2.70.21") && !r.page.contains("migration"), "no version or internal term on the page: {}", r.page);
    assert!(r.ready.starts_with("HTTP/1.1 200"), "{}", r.ready);
    assert!(r.lock_free, "the refusal page holds no engine lock");
    assert_eq!(files_of(dir.path()), before, "a refused serve writes nothing");
    for cmd in ["run", "check"] {
        let out = finished(&mut cli(dir.path(), &[cmd]));
        assert_eq!(out.status.code(), Some(1), "{cmd}: {}", stderr(&out));
    }
    // C1-U (PLAN-B5 r2.2): DELTABADGER_PLATFORM read as 2.x reads it (stripped, any case); another platform keeps C1.
    for (platform, line) in [("umbrel", BEHIND_UMBREL), (" Umbrel ", BEHIND_UMBREL), ("docker", BEHIND)] {
        let r = refused(dir.path(), cli(dir.path(), &["serve"]).env("DELTABADGER_PLATFORM", platform));
        assert_eq!(r.status, Some(0), "{platform:?}: {}", r.stderr);
        assert!(r.stderr.contains(&format!("deltabadger: {line}\ndeltabadger: this data is behind this build (1 migration(s) missing)")), "{platform:?}: {}", r.stderr);
        assert!(r.page.contains(&line.replace('\'', "&#39;")), "{platform:?}: {}", r.page);
        assert_eq!(files_of(dir.path()), before, "{platform:?}: a refused serve writes nothing");
    }
}

/// C1 as the page and stderr show it.
const BEHIND: &str = "Deltabadger didn't start: this data is from an older version of Deltabadger. Go back to your previous Deltabadger, \
                      update it to its latest version and start it. Once it has finished starting, stop it and start this again. On Umbrel, \
                      update Deltabadger in the Umbrel App Store instead. Nothing was changed.";
/// C1-U: C1 on Umbrel.
const BEHIND_UMBREL: &str = "Deltabadger didn't start: this data is from an older version of Deltabadger. Update Deltabadger in the Umbrel \
                             App Store: the update brings your data up to date first. If the update button isn't available, restart your \
                             Umbrel first. Nothing was changed.";

/// An Interactive Brokers order open in 2.x: `check`, `run` and `serve` say the same, with the step that clears it.
#[test]
fn an_open_interactive_brokers_order_refuses_every_command_in_the_same_words() {
    let (dir, o, s) = common::install();
    let c = &o.primary;
    c.execute("INSERT INTO exchanges (type, name, available, maker_fee, taker_fee, created_at, updated_at) VALUES ('Exchanges::Ibkr', 'Interactive Brokers', 1, '0', '0', '2026-09-01', '2026-09-01')", []).unwrap();
    let ibkr = seed::Seeded { user_id: s.user_id, exchange_id: c.last_insert_rowid(), btc: s.btc, quote: s.quote, ticker_id: s.ticker_id, api_key_id: s.api_key_id };
    let bot = seed::insert_bot(c, &ibkr, &BotSpec { status: 2, ..BotSpec::weekly(60.0, "2026-09-01 10:00:00") });
    seed::insert_row(c, &ibkr, bot, s.btc, &serde_json::json!({ "external_id": "OPEN-7", "external_status": 1, "amount": "0.5", "quote_amount": "100", "amount_exec": "0",
        "quote_amount_exec": "0", "created_at": "2026-09-01 10:00:00" }));
    drop(o);
    let line = format!("Bot {bot}: Interactive Brokers order OPEN-7 is still open.");
    let step = "then delete the bot in the earlier version and start this one again.";
    for cmd in ["check", "run"] {
        let out = finished(&mut cli(dir.path(), &[cmd]));
        assert!(out.status.code() == Some(1) && stderr(&out).contains(&line) && stderr(&out).contains(step) && !stderr(&out).contains("Contact support"), "{cmd}: {}", stderr(&out));
    }
    let keyless = finished(cli(dir.path(), &["check"]).env_remove("SECRET_KEY_BASE"));
    assert!(stderr(&keyless).contains(&line), "{}", stderr(&keyless));
    let r = refused(dir.path(), &mut cli(dir.path(), &["serve"]));
    assert!(r.page.contains(&line) && r.page.contains(step) && !r.page.contains("Contact support"), "{}", r.page);
}

/// A heartbeat in the future (a clock ahead of this one) is refused at once: the user's words on the page, the heartbeat's
/// age on stderr only.
#[test]
fn a_future_heartbeat_refuses_serve_in_plain_words() {
    let dir = common::v2_install();
    v2_heartbeat(dir.path(), -600);
    let before = files_of(dir.path());
    let r = refused(dir.path(), &mut bare(dir.path(), &["serve"]));
    assert_eq!(r.status, Some(0), "{}", r.stderr);
    let line = "Deltabadger didn't start: your previous version of Deltabadger still seems to be running on this data. Stop it, then start this again. Nothing was changed.";
    assert!(r.stderr.contains(&format!("deltabadger: {line}\ndeltabadger: 2.x looks alive (job heartbeat -")), "{}", r.stderr);
    assert!(r.page.contains(&line.replace('\'', "&#39;")) && !r.page.contains("heartbeat") && !r.page.contains("2.x"), "{}", r.page);
    assert_eq!(files_of(dir.path()), before);
}

/// An unconfirmed 2.x withdrawal does not refuse the takeover: an exchange's reply never blocks the update. The attempt
/// stays open (it holds its rule) for support's `resolve-withdrawal --v2`.
#[test]
fn an_unconfirmed_v2_withdrawal_does_not_refuse_the_takeover() {
    let (dir, o, s) = common::install();
    o.primary.execute("INSERT INTO rules(type,status,user_id,exchange_id,asset_id,settings,created_at,updated_at) VALUES('Rules::Withdrawal',2,?1,?2,?3,'{}','2026-09-30 12:00:00','2026-09-30 12:00:00')",
                      rusqlite::params![s.user_id, s.exchange_id, s.btc]).unwrap();
    let rule = o.primary.last_insert_rowid();
    o.primary.execute("INSERT INTO rule_logs(rule_id,status,message,details,created_at) VALUES(?1,2,'Unexpected error: unreadable','{}','2026-09-30 12:00:00')", [rule]).unwrap();
    let attempt = o.primary.last_insert_rowid();
    drop(o);
    let mut child = Running(cli(dir.path(), &["run"]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap());
    let mut lines = std::io::BufReader::new(child.0.stdout.take().unwrap()).lines();
    assert!(lines.next().expect("a log line").unwrap().contains("Saved a copy of your data to"));
    let took = lines.next().expect("a log line").unwrap();
    assert!(took.contains("took over"), "{took}");
    assert_eq!(lease_of(dir.path()).unwrap()["engine"], "rust");
    drop(child);
    let o = deltabadger::store::open(&deltabadger::store::Paths::from_env(&|_| None, dir.path())).unwrap();
    assert_eq!(deltabadger::engine::rules::open_attempts(&o.primary, None).unwrap(), vec![(attempt, rule)]);
}

/// A Solid Queue heartbeat `seconds_ago` old, as a pre-floor 2.x leaves it (no flock).
fn v2_heartbeat(dir: &Path, seconds_ago: i64) {
    let at = deltabadger::codec::format_time(chrono::Utc::now() - chrono::Duration::seconds(seconds_ago));
    rusqlite::Connection::open(dir.join("production_queue.sqlite3")).unwrap().execute(
        "INSERT INTO solid_queue_processes (kind, last_heartbeat_at, pid, hostname, created_at, name) VALUES ('Worker', ?1, 1, 'h', ?1, 'w')", [at]).unwrap();
}

/// A child with its stdout lines on a channel and stderr piped.
fn spawn_logged(cmd: &mut Command) -> (Running, std::sync::mpsc::Receiver<String>) {
    let mut child = Running(cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    let stdout = child.0.stdout.take().unwrap();
    std::thread::spawn(move || for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) { let _ = tx.send(line); });
    (child, rx)
}

fn exited(child: &mut Running, within: std::time::Duration) -> std::process::ExitStatus {
    let deadline = std::time::Instant::now() + within;
    loop {
        if let Some(s) = child.0.try_wait().unwrap() { return s; }
        assert!(std::time::Instant::now() < deadline, "still running after {within:?}");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// PLAN-B2 R1, r2.8: a heartbeat about 115 s old (a 2.x container just stopped) makes `serve` wait about 6 s, showing
/// the wait on its port, then take the install over and serve the app on the same port.
#[test]
fn serve_waits_out_a_just_stopped_v2_showing_the_wait_on_its_port_then_takes_over() {
    let (dir, o, s) = common::install_alpaca();
    seed::insert_bot(&o.primary, &s, &BotSpec::weekly(60.0, "2099-01-01 00:00:00")); // never due: no call to Alpaca
    drop(o);
    v2_heartbeat(dir.path(), 115);
    let port = free_port();
    let (mut child, rx) = spawn_logged(cli(dir.path(), &["serve"]).env("PORT", port.to_string()));
    let next = || rx.recv_timeout(std::time::Duration::from_secs(20)).expect("a log line within 20 s");
    let waiting = next();
    assert!(waiting.contains("the previous version stopped ") && waiting.contains(" s ago; waiting ") && waiting.ends_with(" s before taking over"), "{waiting}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let page = loop {
        if let Some(answer) = http_get(port, "/") { break answer; }
        assert!(std::time::Instant::now() < deadline, "no page while waiting");
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert!(page.starts_with("HTTP/1.1 503") && page.contains("<h1 style=\"font-size: 1.4rem\">Deltabadger is starting</h1>")
            && page.contains("then your bots will start again. This page reloads on its own.")
            && page.contains("<meta http-equiv=\"refresh\" content=\"5\">"), "{page}");
    assert!(http_get(port, "/ui-ready").unwrap().starts_with("HTTP/1.1 200"));
    assert!(http_get(port, "/up").unwrap().starts_with("HTTP/1.1 503"));
    assert!(lease_of(dir.path()).is_none(), "nothing claimed while waiting");
    assert!(next().contains("Saved a copy of your data to"), "C5a, after the wait");
    let took = next();
    assert!(took.contains("took over"), "{took}");
    let running = next();
    assert!(running.contains(&format!("port {port}")), "{running}");
    assert!(http_up(port).is_some_and(|a| a.starts_with("HTTP/1.1 200")), "the app answers on the same port");
    assert_eq!(lease_of(dir.path()).unwrap()["engine"], "rust");
    assert!(Command::new("kill").args(["-TERM", &child.0.id().to_string()]).status().unwrap().success());
    assert_eq!(exited(&mut child, std::time::Duration::from_secs(20)).code(), Some(0));
}

/// r1.13: SIGTERM during the wait stops `serve` with 0; nothing is claimed and no file changes.
#[test]
fn sigterm_during_serves_wait_exits_0_and_writes_nothing() {
    let (dir, o, _) = common::install_alpaca();
    drop(o);
    v2_heartbeat(dir.path(), 30);
    let mut serve = cli(dir.path(), &["serve"]); // cli() seeds job state for `serve`: before the snapshot
    let before = files_of(dir.path());
    let (mut child, rx) = spawn_logged(serve.env("PORT", free_port().to_string()));
    let waiting = rx.recv_timeout(std::time::Duration::from_secs(20)).expect("the wait's line");
    assert!(waiting.contains("waiting 9"), "{waiting}"); // 90 or 91 s
    assert!(Command::new("kill").args(["-TERM", &child.0.id().to_string()]).status().unwrap().success());
    assert_eq!(exited(&mut child, std::time::Duration::from_secs(10)).code(), Some(0));
    assert!(lease_of(dir.path()).is_none(), "nothing claimed");
    assert_eq!(files_of(dir.path()), before, "nothing written");
}

/// R1: only `run` and `serve` wait. `check` and `handback` still refuse a fresh heartbeat at once, in today's words.
#[test]
fn check_and_handback_refuse_a_fresh_heartbeat_at_once() {
    let dir = common::v2_install();
    v2_heartbeat(dir.path(), 5);
    for cmd in ["check", "handback"] {
        let started = std::time::Instant::now();
        let out = finished(&mut cli(dir.path(), &[cmd]));
        assert_eq!(out.status.code(), Some(1), "{cmd}");
        let err = stderr(&out);
        assert!(err.contains("2.x looks alive (job heartbeat ") && err.contains("s ago); stop it first") && err.contains("still seems to be running on this data"), "{cmd}: {err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(10), "{cmd} took {:?}", started.elapsed());
    }
}

/// R1: a 2.x that keeps its heartbeat fresh is refused after the one wait, in today's words.
#[test]
fn run_refuses_a_heartbeat_still_fresh_after_its_one_wait() {
    let dir = common::v2_install();
    v2_heartbeat(dir.path(), 115);
    let (mut child, rx) = spawn_logged(&mut cli(dir.path(), &["run"]));
    let waiting = rx.recv_timeout(std::time::Duration::from_secs(20)).expect("the wait's line");
    assert!(waiting.contains("before taking over"), "{waiting}");
    v2_heartbeat(dir.path(), 0); // still running: it stamps again during the wait
    assert_eq!(exited(&mut child, std::time::Duration::from_secs(20)).code(), Some(1));
    let mut err = String::new();
    std::io::Read::read_to_string(&mut child.0.stderr.take().unwrap(), &mut err).unwrap();
    assert!(err.contains("2.x looks alive (job heartbeat ") && err.contains("s ago); stop it first"), "{err}");
    assert!(rx.try_iter().all(|line| !line.contains("before taking over")), "one wait only");
    assert!(lease_of(dir.path()).is_none());
}

/// A stop sent after the wait but before the engine's own handlers still stops the engine: the wait's handlers replaced
/// the default exit, and the signal is held until the engine's handlers take it (`serve` runs a runtime, the bind, in
/// between).
#[cfg(debug_assertions)]
#[test]
fn a_stop_between_the_wait_and_the_engine_stops_the_engine() {
    let (dir, o, _) = common::install_alpaca();
    drop(o);
    v2_heartbeat(dir.path(), 115);
    let (mut child, rx) = spawn_logged(cli(dir.path(), &["serve"]).env("PORT", free_port().to_string()).env("DELTABADGER_TEST_PAUSE", "after-wait"));
    let waiting = rx.recv_timeout(std::time::Duration::from_secs(20)).expect("the wait's line");
    let wait: u64 = waiting.split("waiting ").nth(1).and_then(|r| r.split(' ').next()).and_then(|n| n.parse().ok()).expect(&waiting);
    std::thread::sleep(std::time::Duration::from_millis(wait * 1000 + 1000)); // inside the 3 s pause after the wait
    assert!(Command::new("kill").args(["-TERM", &child.0.id().to_string()]).status().unwrap().success());
    assert_eq!(exited(&mut child, std::time::Duration::from_secs(20)).code(), Some(0));
    let lines: Vec<String> = rx.try_iter().collect();
    assert!(lines.iter().any(|l| l.contains("took over")), "the stop landed after the wait: {lines:?}");
    assert!(lines.iter().any(|l| l.contains("stopped on request")), "{lines:?}");
}

// ---- PLAN-B2 r4.6 / r2.4: the store check, then the secret check, before anything is written ----------------------------

/// C9, as `run`, `serve`, `handback` and `check` print it.
const WRONG_SECRET: &str = "can't read this install with this SECRET_KEY_BASE. Use the secret this install was created with.";

/// A 2.x install's first start with a wrong secret: refused with C9 on the refusal page before any Rust migration, so
/// every file is byte-equal (a migration, the identity reset or a claim would each change one).
#[test]
fn serve_with_a_wrong_secret_on_an_unmigrated_2x_install_refuses_before_any_write() {
    let dir = common::v2_install_unmigrated();
    let c = rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap();
    let s = seed::seed_kraken(&c, &seed::cipher());
    seed::insert_bot(&c, &s, &BotSpec::weekly(60.0, "2099-01-01 00:00:00"));
    drop(c);
    let mut cmd = cli(dir.path(), &["serve"]);
    cmd.env("SECRET_KEY_BASE", "another-instance");
    let before = files_of(dir.path());
    let r = refused(dir.path(), &mut cmd);
    assert_eq!(r.status, Some(0), "stopped as asked: {}", r.stderr);
    assert!(r.stderr.contains(WRONG_SECRET), "{}", r.stderr);
    assert!(r.page.starts_with("HTTP/1.1 503") && r.page.contains("SECRET_KEY_BASE"), "{}", r.page);
    assert_eq!(files_of(dir.path()), before, "no Rust migration, no write");
}

/// A Rust-owned install with known account identities: a wrong secret refuses before identity::initialize, which would
/// read the unreadable identity key as an encryption reset and clear them.
#[test]
fn run_with_a_wrong_secret_leaves_known_account_identities_untouched() {
    let (dir, o, s) = common::install_alpaca();
    seed::insert_bot(&o.primary, &s, &BotSpec::weekly(60.0, "2099-01-01 00:00:00"));
    let now = chrono::Utc::now();
    deltabadger::app_config::set(&o.primary, &seed::cipher(), deltabadger::identity::KEY_CONFIG, &"ab".repeat(32), now).unwrap();
    o.primary.execute("INSERT INTO exchange_accounts (user_id, exchange_id, number, fingerprint, account_id_enc, created_at, updated_at) VALUES (?1, ?2, 1, 'fp', x'01', '2026-01-01', '2026-01-01')",
                      [s.user_id, s.exchange_id]).unwrap();
    let paths = deltabadger::store::Paths::from_env(&|_| None, dir.path());
    let lock = deltabadger::lease::lock(&paths, now).unwrap();
    deltabadger::lease::claim(&lock, &o.primary, &seed::cipher(), "test", now).unwrap();
    drop((lock, o));
    let mut cmd = cli(dir.path(), &["run"]);
    cmd.env("SECRET_KEY_BASE", "another-instance");
    let before = files_of(dir.path());
    let out = finished(&mut cmd);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains(WRONG_SECRET), "{}", stderr(&out));
    assert_eq!(files_of(dir.path()), before, "the identity key and exchange_accounts are byte-equal");
}

/// v2.0.0's primary (its 49 migrations, which are this build's first 49) with no other 2.x table: Behind in today's
/// words, before the secret check could read app_configs (there is none); a wrong secret changes nothing about that.
#[test]
fn a_v2_0_0_primary_is_behind_before_the_secret_check() {
    let dir = tempfile::tempdir().unwrap();
    let template = common::v2_install_unmigrated();
    std::fs::copy(template.path().join("production_queue.sqlite3"), dir.path().join("production_queue.sqlite3")).unwrap();
    let c = rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap();
    c.execute_batch("CREATE TABLE schema_migrations (version varchar NOT NULL PRIMARY KEY)").unwrap();
    let mut versions: Vec<&str> = deltabadger::store::MIGRATIONS.to_vec();
    versions.sort();
    for v in &versions[..49] { c.execute("INSERT INTO schema_migrations (version) VALUES (?1)", [v]).unwrap(); }
    drop(c);
    let before = files_of(dir.path());
    for cmd in ["run", "check"] {
        let out = finished(cli(dir.path(), &[cmd]).env("SECRET_KEY_BASE", "another-instance"));
        assert_eq!(out.status.code(), Some(1), "{cmd}");
        assert!(stderr(&out).contains("this data is behind this build (74 migration(s) missing)"), "{cmd}: {}", stderr(&out));
        assert!(!stderr(&out).contains(WRONG_SECRET), "{cmd}");
    }
    assert_eq!(files_of(dir.path()), before);
}

/// `check` predicts `serve` (PLAN-B2 r2.2): an index bot holding a malformed switch 2.x never read ("1") is refused, but a pending
/// Rust migration (clear_stray_conditions) turns it off at the start, so `check` assesses a copy with it applied and
/// says ready, writing nothing; `serve` then takes the install over.
#[test]
fn check_assesses_the_install_as_serve_will_after_its_pending_migrations() {
    let dir = common::v2_install_unmigrated();
    let c = rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap();
    let s = seed::seed_kraken(&c, &seed::cipher());
    let bot = seed::index_bot(&c, &s, "ignored", 3, 0.0, false);
    c.execute("UPDATE bots SET started_at = '2099-01-01 00:00:00', settings = json_set(settings, '$.price_limited', '1') WHERE id = ?1", [bot]).unwrap();
    drop(c);
    let before = files_of(dir.path());
    let out = cli(dir.path(), &["check"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}{}", stderr(&out));
    assert!(stdout.contains("pending Rust migration 20261025000001") && stdout.contains("ready: 1 bot(s)"), "{stdout}");
    assert!(stdout.contains(&format!("Bot {bot} will be converted into a basket that follows its index at the next start\n")), "{stdout}");
    assert!(!stdout.contains("SECRET_KEY_BASE"), "{stdout}");
    let keyless = cli(dir.path(), &["check"]).env_remove("SECRET_KEY_BASE").output().unwrap();
    let keyless_out = String::from_utf8_lossy(&keyless.stdout);
    assert_eq!(keyless.status.code(), Some(0), "{keyless_out}{}", stderr(&keyless));
    assert!(keyless_out.contains("note: SECRET_KEY_BASE isn't set, so this didn't check that the install's stored keys can be read.") && keyless_out.contains("ready: 1 bot(s)"), "{keyless_out}");
    let wrong = cli(dir.path(), &["check"]).env("SECRET_KEY_BASE", "another-instance").output().unwrap();
    assert_eq!(wrong.status.code(), Some(1));
    assert!(stderr(&wrong).contains(WRONG_SECRET), "{}", stderr(&wrong));
    assert_eq!(files_of(dir.path()), before, "check changes no byte");

    let (mut child, rx) = spawn_logged(cli(dir.path(), &["serve"]).env("PORT", free_port().to_string()));
    let mut lines = std::iter::from_fn(|| rx.recv_timeout(std::time::Duration::from_secs(30)).ok());
    assert!(lines.find(|l| l.contains("took over")).is_some_and(|l| l.contains("1 bot(s)")), "serve took the install over with the bot");
    assert!(lines.find(|l| l.contains("running")).is_some(), "signal handlers are registered before this line");
    assert!(Command::new("kill").args(["-TERM", &child.0.id().to_string()]).status().unwrap().success());
    assert_eq!(exited(&mut child, std::time::Duration::from_secs(20)).code(), Some(0));
}

/// PLAN index-as-ingredient slice 4b: `check` names each stored index bot the next start converts (a working stored seller
/// with the note that it will buy, a stopped one without) and each it keeps with why, and writes nothing.
#[test]
fn check_names_converted_kept_and_selling_bots_and_writes_nothing() {
    let dir = common::v2_install();
    let c = rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap();
    let s = seed::seed_kraken(&c, &seed::cipher());
    let index = |status: i64, direction: &str| { let id = seed::index_bot(&c, &s, "ignored", 3, 0.0, false);
        c.execute("UPDATE bots SET status = ?1, settings = json_set(settings, '$.direction', ?2, '$.index_type', 'top') WHERE id = ?3", rusqlite::params![status, direction, id]).unwrap(); id };
    let (seller, stopped, kept) = (index(1, "selling"), index(2, "selling"), index(2, "buying"));
    c.execute("UPDATE bots SET label = 'Steady', transient_data = json_set(transient_data, '$.rebalance_pending', json('{\"phase\":\"selling\"}')) WHERE id = ?1", [kept]).unwrap();
    drop(c);
    let before = files_of(dir.path());
    let out = cli(dir.path(), &["check"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in [format!("Bot {seller} will be converted into a basket that follows its index at the next start, and it will buy: it is stored as selling, which an index bot never did\n"),
                 format!("Bot {stopped} will be converted into a basket that follows its index at the next start\n"),
                 format!("Bot {kept} (“Steady”) stays an index bot for now: a rebalance is in progress\n")] {
        assert!(stdout.contains(&line), "{line}: {stdout}{}", stderr(&out));
    }
    assert_eq!(files_of(dir.path()), before, "check changes no byte");
}

// --- B2-4: the backup before a takeover from 2.x (PLAN-B2 r3.4, §5, r6 Q3) ---

const DATABASES: [&str; 2] = ["production.sqlite3", "production_queue.sqlite3"];

/// Every entry of `backups/`, oldest first (complete copies and any `.partial`).
fn backups(dir: &Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir.join("backups")) else { return vec![] };
    let mut all: Vec<_> = entries.map(|e| e.unwrap().path()).collect();
    all.sort();
    all
}

/// Opens a copy without writing next to it (no -wal or -shm in a backup folder).
fn frozen(path: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open_with_flags(format!("file:{}?immutable=1", path.display()),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI).unwrap()
}

/// Both databases' snapshots (schema.rs); `live` folds the WAL in first.
fn snapshots(dir: &Path, live: bool) -> Vec<std::collections::BTreeMap<String, common::schema::Rows>> {
    DATABASES.iter().map(|f| {
        if live { rusqlite::Connection::open(dir.join(f)).unwrap().execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap(); }
        common::schema::snapshot(&frozen(&dir.join(f)))
    }).collect()
}

/// Snapshots compared by section, naming the sections that differ (a whole snapshot is megabytes).
fn same(got: &[std::collections::BTreeMap<String, common::schema::Rows>], want: &[std::collections::BTreeMap<String, common::schema::Rows>], what: &str) {
    for (f, (g, w)) in DATABASES.iter().zip(got.iter().zip(want)) {
        let differ: Vec<&String> = g.keys().chain(w.keys()).filter(|k| g.get(*k) != w.get(*k)).collect();
        assert!(differ.is_empty(), "{what}: {f} differs in {differ:?}");
    }
}

/// The pending Rust migrations `check` lists.
fn pending(dir: &Path) -> Vec<String> {
    let out = bare(dir, &["check"]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).lines().filter(|l| l.contains("pending Rust migration")).map(str::to_string).collect()
}

/// `run` up to its claim (debug abort point after-claim): stdout and stderr.
fn run_to_claim(dir: &Path) -> String {
    let out = bare(dir, &["run"]).env("DELTABADGER_TEST_ABORT", "after-claim").output().unwrap();
    format!("{}{}", String::from_utf8_lossy(&out.stdout), stderr(&out))
}

/// The user's restore (§5): the copy's files over the install's, without -wal and -shm.
fn restore(from: &Path, dir: &Path) {
    for f in DATABASES {
        std::fs::copy(from.join(f), dir.join(f)).unwrap();
        for side in ["-wal", "-shm"] { let _ = std::fs::remove_file(dir.join(format!("{f}{side}"))); }
    }
}

/// A 2.x install (2.x migrations only) with a Kraken key and a bot; `refusing` makes the assessment refuse it.
fn open_order(c: &rusqlite::Connection, s: &seed::Seeded, bot: i64) {
    seed::insert_row(c, s, bot, s.btc, &serde_json::json!({"external_id":"WAIT", "external_status":0, "side":0,
        "amount":"0.001", "quote_amount":"60", "amount_exec":"0", "quote_amount_exec":"0", "created_at":"2026-09-01 10:00:01"}));
}

fn two_x_install(refusing: bool) -> (tempfile::TempDir, i64) {
    let dir = common::v2_install_unmigrated();
    let c = rusqlite::Connection::open(dir.path().join(DATABASES[0])).unwrap();
    let s = seed::seed_kraken(&c, &seed::cipher());
    let bot = BotSpec::weekly(60.0, "2099-01-01 00:00:00");
    let bot = if refusing { bot.with("future_price_drop_limited", serde_json::json!(true)) } else { bot };
    let bot = seed::insert_bot(&c, &s, &bot);
    // Refused for good (PLAN-B2 R4): an ineligible bot with an order still open cannot be set aside.
    if refusing { open_order(&c, &s, bot); }
    quiet_venue_jobs(dir.path()); // once, as part of the 2.x state: `bare` starts write nothing before the copy
    (dir, bot)
}

#[test]
fn serve_backs_a_2x_install_up_before_taking_it_over_and_the_copy_restores_it() {
    use sha2::Digest;
    let (dir, _) = two_x_install(false);
    let before = snapshots(dir.path(), true);
    let pending_before = pending(dir.path());
    assert!(!pending_before.is_empty(), "a 2.x install has this build's migrations pending");
    let (mut child, rx) = spawn_logged(bare(dir.path(), &["serve"]).env("PORT", free_port().to_string()));
    let lines: Vec<String> = std::iter::from_fn(|| rx.recv_timeout(std::time::Duration::from_secs(30)).ok()).take_while(|l| !l.contains("running")).collect();
    assert!(Command::new("kill").args(["-TERM", &child.0.id().to_string()]).status().unwrap().success());
    assert_eq!(exited(&mut child, std::time::Duration::from_secs(20)).code(), Some(0));

    let made = backups(dir.path());
    assert_eq!(made.len(), 1, "{made:?}");
    let copy = &made[0];
    assert!(copy.file_name().unwrap().to_string_lossy().starts_with("pre-3.0-") && copy.extension().is_none_or(|e| e != "partial"), "{copy:?}");
    let said = lines.iter().position(|l| l.contains(&format!("Saved a copy of your data to {} before updating it.", copy.display())));
    let took = lines.iter().position(|l| l.contains("took over"));
    assert!(said.is_some() && said < took, "C5a, then the takeover: {lines:?}");
    for f in DATABASES {
        let ok: String = frozen(&copy.join(f)).query_row("PRAGMA integrity_check", [], |r| r.get(0)).unwrap();
        assert_eq!(ok, "ok", "{f}");
    }
    same(&snapshots(copy, false), &before, "the copy is the install as 2.x left it");
    let digest: String = DATABASES.iter().map(|f| format!("{}  {f}\n", hex::encode(sha2::Sha256::digest(std::fs::read(copy.join(f)).unwrap())))).collect();
    assert_eq!(std::fs::read_to_string(copy.join("digest")).unwrap(), digest);

    // A restart of the install Rust now owns (lease `rust`) copies nothing.
    assert!(run_to_claim(dir.path()).contains("took over (AfterCrash)"));
    assert_eq!(backups(dir.path()), made, "no copy on a restart");

    restore(copy, dir.path());
    same(&snapshots(dir.path(), true), &before, "restored to the state 2.x left");
    assert_eq!(pending(dir.path()), pending_before, "and 2.x's own: every Rust migration pending again");
}

#[test]
fn a_handed_back_install_is_backed_up_with_its_tax_rows_and_refused_starts_add_one_copy_per_state() {
    let dir = common::v2_install();
    let c = rusqlite::Connection::open(dir.path().join(DATABASES[0])).unwrap();
    let s = seed::seed_kraken(&c, &seed::cipher());
    let bot = seed::insert_bot(&c, &s, &BotSpec::weekly(60.0, "2099-01-01 00:00:00"));
    let paths = deltabadger::store::Paths::from_env(&|_| None, dir.path());
    let now = chrono::Utc::now();
    let lock = deltabadger::lease::lock(&paths, now).unwrap();
    deltabadger::lease::claim(&lock, &c, &seed::cipher(), "test", now).unwrap();
    drop(lock);
    quiet_venue_jobs(dir.path());
    let handback = || { let out = bare(dir.path(), &["handback"]).output().unwrap(); assert_eq!(out.status.code(), Some(0), "{}", stderr(&out)); };
    handback();
    assert_eq!(lease_of(dir.path()).unwrap()["engine"], "none");
    // r7.1: what the user typed into the Polish report.
    c.execute("INSERT INTO rust_tax_pl_carry (user_id, year, costs, updated_at) VALUES (?1, 2024, '1234.56', '2026-11-01 10:00:00')", [s.user_id]).unwrap();
    let carry = |c: &rusqlite::Connection| -> Vec<(i64, i64, String)> {
        c.prepare("SELECT user_id, year, costs FROM rust_tax_pl_carry").unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(Result::unwrap).collect()
    };
    let typed = carry(&c);
    assert_eq!(typed.len(), 1);

    let said = run_to_claim(dir.path());
    let made = backups(dir.path());
    assert_eq!(made.len(), 1, "{made:?}");
    assert!(said.contains(&format!("Saved a copy of your data to {} before updating it.", made[0].display())) && said.contains("took over (AfterHandback)"), "{said}");
    assert_eq!(carry(&frozen(&made[0].join(DATABASES[0]))), typed, "the typed rows are in the copy");

    // Handed back again, now with a bot the assessment refuses: three refused starts, one new copy.
    handback();
    c.execute("UPDATE bots SET settings = json_set(settings, '$.future_price_drop_limited', json('true')) WHERE id = ?1", [bot]).unwrap();
    open_order(&c, &s, bot);
    for n in 1..=3 {
        let r = refused(dir.path(), &mut bare(dir.path(), &["serve"]));
        assert!(r.stderr.contains("future_price_drop_limited"), "start {n}: {}", r.stderr);
        assert_eq!(backups(dir.path()).len(), 2, "start {n}: {:?}", backups(dir.path()));
    }
    assert_eq!(lease_of(dir.path()).unwrap()["engine"], "none", "nothing claimed");
    // D-DROP-USERS-NAME: the refused starts left 2.x its users.name, the drop unrecorded.
    assert!(has_user_name(&c) && !drop_recorded(&c), "2.x's install keeps users.name");
    // A 2.x change that queued nothing (here a setting edited by hand) is a new state: a new copy.
    c.execute("UPDATE bots SET settings = json_set(settings, '$.quote_amount', 61) WHERE id = ?1", [bot]).unwrap();
    refused(dir.path(), &mut bare(dir.path(), &["serve"]));
    assert_eq!(backups(dir.path()).len(), 3);
    c.execute("INSERT INTO app_configs (key, value, created_at, updated_at) VALUES ('hand_edited', 'x', '2026-11-01', '2026-11-01')", []).unwrap();
    refused(dir.path(), &mut bare(dir.path(), &["serve"]));
    assert_eq!(backups(dir.path()).len(), 4);
    assert!(backups(dir.path()).iter().all(|b| b.extension().is_none_or(|e| e != "partial")));

    // The typed rows come back with a restore.
    c.execute("DELETE FROM rust_tax_pl_carry", []).unwrap();
    drop(c);
    restore(&made[0], dir.path());
    assert_eq!(carry(&rusqlite::Connection::open(dir.path().join(DATABASES[0])).unwrap()), typed);
}

/// r4.6: the assessment runs after the migrations, so a refused first start has migrated: the original, then the
/// migrated state, then nothing new.
#[test]
fn three_refused_starts_of_a_2x_install_keep_the_original_and_the_migrated_state() {
    let (dir, _) = two_x_install(true);
    let before = snapshots(dir.path(), true);
    for n in 1..=3 {
        let r = refused(dir.path(), &mut bare(dir.path(), &["serve"]));
        assert!(r.stderr.contains("future_price_drop_limited"), "start {n}: {}", r.stderr);
        assert_eq!(backups(dir.path()).len(), n.min(2), "start {n}: {:?}", backups(dir.path()));
    }
    same(&snapshots(&backups(dir.path())[0], false), &before, "the original");
    assert!(lease_of(dir.path()).is_none(), "nothing claimed");
}

#[test]
fn a_crash_mid_migrate_or_mid_backup_leaves_one_copy_per_state_and_no_partial() {
    let (dir, _) = two_x_install(false);
    let before = snapshots(dir.path(), true);
    // The same function on a separate copy of the untouched files: what the first backup must be, byte for byte.
    let pristine = tempfile::tempdir().unwrap();
    for f in DATABASES { std::fs::copy(dir.path().join(f), pristine.path().join(f)).unwrap(); }
    let deltabadger::store::Backup::Made(reference) = deltabadger::store::backup(&deltabadger::store::Paths::from_env(&|_| None, pristine.path()), chrono::Utc::now()).unwrap()
        else { panic!("a first backup is made") };

    let out = bare(dir.path(), &["run"]).env("DELTABADGER_TEST_ABORT", "mid-migrate").output().unwrap();
    assert!(!out.status.success());
    assert_eq!(backups(dir.path()).len(), 1);
    assert!(run_to_claim(dir.path()).contains("took over (FromV2)"));
    let made = backups(dir.path());
    assert_eq!(made.len(), 2, "the original and the half-migrated state: {made:?}");
    for f in DATABASES.iter().chain(&["digest"]) {
        assert!(std::fs::read(made[0].join(f)).unwrap() == std::fs::read(reference.join(f)).unwrap(), "{f}: the first copy is the untouched install's");
    }
    same(&snapshots(&made[0], false), &before, "the original");
    run_to_claim(dir.path());
    assert_eq!(backups(dir.path()), made, "a third start adds none");

    // Killed between the copy and its rename: the next start deletes the .partial and makes one complete copy.
    let (dir, _) = two_x_install(false);
    let before = snapshots(dir.path(), true);
    let untouched = files_of(dir.path());
    let out = bare(dir.path(), &["run"]).env("DELTABADGER_TEST_ABORT", "mid-backup").output().unwrap();
    assert!(!out.status.success());
    let left = backups(dir.path());
    assert!(left.len() == 1 && left[0].extension().is_some_and(|e| e == "partial"), "{left:?}");
    assert_eq!(files_of(dir.path()), untouched, "nothing migrated before the copy is complete");
    assert!(run_to_claim(dir.path()).contains("took over (FromV2)"));
    let made = backups(dir.path());
    assert!(made.len() == 1 && made[0].extension().is_none_or(|e| e != "partial"), "{made:?}");
    same(&snapshots(&made[0], false), &before, "the original");
}

// ---- D-DROP-USERS-NAME: users.name is dropped only once the install is Rust's --------------------------------------

const DROP_NAME: &str = "20261122000002";
fn has_user_name(c: &rusqlite::Connection) -> bool {
    c.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_xinfo('users') WHERE name = 'name')", [], |r| r.get(0)).unwrap()
}
fn drop_recorded(c: &rusqlite::Connection) -> bool {
    c.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'rust_schema_migrations')", [], |r| r.get::<_, bool>(0)).unwrap()
        && c.query_row("SELECT EXISTS(SELECT 1 FROM rust_schema_migrations WHERE version = ?1)", [DROP_NAME], |r| r.get(0)).unwrap()
}

/// A first takeover from 2.x that is refused (a bot the assessment refuses, with an open order) leaves 2.x its
/// users.name and the drop pending; every other migration applied. Once the bot is fixed, the start that claims drops it.
#[test]
fn a_refused_first_takeover_keeps_users_name_and_the_claim_drops_it() {
    let (dir, bot) = two_x_install(true);
    let c = rusqlite::Connection::open(dir.path().join(DATABASES[0])).unwrap();
    assert!(has_user_name(&c));
    let r = refused(dir.path(), &mut bare(dir.path(), &["serve"]));
    assert!(r.stderr.contains("future_price_drop_limited"), "{}", r.stderr);
    assert!(lease_of(dir.path()).is_none_or(|l| l["engine"] != "rust"), "nothing claimed");
    assert!(has_user_name(&c) && !drop_recorded(&c), "a refused takeover leaves 2.x its users.name");
    let waiting = pending(dir.path());
    assert!(waiting.len() == 1 && waiting[0].contains(DROP_NAME), "only the drop waits: {waiting:?}");
    // The bot fixed by hand in 2.x: the next start claims, and drops the column in that start.
    c.execute("UPDATE bots SET settings = json_remove(settings, '$.future_price_drop_limited') WHERE id = ?1", [bot]).unwrap();
    let said = run_to_claim(dir.path());
    assert!(said.contains("took over (FromV2)") && said.contains(&format!("applied Rust migration {DROP_NAME}")), "{said}");
    assert!(!has_user_name(&c) && drop_recorded(&c), "Rust's install has no users.name");
    assert!(pending(dir.path()).is_empty());
}

/// A start that stops after migrating and before its claim (abort point after-migrate) leaves the column and the lease
/// as 2.x had them; the next start's claim drops it.
#[test]
fn a_crash_between_migrate_and_claim_keeps_users_name() {
    let (dir, _) = two_x_install(false);
    let out = bare(dir.path(), &["run"]).env("DELTABADGER_TEST_ABORT", "after-migrate").output().unwrap();
    assert!(!out.status.success());
    let c = rusqlite::Connection::open(dir.path().join(DATABASES[0])).unwrap();
    assert!(lease_of(dir.path()).is_none_or(|l| l["engine"] != "rust"), "not claimed");
    assert!(has_user_name(&c) && !drop_recorded(&c));
    assert!(run_to_claim(dir.path()).contains("took over (FromV2)"));
    assert!(!has_user_name(&c) && drop_recorded(&c));
}

/// An install this build creates has no users.name, from its first start.
#[test]
fn a_new_install_has_no_users_name() {
    let dir = tempfile::tempdir().unwrap();
    let said = run_to_claim(dir.path());
    assert!(said.contains("set up a new install"), "{said}");
    let c = rusqlite::Connection::open(dir.path().join(DATABASES[0])).unwrap();
    assert!(!has_user_name(&c) && drop_recorded(&c));
    assert!(pending(dir.path()).is_empty());
}

/// C5b (r6 Q3 = a hard stop): no copy, no takeover. Unix only: it makes `backups/` read-only by mode bits.
#[cfg(unix)]
#[test]
fn a_start_that_cannot_back_up_stops_before_any_write() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, _) = two_x_install(false);
    snapshots(dir.path(), true);
    let shelf = dir.path().join("backups");
    std::fs::create_dir(&shelf).unwrap();
    std::fs::set_permissions(&shelf, std::fs::Permissions::from_mode(0o555)).unwrap();
    let before = files_of(dir.path());
    let c5b = format!("Deltabadger didn't start: it couldn't save a copy of your data to {} first (this folder can't be written to). \
                       Your data hasn't been changed. Make sure Deltabadger can write to this folder, then start it again.", shelf.display());
    let out = finished(&mut bare(dir.path(), &["run"]));
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains(&c5b), "{}", stderr(&out));
    let r = refused(dir.path(), &mut bare(dir.path(), &["serve"]));
    assert!(r.stderr.contains(&c5b), "{}", r.stderr);
    assert!(r.page.starts_with("HTTP/1.1 503") && r.page.contains(&deltabadger::web::i18n::escape(&c5b)), "{}", r.page);
    assert!(lease_of(dir.path()).is_none(), "nothing claimed");
    assert_eq!(files_of(dir.path()), before, "nothing migrated");
    assert!(backups(dir.path()).is_empty());
    std::fs::set_permissions(&shelf, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// PLAN-B2 B2-6 (item 11): a process killed after the claim committed and before 2.x's rows left the queue. The stop and
/// the line committed with the claim, the set names the rows, the rows are still queued; the next start deletes them and
/// stops, writes and counts nothing twice.
#[cfg(all(unix, debug_assertions))]
#[test]
fn a_crash_between_the_claim_and_the_queue_delete_acts_on_v2_jobs_once() {
    let (dir, bot) = two_x_install(false);
    let q = rusqlite::Connection::open(dir.path().join(DATABASES[1])).unwrap();
    let gid = serde_json::json!({ "_aj_globalid": format!("gid://deltabadger/Bots::DcaMultiAsset/{bot}") });
    let mut rows = vec![];
    for (class, args, exec) in [("Bot::StopJob", serde_json::json!([gid, { "stop_message_key": "bot.settings.extra_amount_limit.amount_spent", "_aj_ruby2_keywords": ["stop_message_key"] }]), "scheduled"),
                                ("Bot::ActionJob", serde_json::json!([gid]), "failed")] {
        q.execute("INSERT INTO solid_queue_jobs (queue_name, class_name, arguments, active_job_id, priority, created_at, updated_at) VALUES ('default', ?1, ?2, ?3, 0, '2026-09-30 11:00:00', '2026-09-30 11:00:00')",
                  rusqlite::params![class, serde_json::json!({ "job_class": class, "arguments": args }).to_string(), format!("job-{class}")]).unwrap();
        let id = q.last_insert_rowid();
        if exec == "failed" { q.execute("INSERT INTO solid_queue_failed_executions (job_id, error, created_at) VALUES (?1, 'pruned', '2026-09-30 11:00:00')", [id]).unwrap(); }
        else { q.execute("INSERT INTO solid_queue_scheduled_executions (job_id, queue_name, priority, scheduled_at, created_at) VALUES (?1, 'default', 0, '2026-10-07 10:00:00', '2026-09-30 11:00:00')", [id]).unwrap(); }
        rows.push(id);
    }
    drop(q);
    let out = bare(dir.path(), &["run"]).env("DELTABADGER_TEST_ABORT", "after-queue-commit").output().unwrap();
    assert!(!out.status.success(), "aborted: {}", stderr(&out));
    let state = || {
        let c = rusqlite::Connection::open(dir.path().join(DATABASES[0])).unwrap();
        let q = rusqlite::Connection::open(dir.path().join(DATABASES[1])).unwrap();
        let set: Option<String> = c.query_row("SELECT value FROM app_configs WHERE key = 'rust_v2_queue_done'", [], |r| r.get(0)).ok();
        let lines: Vec<String> = { let mut s = c.prepare("SELECT event FROM bot_activity_logs WHERE bot_id = ?1 ORDER BY id").unwrap(); s.query_map([bot], |r| r.get(0)).unwrap().map(Result::unwrap).collect() };
        let status: i64 = c.query_row("SELECT status FROM bots WHERE id = ?1", [bot], |r| r.get(0)).unwrap();
        let queued: i64 = q.query_row("SELECT count(*) FROM solid_queue_jobs", [], |r| r.get(0)).unwrap();
        (set, lines, status, queued)
    };
    let (set, lines, status, queued) = state();
    assert_eq!(set.map(|s| serde_json::from_str::<Vec<i64>>(&s).unwrap()), Some(rows.clone()), "the set committed with the claim");
    assert_eq!((lines.clone(), status, queued), (vec!["stopped".to_string(), "upgrade_order_unrecorded".to_string()], 2, 2), "stopped and the line, rows still queued");
    assert!(run_to_claim(dir.path()).contains("took over (AfterCrash)"));
    let (set, after, status, queued) = state();
    assert_eq!((set, after, status, queued), (None, lines, 2, 0), "the rows go; nothing twice");
}

/// A 2.x install whose user has stored history and no key, with 2.x's tracker jobs for that user still queued
/// (PLAN-B2 r3.3, r4.4, r4.5: a waiting LedgerJob, a failed ::Retry, a claimed BackfillJob).
#[cfg(unix)] // its only caller is unix-only
fn two_x_install_with_tracker_jobs() -> (tempfile::TempDir, i64, Vec<i64>) {
    let dir = common::v2_install_unmigrated();
    let c = rusqlite::Connection::open(dir.path().join(DATABASES[0])).unwrap();
    let s = seed::seed_kraken(&c, &seed::cipher());
    // Dated today: the backfill's own check (backfill::wanted) has no past day to sweep, so its run needs no market data.
    let today = deltabadger::codec::format_time(chrono::Utc::now());
    c.execute("INSERT INTO account_transactions (user_id, exchange_id, entry_type, base_currency, base_amount, quote_currency, quote_amount, transacted_at, raw_data, created_at, updated_at) \
               VALUES (?1, ?2, 0, 'BTC', '0.1', 'EUR', '5000', ?3, '{}', ?3, ?3)", rusqlite::params![s.user_id, s.exchange_id, today]).unwrap();
    c.execute("DELETE FROM api_keys", []).unwrap();
    let q = rusqlite::Connection::open(dir.path().join(DATABASES[1])).unwrap();
    let mut rows = vec![];
    for (class, args, exec) in [("Tracker::LedgerJob", serde_json::json!([s.user_id]), "ready"), ("Tracker::LedgerJob::Retry", serde_json::json!([s.user_id]), "failed"),
                                ("PortfolioSnapshot::BackfillJob", serde_json::json!([s.user_id, null]), "claimed")] {
        q.execute("INSERT INTO solid_queue_jobs (queue_name, class_name, arguments, active_job_id, priority, created_at, updated_at) VALUES ('default', ?1, ?2, ?3, 0, '2026-09-30 11:00:00', '2026-09-30 11:00:00')",
                  rusqlite::params![class, serde_json::json!({ "job_class": class, "arguments": args }).to_string(), format!("job-{class}")]).unwrap();
        let id = q.last_insert_rowid();
        let sql = match exec {
            "ready" => "INSERT INTO solid_queue_ready_executions (job_id, queue_name, priority, created_at) VALUES (?1, 'default', 0, '2026-09-30 11:00:00')",
            "failed" => "INSERT INTO solid_queue_failed_executions (job_id, error, created_at) VALUES (?1, 'pruned', '2026-09-30 11:00:00')",
            _ => "INSERT INTO solid_queue_claimed_executions (job_id, process_id, created_at) VALUES (?1, 7, '2026-09-30 11:00:00')",
        };
        q.execute(sql, [id]).unwrap();
        rows.push(id);
    }
    (dir, s.user_id, rows)
}

#[cfg(unix)] // its only caller is unix-only
fn v2_wakes(dir: &Path) -> Option<String> {
    rusqlite::Connection::open(dir.join(DATABASES[0])).unwrap().query_row("SELECT value FROM app_configs WHERE key = 'rust_v2_wakes'", [], |r| r.get(0)).ok()
}

/// `run` until every line in `until` has been logged (or 60 s), then SIGTERM; its lines.
#[cfg(unix)] // its only caller is unix-only
fn run_until(dir: &Path, until: &[String]) -> Vec<String> {
    let (mut child, rx) = spawn_logged(&mut bare(dir, &["run"]));
    let mut lines: Vec<String> = vec![];
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !until.iter().all(|u| lines.iter().any(|l| l.contains(u.as_str()))) && std::time::Instant::now() < deadline {
        if let Ok(line) = rx.recv_timeout(std::time::Duration::from_secs(1)) { lines.push(line); }
    }
    assert!(Command::new("kill").args(["-TERM", &child.0.id().to_string()]).status().unwrap().success());
    assert_eq!(exited(&mut child, std::time::Duration::from_secs(20)).code(), Some(0), "{lines:?}");
    lines
}

/// PLAN-B2 r3.3, r4.4 (B2-6b): 2.x's queued tracker work for a user with stored history and no key runs at the first
/// start (no precondition skips it), its job state records the runs, and the next start removes the entries and wakes
/// nothing again.
#[cfg(unix)]
#[test]
fn v2_tracker_jobs_for_a_user_without_a_key_run_after_the_takeover_and_leave_the_journal() {
    let (dir, user, _) = two_x_install_with_tracker_jobs();
    let ran = |job: &str| format!("[jobs] {job} Some(\"{user}\"):");
    let (ledger, backfill) = (ran("tracker_ledger"), ran("portfolio_backfill"));
    let lines = run_until(dir.path(), &[ledger.clone(), backfill.clone()]);
    assert!(lines.iter().any(|l| l.contains(&ledger)) && lines.iter().any(|l| l.contains(&backfill)), "{lines:?}");
    let c = rusqlite::Connection::open(dir.path().join(DATABASES[0])).unwrap();
    for job in ["tracker_ledger", "portfolio_backfill"] {
        assert!(deltabadger::jobs::state::read(&c, job, Some(&user.to_string())).unwrap().last_run_at.is_some(), "{job} ran: {lines:?}");
    }
    let q = rusqlite::Connection::open(dir.path().join(DATABASES[1])).unwrap();
    assert_eq!(q.query_row("SELECT count(*) FROM solid_queue_jobs", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    let journal: Vec<serde_json::Value> = serde_json::from_str(&v2_wakes(dir.path()).expect("journalled until the next start")).unwrap();
    assert_eq!(journal.iter().map(|w| w["job"].as_str().unwrap()).collect::<Vec<_>>(), ["tracker_ledger", "portfolio_backfill"], "LedgerJob and ::Retry are one");
    let again = run_until(dir.path(), &["running".to_string()]);
    assert_eq!(v2_wakes(dir.path()), None, "the runs are seen at the next start: {again:?}");
    assert!(!again.iter().any(|l| l.contains(&ledger) || l.contains(&backfill)), "nothing is woken again: {again:?}");
}

/// PLAN-B2 r3.3 (B2-6b): a process killed after the claim committed and before 2.x's wake rows left the queue. The
/// journal committed with the claim and names each job once; the next start deletes the rows and imports nothing again.
#[cfg(all(unix, debug_assertions))]
#[test]
fn a_crash_between_the_wake_journal_and_the_queue_delete_imports_nothing_twice() {
    let (dir, _, rows) = two_x_install_with_tracker_jobs();
    let out = bare(dir.path(), &["run"]).env("DELTABADGER_TEST_ABORT", "after-queue-commit").output().unwrap();
    assert!(!out.status.success(), "aborted: {}", stderr(&out));
    let journal = v2_wakes(dir.path()).expect("the journal committed with the claim");
    let c = rusqlite::Connection::open(dir.path().join(DATABASES[0])).unwrap();
    let set: String = c.query_row("SELECT value FROM app_configs WHERE key = 'rust_v2_queue_done'", [], |r| r.get(0)).unwrap();
    assert_eq!(serde_json::from_str::<Vec<i64>>(&set).unwrap(), rows);
    let q = rusqlite::Connection::open(dir.path().join(DATABASES[1])).unwrap();
    assert_eq!(q.query_row("SELECT count(*) FROM solid_queue_jobs", [], |r| r.get::<_, i64>(0)).unwrap(), 3, "rows still queued");
    assert!(run_to_claim(dir.path()).contains("took over (AfterCrash)"));
    assert_eq!(q.query_row("SELECT count(*) FROM solid_queue_jobs", [], |r| r.get::<_, i64>(0)).unwrap(), 0, "the rows go");
    assert_eq!(v2_wakes(dir.path()), Some(journal), "nothing journalled twice");
}

// A16b (PLAN-A16b-reset-password-command.md): `deltabadger reset-password <email> [--stdin | --generate]`, the process.
// The write itself (sessions, unlock, confirm, identity, pending 2FA) is in tests/accounts.rs.
mod reset_password {
    use super::*;
    use std::io::Write;

    pub const OLD: &str = "Correct-horse-9";
    pub const NEW: &str = "Another-horse-7";

    /// An install with the owner and one other account. Returns the owner's stored hash.
    pub fn install() -> (tempfile::TempDir, String) {
        let dir = common::v2_install();
        let c = rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap();
        let hash = deltabadger::crypto::hash_password(OLD).unwrap();
        for (email, hash) in [("owner@example.com", hash.as_str()), ("someone-else@example.com", "x")] {
            c.execute("INSERT INTO users (email, encrypted_password, admin, setup_completed, confirmed_at, created_at, updated_at) \
                       VALUES (?1, ?2, 1, 1, '2026-01-01 00:00:00', '2026-01-01 00:00:00', '2026-01-01 00:00:00')", (email, hash)).unwrap();
        }
        (dir, hash)
    }

    pub fn stored(dir: &Path) -> String {
        rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap()
            .query_row("SELECT encrypted_password FROM users WHERE email = 'owner@example.com'", [], |r| r.get(0)).unwrap()
    }

    /// The command with `input` on stdin (a pipe), no secret in its environment.
    pub fn with_stdin(dir: &Path, args: &[&str], input: &str) -> std::process::Output {
        let mut child = bare(dir, &[&["reset-password"], args].concat()).env_remove("SECRET_KEY_BASE")
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes()); // a refusal may exit before reading
        child.wait_with_output().unwrap()
    }

    /// Neither password, nor the stored hash, nor its salt, in anything the command printed.
    pub fn assert_silent(out: &std::process::Output, dir: &Path, secrets: &[&str]) {
        let all = format!("{}{}", String::from_utf8_lossy(&out.stdout), stderr(out));
        let hash = stored(dir);
        for secret in secrets.iter().copied().chain([hash.as_str(), &hash[..29], &hash[7..29]]) {
            assert!(!all.contains(secret), "{secret:?} printed: {all}");
        }
    }

    #[test]
    fn stdin_sets_the_password_and_says_so_without_printing_it() {
        let (dir, old_hash) = install();
        let log = dir.path().join("engine.log");
        let mut child = bare(dir.path(), &["reset-password", " Owner@Example.com ", "--stdin"]).env_remove("SECRET_KEY_BASE")
            .env("DELTABADGER_LOG_FILE", &log).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(format!("{NEW}\n").as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "password changed for owner@example.com; every session of that account is signed out\n");
        let hash = stored(dir.path());
        assert!(deltabadger::crypto::verify_password(NEW, &hash) && !deltabadger::crypto::verify_password(OLD, &hash));
        assert_ne!(hash[..29], old_hash[..29], "a new salt: every session of the account ends");
        assert_silent(&out, dir.path(), &[NEW, OLD, &old_hash]);
        assert!(!log.exists(), "the command writes no log file");
        // \r\n is a line ending too; spaces inside are kept.
        let out = with_stdin(dir.path(), &["owner@example.com", "--stdin"], "Two words-Here 7\r\n");
        assert!(out.status.success(), "{}", stderr(&out));
        assert!(deltabadger::crypto::verify_password("Two words-Here 7", &stored(dir.path())));
    }

    #[test]
    fn an_unknown_address_is_refused_and_no_account_is_named() {
        let (dir, hash) = install();
        let out = with_stdin(dir.path(), &["nobody@example.com", "--stdin"], &format!("{NEW}\n"));
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(stderr(&out), "deltabadger: no account with the email nobody@example.com; nothing was changed\n");
        assert!(out.stdout.is_empty());
        assert_eq!(stored(dir.path()), hash);
    }

    #[test]
    fn a_password_the_web_form_refuses_is_refused() {
        let (dir, hash) = install();
        for (password, words) in [("Short-1", "too short (minimum is 8 characters)"), ("alllowercase-and-long", "uppercase characters"), ("", "no password given")] {
            let out = with_stdin(dir.path(), &["owner@example.com", "--stdin"], &format!("{password}\n"));
            assert_eq!(out.status.code(), Some(1), "{password}");
            assert!(stderr(&out).contains(words) && stderr(&out).contains("nothing was changed"), "{password}: {}", stderr(&out));
            assert_silent(&out, dir.path(), &[password].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>());
            assert_eq!(stored(dir.path()), hash);
        }
        let out = with_stdin(dir.path(), &["owner@example.com", "--stdin"], &"Aa-1".repeat(300));
        assert!(stderr(&out).contains("too long"), "{}", stderr(&out));
        assert_eq!(stored(dir.path()), hash);
    }

    #[test]
    fn any_other_shape_is_the_usage_line_and_reads_nothing() {
        let (dir, hash) = install();
        for args in [&[][..], &["owner@example.com", "Another-horse-7"], &["owner@example.com", "--stdin", "--generate"], &["owner@example.com", "--password"],
                     &["a@example.com", "b@example.com"], &["--stdin"]] {
            let out = with_stdin(dir.path(), args, &format!("{NEW}\n"));
            assert_eq!(out.status.code(), Some(1), "{args:?}");
            assert!(stderr(&out).contains("usage: deltabadger reset-password <email> [--stdin | --generate]"), "{args:?}: {}", stderr(&out));
            assert!(!stderr(&out).contains(NEW), "{args:?}: an argument is never echoed");
            assert_eq!(stored(dir.path()), hash);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_non_utf8_argument_is_the_usage_line_and_never_printed() {
        use std::os::unix::ffi::OsStrExt;
        let (dir, hash) = install();
        let out = bare(dir.path(), &["reset-password", "owner@example.com"]).arg(std::ffi::OsStr::from_bytes(b"Secret-pw-9\xff"))
            .env_remove("SECRET_KEY_BASE").stdin(Stdio::null()).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
        assert!(stderr(&out).contains("usage: deltabadger reset-password") && !stderr(&out).contains("Secret-pw"), "{}", stderr(&out));
        assert_eq!(stored(dir.path()), hash);
    }

    #[test]
    fn stdin_is_read_to_its_first_line_only_so_an_open_pipe_is_not_waited_on() {
        let (dir, _) = install();
        let mut child = bare(dir.path(), &["reset-password", "owner@example.com", "--stdin"]).env_remove("SECRET_KEY_BASE")
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let mut pipe = child.stdin.take().unwrap();
        pipe.write_all(format!("{NEW}\n").as_bytes()).unwrap();
        pipe.flush().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() { break status }
            assert!(std::time::Instant::now() < deadline, "the command waited for the pipe to close");
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        drop(pipe);
        assert!(status.success());
        assert!(deltabadger::crypto::verify_password(NEW, &stored(dir.path())));
    }

    #[test]
    fn without_a_terminal_the_prompt_and_generate_refuse_and_stdin_refuses_a_terminal_only() {
        let (dir, hash) = install();
        let out = with_stdin(dir.path(), &["owner@example.com"], &format!("{NEW}\n{NEW}\n"));
        assert_eq!(out.status.code(), Some(1));
        assert!(stderr(&out).contains("stdin is not a terminal: use --stdin or --generate"), "{}", stderr(&out));
        let out = with_stdin(dir.path(), &["owner@example.com", "--generate"], "");
        assert_eq!(out.status.code(), Some(1));
        assert!(stderr(&out).contains("--generate prints the new password, so it needs a terminal"), "{}", stderr(&out));
        assert!(out.stdout.is_empty());
        assert_eq!(stored(dir.path()), hash);
    }

    #[test]
    fn a_missing_install_is_refused_and_nothing_is_created() {
        let dir = tempfile::tempdir().unwrap();
        let out = with_stdin(dir.path(), &["owner@example.com", "--stdin"], &format!("{NEW}\n"));
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "{}", stderr(&out));
    }

    /// The command is not an engine: it takes no engine lock, so it works while `serve` holds it (docker exec into the
    /// running container), under SQLite's own writer lock.
    #[test]
    fn it_works_while_an_engine_holds_the_install() {
        let (dir, _) = install();
        let paths = deltabadger::store::Paths::from_env(&|_: &str| None, dir.path());
        let _held = deltabadger::lease::lock(&paths, chrono::Utc::now()).unwrap();
        let out = with_stdin(dir.path(), &["owner@example.com", "--stdin"], &format!("{NEW}\n"));
        assert!(out.status.success(), "{}", stderr(&out));
        assert!(deltabadger::crypto::verify_password(NEW, &stored(dir.path())));
    }

    #[test]
    fn a_database_busy_past_the_timeout_is_refused_and_nothing_is_written() {
        let (dir, hash) = install();
        let c = rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap();
        c.execute_batch("BEGIN IMMEDIATE").unwrap();
        let out = with_stdin(dir.path(), &["owner@example.com", "--stdin"], &format!("{NEW}\n"));
        c.execute_batch("ROLLBACK").unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(stderr(&out).contains("the database is busy; try again in a moment. Nothing was changed"), "{}", stderr(&out));
        assert_eq!(stored(dir.path()), hash);
    }

    #[cfg(unix)]
    #[test]
    fn it_works_while_serve_runs() {
        let (dir, _) = install();
        let port = free_port();
        let mut serve = bare(dir.path(), &["serve"]).env("PORT", port.to_string()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let up = (0..600).any(|_| { std::thread::sleep(std::time::Duration::from_millis(100)); http_up(port).is_some() });
        let out = with_stdin(dir.path(), &["owner@example.com", "--stdin"], &format!("{NEW}\n"));
        unsafe { libc::kill(serve.id() as i32, libc::SIGTERM); }
        let _ = serve.wait();
        assert!(up, "serve answered");
        assert!(out.status.success(), "{}", stderr(&out));
        assert!(deltabadger::crypto::verify_password(NEW, &stored(dir.path())));
    }

    /// The prompt, on a pseudo-terminal as `docker exec -it` gives one.
    #[cfg(unix)]
    mod terminal {
        use super::*;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::sync::{Arc, Mutex};

        struct Pty { master: OwnedFd, slave: OwnedFd, seen: Arc<Mutex<Vec<u8>>>, stop: Arc<std::sync::atomic::AtomicBool>, reader: std::thread::JoinHandle<()>, child: std::process::Child }

        fn modes(fd: i32) -> (libc::tcflag_t, libc::tcflag_t) {
            let mut t: libc::termios = unsafe { std::mem::zeroed() };
            assert_eq!(unsafe { libc::tcgetattr(fd, &mut t) }, 0);
            (t.c_lflag & (libc::ECHO | libc::ICANON | libc::ISIG), t.c_iflag)
        }

        /// The command on a terminal: stdin and stderr always, stdout too when `stdout_terminal`.
        fn spawn(dir: &Path, args: &[&str], stdout_terminal: bool) -> Pty {
            let (mut m, mut s) = (0, 0);
            assert_eq!(unsafe { libc::openpty(&mut m, &mut s, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) }, 0);
            let (master, slave) = unsafe { (OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(s)) };
            let fd = || Stdio::from(slave.try_clone().unwrap());
            let child = bare(dir, &[&["reset-password"], args].concat()).env_remove("SECRET_KEY_BASE")
                .stdin(fd()).stderr(fd()).stdout(if stdout_terminal { fd() } else { Stdio::piped() }).spawn().unwrap();
            let (seen, stop) = (Arc::new(Mutex::new(vec![])), Arc::new(std::sync::atomic::AtomicBool::new(false)));
            let (read_fd, into, until) = (master.as_raw_fd(), seen.clone(), stop.clone());
            let reader = std::thread::spawn(move || {
                let mut buf = [0u8; 1024];
                while !until.load(std::sync::atomic::Ordering::SeqCst) {
                    let mut p = libc::pollfd { fd: read_fd, events: libc::POLLIN, revents: 0 };
                    if unsafe { libc::poll(&mut p, 1, 50) } <= 0 { continue }
                    let n = unsafe { libc::read(read_fd, buf.as_mut_ptr().cast(), buf.len()) };
                    if n <= 0 { break }
                    into.lock().unwrap().extend_from_slice(&buf[..n as usize]);
                }
            });
            Pty { master, slave, seen, stop, reader, child }
        }

        impl Pty {
            fn seen(&self) -> String { String::from_utf8_lossy(&self.seen.lock().unwrap()).to_string() }
            fn wait_for(&self, text: &str) {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
                while !self.seen().contains(text) { assert!(std::time::Instant::now() < deadline, "never saw {text:?}: {:?}", self.seen()); std::thread::sleep(std::time::Duration::from_millis(20)); }
            }
            fn type_bytes(&self, bytes: &[u8]) {
                assert_eq!(unsafe { libc::write(self.master.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) }, bytes.len() as isize);
            }
            /// The exit, what the terminal showed, the piped stdout, and the terminal's modes once the command ended: read
            /// here, while the master is open (on Linux the slave hangs up once the master closes, and tcgetattr fails).
            fn finish(mut self) -> (std::process::ExitStatus, String, String, (libc::tcflag_t, libc::tcflag_t)) {
                let status = self.child.wait().unwrap();
                let after = modes(self.slave.as_raw_fd());
                std::thread::sleep(std::time::Duration::from_millis(200));
                self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
                // Joined before the master closes: a reader still polling its fd number would read the next pty's
                // prompt (Linux hands the number straight back to the next openpty) into this one's buffer.
                let Pty { reader, mut child, seen, .. } = self;
                reader.join().unwrap();
                let seen = String::from_utf8_lossy(&seen.lock().unwrap()).to_string();
                let mut piped = String::new();
                if let Some(mut out) = child.stdout.take() { std::io::Read::read_to_string(&mut out, &mut piped).unwrap(); }
                (status, seen, piped, after)
            }
        }

        #[test]
        fn typed_twice_with_echo_off_sets_it_and_the_terminal_is_left_as_it_was() {
            let (dir, hash) = install();
            let pty = spawn(dir.path(), &["owner@example.com"], true);
            let before = modes(pty.slave.as_raw_fd());
            pty.wait_for("New password for owner@example.com: ");
            pty.type_bytes(b"Another-horse-7x\x7f\r"); // a typo, rubbed out
            pty.wait_for("Again: ");
            pty.type_bytes(format!("{NEW}\r").as_bytes());
            let (status, seen, _, after) = pty.finish();
            assert!(status.success(), "{seen}");
            assert!(seen.contains("password changed for owner@example.com"), "{seen}");
            assert!(!seen.contains("horse"), "nothing typed is echoed: {seen:?}");
            assert_eq!(after, before);
            assert!(deltabadger::crypto::verify_password(NEW, &stored(dir.path())));
            assert_ne!(stored(dir.path()), hash);
        }

        #[test]
        fn two_different_passwords_change_nothing() {
            let (dir, hash) = install();
            let pty = spawn(dir.path(), &["owner@example.com"], true);
            pty.wait_for("New password for owner@example.com: ");
            pty.type_bytes(format!("{NEW}\r").as_bytes());
            pty.wait_for("Again: ");
            pty.type_bytes(b"Another-horse-8\r");
            let (status, seen, _, _) = pty.finish();
            assert_eq!(status.code(), Some(1));
            assert!(seen.contains("deltabadger: the passwords didn't match; nothing was changed"), "{seen}");
            assert!(!seen.contains("horse"), "{seen:?}");
            assert_eq!(stored(dir.path()), hash);
        }

        #[test]
        fn ctrl_c_ctrl_backslash_ctrl_z_and_sigterm_cancel_and_restore_the_terminal() {
            let (dir, hash) = install();
            for key in [Some(3u8), Some(0x1c), Some(0x1a), None] {
                let pty = spawn(dir.path(), &["owner@example.com"], true);
                let before = modes(pty.slave.as_raw_fd());
                pty.wait_for("New password for owner@example.com: ");
                pty.type_bytes(b"Another-");
                match key {
                    Some(k) => pty.type_bytes(&[k]),
                    None => { std::thread::sleep(std::time::Duration::from_millis(200)); unsafe { libc::kill(pty.child.id() as i32, libc::SIGTERM); } }
                }
                let (status, seen, _, after) = pty.finish();
                assert_eq!(status.code(), Some(130), "{key:?}: {seen}");
                if key.is_some() { assert!(seen.contains("cancelled; nothing was changed"), "{key:?}: {seen}") }
                assert_eq!(after, before, "{key:?}: the terminal is restored");
                assert_eq!(stored(dir.path()), hash, "{key:?}");
            }
        }

        #[test]
        fn generate_prints_the_new_password_once_on_the_terminal() {
            let (dir, hash) = install();
            let pty = spawn(dir.path(), &["owner@example.com", "--generate"], true);
            let (status, seen, _, _) = pty.finish();
            assert!(status.success(), "{seen}");
            let line = seen.lines().find_map(|l| l.strip_prefix("new password: ")).unwrap_or_else(|| panic!("{seen}")).trim().to_string();
            assert!(line.len() >= 41, "{line}");
            assert_eq!(seen.matches(line.as_str()).count(), 1);
            let now = stored(dir.path());
            assert!(deltabadger::crypto::verify_password(&line, &now));
            assert!(!seen.contains(&now) && !seen.contains(&hash));
            // Its stdout a pipe (docker logs, a file): refused before anything is written.
            let pty = spawn(dir.path(), &["owner@example.com", "--generate"], false);
            let (status, seen, piped, _) = pty.finish();
            assert_eq!(status.code(), Some(1), "{seen}");
            assert!(piped.is_empty());
            assert_eq!(stored(dir.path()), now);
        }

        #[test]
        fn stdin_refuses_a_terminal() {
            let (dir, hash) = install();
            let pty = spawn(dir.path(), &["owner@example.com", "--stdin"], true);
            let (status, seen, _, _) = pty.finish();
            assert_eq!(status.code(), Some(1));
            assert!(seen.contains("--stdin reads a pipe; leave it off to be asked on the terminal"), "{seen}");
            assert_eq!(stored(dir.path()), hash);
        }
    }
}
