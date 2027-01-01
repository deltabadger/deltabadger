//! `deltabadger check | run | handback | serve | sync | repair-binance-history | binance-backfill | resolve-withdrawal | resolve-placement | reconcile-order | decide`.
//! - check: take the engine lock, check the install read-only, list the Rust migrations `run`/`serve`
//!   would apply, and report on an in-memory copy with them applied (with SECRET_KEY_BASE, after the same secret check
//!   `run`/`serve` make), and exit.
//! - run: take the install over from 2.x and trade its eligible bots until SIGTERM/SIGINT.
//! - handback: settle every unresolved order, then return the install to 2.x. It refuses while `run` or `serve` runs.
//! - serve: `run` with the web UI in the same process: it takes the install over and trades its eligible bots while
//!   serving the UI, until SIGTERM/SIGINT stops both. Like `run`, it needs a `handback` before 2.x starts again.
//! - sync ledger|balances [<api_key_id>]: one tracker sync by hand, under the engine lock, and exit.
//! - binance-backfill <api_key_id> <SYMBOL>...: under the engine lock, each named Binance pair's trades older than its
//!   oldest stored one (2.x kept a pair's 500 newest), read and stored; refused where a file import holds its coins.
//! - reset-password <email> [--stdin | --generate]: set an account's password from the install's shell (PLAN-A16b,
//!   D-RESET-PASSWORD-COMMAND), asked twice on the terminal, read from a pipe, or made and printed once to a terminal.
//!   Not an engine: it takes no engine lock and writes one short transaction while `serve` runs (`reset_password`).
//! - encryption-report [--published] | encryption-reset [--confirm clear-credentials] [--published] |
//!   encryption-derived-keys: 2.x's deltabadger:encryption:* tasks (PLAN-A29, deltabadger::rotation). The report and
//!   derived-keys only read; the reset takes the engine lock and clears every stored credential in one transaction.
//!
//! - export: the download of a stopped copy, in launchpad's scratch container only (PLAN-B4b, deltabadger::export): reads
//!   /app/storage, writes /export, needs no secret. Exit 0 published, 1 refused, 65 a copy this build can't read, 2 else.
//!
//! Env: STORAGE_DIR (default ./storage), DATABASE_PATH and QUEUE_DATABASE_PATH; run, handback and serve also need
//! SECRET_KEY_BASE (and ACTIVE_RECORD_ENCRYPTION_* where the instance sets them). serve also reads PORT (default 3000),
//! APP_ROOT_URL, FORCE_SSL, BEHIND_PROXY, CLOUDFLARE_EDGE_SECRET and MARKET_DATA_URL. run and serve send the bots' mail and read what 2.x
//! reads for it: SMTP_ADDRESS, SMTP_PORT, SMTP_DOMAIN, SMTP_USER_NAME, SMTP_PASSWORD, NOTIFICATIONS_SENDER, APP_ROOT_URL
//! and FORCE_SSL. Without data-api, run and serve import db/seed_data/catalogue.json.gz at start and the public catalogue
//! snapshot daily from IBKR_CATALOGUE_URL (default data.deltabadger.com's; `off` turns it off). DELTABADGER_PLATFORM=umbrel
//! words the refusal of an older install for Umbrel. The desktop app sets three more for serve (PLAN-B6): BINDING (the
//! listen address, default 0.0.0.0), DELTABADGER_READY_TOKEN (`/ui-ready` answers `ready <token> app|refused|starting`)
//! and DELTABADGER_STOP_ON_STDIN_EOF=1 (stdin's end stops serve as SIGTERM does, deltabadger::stop). With
//! DELTABADGER_LOG_FILE, run and serve write their lines to that file instead of stdout and stderr (deltabadger::logger).
//! Under DELTABADGER_PLATFORM=desktop, serve's refusal page says why in the desktop user's words (`Desktop`).
//! On every platform /service-worker.js answers a worker that removes itself.
//!
//! Files: on an empty STORAGE_DIR, `run` and `serve` create the install under the engine lock (store::bootstrap: the
//! primary, seeded and owned by Rust from its first commit, and an empty queue; never cache or cable). Every other
//! command refuses a missing install and never creates a database file (`check` may create the directory and the lock
//! file). A 2.x install keeps the files 2.x created. `run` and `serve` apply Rust's migrations (store::migrate);
//! `resolve-withdrawal` migrates too but never creates an install.
/// Cargo.toml says why. Windows keeps its own allocator (jemalloc does not build with MSVC).
#[cfg(unix)]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

use deltabadger::crypto::{Cipher, EncryptionKeys};
use deltabadger::engine::eligibility::{check_install_at, Refusal};
use deltabadger::engine::run::Engine;
use deltabadger::engine::{handover, log, Clock, EngineError, SystemClock};
use deltabadger::jobs;
use deltabadger::lease::{self, EngineLock, LeaseError};
use deltabadger::store::{self, Paths, StoreError};
use deltabadger::supervisor::{self, Ended};
use deltabadger::venue::alpaca::LiveFactory;

const EXIT_REFUSED: i32 = 1;
const EXIT_ENGINE_ERROR: i32 = 2;

fn main() {
    let env = |k: &str| std::env::var(k).ok();
    // First, for every command: an engine of an installed desktop app holds that app's update lock while it runs, so the
    // app is never replaced under it (PLAN-B7 r3.2). Released by the OS when the process ends.
    let _installed_app = deltabadger::bundle::enter(&env).unwrap_or_else(|line| { deltabadger::eline!("deltabadger: {line}"); std::process::exit(1) });
    match std::env::args().nth(1).as_deref() {
        Some("check") => {
            refuse_url_overrides(&env);
            let paths = paths(&env);
            let _lock = take_lock(&paths);
            let report = store::check(&paths).unwrap_or_else(|e| refuse_store(e, &paths, &env));
            for version in &report.pending_rust { println!("pending Rust migration {version}: run or serve applies it"); }
            // What `run` and `serve` will start from (PLAN-B2 r1.9, r2.2): the files copied into memory, the secret checked
            // as they check it, then this build's pending migrations applied to the copy. The files are only read.
            let copy = store::copy_in_memory(&paths).unwrap_or_else(|e| refuse_store(e, &paths, &env));
            let cipher = env("SECRET_KEY_BASE").filter(|s| !s.trim().is_empty()).map(|secret| {
                let cipher = Cipher::new(&EncryptionKeys::resolve(&env, &secret).unwrap_or_else(|_| fail("index encryption configuration unreadable")));
                if !deltabadger::crypto::reads_install(&copy.primary, &cipher).unwrap_or_else(|e| fail(&format!("{e}"))) { fail(WRONG_SECRET) }
                cipher
            });
            if cipher.is_none() { println!("{SECRET_NOT_CHECKED}"); }
            store::migrate_copy(&copy).unwrap_or_else(|e| refuse_store(e, &paths, &env));
            // The takeover's own refusal, before everything it would judge after it.
            if let Some(refusal) = handover::start_refusal(&copy, cipher.as_ref(), chrono::Utc::now()).unwrap_or_else(|e| fail(&Refusal::Failed(e).message())) { fail(&refusal) }
            let c = copy.primary;
            if let Some(cipher) = &cipher {
                deltabadger::engine::provider::bind(&c,cipher,&env).unwrap_or_else(|_|fail("index configuration reader unavailable"));
            }
            // Every background job's last run and every reference source's age (informational, no keys needed).
            for (name, s) in match deltabadger::jobs::state::all(&c){Ok(states)=>states,Err(_)=>fail("cannot read job state")} { let description=if ["ledger_sync","balance_sync","api_key_validator"].iter().any(|job|name.starts_with(job)){s.describe_venue()}else{s.describe()};println!("job {name}: {description}"); }
            for line in deltabadger::engine::staleness::report(&c, chrono::Utc::now()).unwrap_or_default() { println!("reference {line}"); }
            for (id, _) in deltabadger::engine::index::resync_marked(&c).unwrap_or_default() { println!("resync bot {id}: a composition resync is pending"); }
            // The words `serve` refuses with too (Refusal::message). Stale or unstamped reference data is noted, never refused.
            // The takeover's set-aside on the copy (PLAN-B2 r1.9): the bots `serve` will stop, then what it would refuse.
            let now = chrono::Utc::now();
            // Stale or unstamped reference data, noted on every install (D-UPGRADE-FRESHNESS-AT-TICK).
            for note in check_install_at(&c, now).map(|r| r.notes).unwrap_or_default() { println!("note: {note}"); }
            // On a transaction of the copy (a rule's log needs one); the copy is dropped unwritten either way. The check is the
            // start's own (handover::startup_report: an engine-owned install's restart checks no flip target); without the
            // secret the lease can't be read, and the takeover's is used.
            let tx = deltabadger::engine::model::immediate(&c).unwrap_or_else(|e| fail(&format!("{e:?}")));
            let report = |c: &rusqlite::Connection| match &cipher { Some(cipher) => handover::startup_report(c, cipher, now), None => check_install_at(c, now) };
            match deltabadger::engine::set_aside::apply(&tx, cipher.as_ref(), &report, now) {
                Ok(Ok(plan)) => {
                    for id in &plan.converted { println!("{}", deltabadger::engine::set_aside::would_convert(&tx, *id).unwrap_or_else(|e| fail(&format!("{e:?}")))); }
                    for bot in &plan.indexes { println!("{}", deltabadger::engine::index_bot::would_convert(&tx, bot).unwrap_or_else(|e| fail(&format!("{e:?}")))); }
                    for (id, why) in &plan.indexes_kept { println!("{}", deltabadger::engine::index_bot::would_keep(&tx, *id, *why).unwrap_or_else(|e| fail(&format!("{e:?}")))); }
                    for aside in &plan.bots { println!("{}", deltabadger::engine::set_aside::would_stop(aside)); }
                    match plan.report.refusal() {
                        Ok(eligible) => println!("ready: {} bot(s) this engine can run", eligible.len()),
                        Err(refusal) => fail(&refusal.message()),
                    }
                }
                Ok(Err(hard)) => fail(&deltabadger::engine::set_aside::hard_stop(&hard)),
                Err(e) => fail(&Refusal::Failed(e).message()),
            }
        }
        Some("run") => std::process::exit(run_engine(&env)),
        Some("handback") => std::process::exit(hand_back(&env)),
        Some("sync") => std::process::exit(sync_by_hand(&env)),
        Some("repair-binance-history") => std::process::exit(repair_binance_history(&env)),
        Some("binance-backfill") => std::process::exit(binance_backfill(&env)),
        Some("serve") => std::process::exit(serve(&env)),
        Some("reset-password") => reset_password(&env),
        #[cfg(unix)]
        Some("export") => {
            match deltabadger::export::run(&deltabadger::export::Scratch::container(), &env, chrono::Utc::now()) {
                Ok(lines) => for line in lines { println!("{line}") },
                Err(e) => { deltabadger::eline!("deltabadger export: {}", e.message()); std::process::exit(e.exit_code()) }
            }
        }
        Some("encryption-report") => encryption_report(&env),
        Some("encryption-reset") => encryption_reset(&env),
        Some("encryption-derived-keys") => encryption_derived_keys(&env),
        Some("resolve-withdrawal") => {
            use deltabadger::engine::withdrawal::{self,Target};
            let args:Vec<String>=std::env::args().skip(2).collect();
            let (target,resolution)=withdrawal::parse_cli(&args).unwrap_or_else(|e|fail(&format!("{e:?}")));
            refuse_url_overrides(&env);
            let paths=paths(&env);
            let lock=take_lock(&paths);
            let secret=env("SECRET_KEY_BASE").unwrap_or_else(||fail("SECRET_KEY_BASE is required"));
            let keys=EncryptionKeys::resolve(&env,&secret).unwrap_or_else(|_|fail("encryption configuration unreadable"));
            let cipher=Cipher::new(&keys);
            check_readable(&paths,&cipher,&env);
            store::migrate_unowned(&paths,&lock,owned_by_rust(&paths,&cipher)).unwrap_or_else(|e|refuse_store(e, &paths, &env));
            let o=store::open(&paths).unwrap_or_else(|e|refuse_store(e, &paths, &env));
            if let Target::V2List(id)=target {
                let tx=deltabadger::engine::model::immediate(&o.primary).unwrap_or_else(|e|fail(&format!("{e:?}")));
                deltabadger::engine::rules::seed_v2_ids(&tx, chrono::Utc::now()).unwrap_or_else(|e|fail(&format!("{e:?}")));
                tx.commit().unwrap_or_else(|e|fail(&format!("{e:?}")));
                for (attempt,rule) in deltabadger::engine::rules::open_attempts(&o.primary,Some(id)).unwrap_or_else(|e|fail(&format!("{e:?}"))) {println!("rule {rule}: 2.x attempt {attempt}");}
            } else {
                withdrawal::resolve(&o.primary,&o.queue,&cipher,target,resolution,chrono::Utc::now()).unwrap_or_else(|e|fail(&format!("{e:?}")));
                deltabadger::engine::rules::finish_cleanup(&o.primary,&o.queue,chrono::Utc::now()).unwrap_or_else(|e|fail(&format!("{e:?}")));
                println!("resolved");
            }
        }
        Some("resolve-placement") => {
            const USAGE: &str = "usage: deltabadger resolve-placement <bot_id> <client_order_id> --placed <order_id> | --not-placed";
            let args: Vec<String> = std::env::args().skip(2).collect();
            let bot_id: i64 = args.first().and_then(|a| a.parse().ok()).unwrap_or_else(|| fail(USAGE));
            // Without the client order id nothing is settled: the bot's unresolved order is named, to check and answer for.
            let (named, order_id) = match args[1..].iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
                ["--placed", id] => (None, Some(id.to_string())),
                ["--not-placed"] => (None, None),
                [order, "--placed", id] => (Some(order.to_string()), Some(id.to_string())),
                [order, "--not-placed"] => (Some(order.to_string()), None),
                _ => fail(USAGE),
            };
            let (_lock, o, cipher) = open_install(&env, false);
            let bot = deltabadger::engine::model::load_bot(&o.primary, bot_id).unwrap_or_else(|e| fail(&format!("{e:?}")));
            let Some(placed) = bot.rust_placement() else { fail(&format!("bot {bot_id} has no unresolved order")) };
            let account_id = deltabadger::engine::placement::placed_account(&o.primary, &bot, &placed).unwrap_or_else(|e| fail(&format!("{e:?}")));
            let Some(cl_ord_id) = named else {
                fail(&format!("bot {bot_id}'s unresolved order is {} ({} {}, sent {}). Check it on the exchange, then run: deltabadger resolve-placement {bot_id} {} --placed <order_id> | --not-placed",
                    placed["cl_ord_id"].as_str().unwrap_or_default(), placed["side"].as_str().unwrap_or("buy"), placed["symbol"].as_str().unwrap_or_default(), placed["at"].as_str().unwrap_or_default(),
                    placed["cl_ord_id"].as_str().unwrap_or_default()))
            };
            let not_placed = order_id.is_none();
            let answer = deltabadger::engine::placement::Answer { cl_ord_id, account_id, order_id };
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a tokio runtime");
            use deltabadger::engine::placement::Settled;
            match rt.block_on(async { deltabadger::engine::run::settle_answer(&o.primary, &LiveFactory::for_install(&o.primary, &cipher), &cipher, bot_id, &answer, true, &SystemClock).await }) {
                Ok(Settled::Placed(_)) if not_placed => println!("resolved: the exchange has the order after all, and it is recorded"),
                Ok(Settled::Placed(_) | Settled::NotPlaced) => println!("resolved"),
                Ok(Settled::NotPlacedUnchecked) => println!("resolved as not placed; the exchange could not be checked"),
                Ok(Settled::Unreached) => fail("the exchange could not be checked; nothing was changed"),
                Ok(Settled::Unread) => fail("that order could not be read from the exchange (no such id, or no answer); nothing was changed"),
                Ok(Settled::Mismatch) => fail("that order is not the one this bot sent (reference, pair, side or size), or it is recorded already; nothing was changed"),
                Ok(Settled::Gone) => fail("that is not the bot's unresolved order; nothing was changed"),
                Ok(Settled::TooEarly) => fail("the order is too recent to answer for (22 minutes at most); nothing was changed"),
                Err(e) => fail(&format!("{e:?}")),
            }
        }
        Some("reconcile-order") => {
            const USAGE: &str = "usage: deltabadger reconcile-order <transaction_id> --evidence <file>";
            let args: Vec<String> = std::env::args().skip(2).collect();
            let (tx_id, file) = match args.as_slice() {
                [tx, flag, file] if flag == "--evidence" => (tx.parse::<i64>().unwrap_or_else(|_| fail(USAGE)), file),
                _ => fail(USAGE),
            };
            refuse_url_overrides(&env);
            let text = std::fs::metadata(file).ok().filter(|m| m.len() <= 1 << 20).and_then(|_| std::fs::read_to_string(file).ok())
                .unwrap_or_else(|| fail(&format!("{file}: unreadable, or larger than 1 MiB")));
            let storage = env("STORAGE_DIR").unwrap_or_else(|| "storage".into());
            let paths = Paths::from_env(&env, storage.as_ref());
            let _lock = lease::lock(&paths, chrono::Utc::now()).unwrap_or_else(|e| fail(&format!("{e:?}")));
            let o = store::open(&paths).unwrap_or_else(|e| refuse_store(e, &paths, &env));
            match deltabadger::engine::reconcile::by_operator(&o.primary, tx_id, &text, chrono::Utc::now()) {
                Ok(deltabadger::engine::reconcile::Operator::Reconciled) => println!("reconciled"),
                Ok(deltabadger::engine::reconcile::Operator::AlreadyReconciled) => println!("already reconciled"),
                Err(deltabadger::engine::EngineError::Data(m)) => fail(&m),
                Err(e) => fail(&format!("{e:?}")),
            }
        }
        Some("decide") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let out = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
                ["run", dir] => rt.block_on(deltabadger::parity::decide(std::path::Path::new(dir))).unwrap_or_else(|e| fail(&format!("{e:?}"))),
                ["plan", src, tickers, out, now] => {
                    let tickers = std::fs::read_to_string(tickers).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| fail("tickers.json is unreadable"));
                    let now = now.parse().unwrap_or_else(|_| fail("<now> must be RFC 3339, e.g. 2026-09-10T00:00:00Z"));
                    let n = deltabadger::parity::plan_copy(std::path::Path::new(src), &tickers, std::path::Path::new(out), now).unwrap_or_else(|e| fail(&format!("{e:?}")));
                    serde_json::json!({ "planned": n })
                }
                _ => fail("usage: deltabadger decide run <scenario_dir> | decide plan <src> <tickers.json> <out> <now>"),
            };
            println!("{}", serde_json::to_string_pretty(&out).unwrap());
        }
        _ => println!(
            "deltabadger {}\nusage: deltabadger check | run | handback | serve | sync ledger|balances [<api_key_id>] | reset-password <email> [--stdin | --generate] | encryption-report [--published] | encryption-reset [--confirm clear-credentials] [--published] | encryption-derived-keys | repair-binance-history --dry-run|--apply|--inventory | binance-backfill <api_key_id> <SYMBOL>... | resolve-withdrawal <rule_id> --sent <id> | --not-sent | resolve-placement <bot_id> <client_order_id> --placed <order_id> | --not-placed | reconcile-order <transaction_id> --evidence <file> | decide run <dir> | decide plan <src> <tickers.json> <out> <now>",
            deltabadger::VERSION
        ),
    }
}

/// `deltabadger reset-password` (PLAN-A16b). The engine lock keeps two engines off one install; this is not one: it
/// writes only `users`, in one IMMEDIATE transaction under SQLite's writer lock as a web request does, so it works in the
/// running container (`docker exec`). The password is never an argument, never printed (a generated one aside, once, to a
/// terminal) and never logged; nothing encrypted is read, so no secret is needed.
fn reset_password(env: &dyn Fn(&str) -> Option<String>) {
    use deltabadger::password_input::{self as input, Refused};
    use deltabadger::web::password::{owner_lookup, policy_message, reset_by_owner, OwnerReset};
    use std::io::IsTerminal;
    const USAGE: &str = "usage: deltabadger reset-password <email> [--stdin | --generate]";
    enum Source { Prompt, Stdin, Generate }
    // args_os: a non-UTF-8 argument (a password typed by mistake) is the usage line, never printed (args() panics with it).
    let args: Vec<String> = std::env::args_os().skip(2).map(|a| a.into_string().unwrap_or_else(|_| fail(USAGE))).collect();
    let (email, source) = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [email] if !email.starts_with('-') => (email.to_string(), Source::Prompt),
        [email, "--stdin"] if !email.starts_with('-') => (email.to_string(), Source::Stdin),
        [email, "--generate"] if !email.starts_with('-') => (email.to_string(), Source::Generate),
        _ => fail(USAGE),
    };
    match source {
        Source::Prompt if !std::io::stdin().is_terminal() => fail("stdin is not a terminal: use --stdin or --generate"),
        Source::Stdin if std::io::stdin().is_terminal() => fail("--stdin reads a pipe; leave it off to be asked on the terminal"),
        Source::Generate if !std::io::stdout().is_terminal() => fail("--generate prints the new password, so it needs a terminal; nothing was changed"),
        _ => {}
    }
    refuse_url_overrides(env);
    let paths = paths(env);
    let o = store::open(&paths).unwrap_or_else(|e| refuse_store(e, &paths, env));
    let busy = |e: &deltabadger::web::WebError| matches!(e, deltabadger::web::WebError::Engine(EngineError::Sqlite(rusqlite::Error::SqliteFailure(f, _)))
                                                       if matches!(f.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked));
    let refuse_db = |e: deltabadger::web::WebError| -> ! {
        if busy(&e) { fail("the database is busy; try again in a moment. Nothing was changed") }
        fail(&format!("cannot change the password: {}; nothing was changed", web_problem(e)))
    };
    let email = deltabadger::v2::strip(&email).to_lowercase();
    let Some(user_id) = owner_lookup(&o.primary, &email).unwrap_or_else(|e| refuse_db(e)) else {
        fail(&format!("no account with the email {email}; nothing was changed"))
    };
    let password = match source {
        Source::Prompt => input::prompt_twice(&format!("New password for {email}: ")),
        Source::Stdin => input::read_line(&mut std::io::stdin().lock()),
        Source::Generate => Ok(input::generate()),
    };
    let password = password.unwrap_or_else(|refused| {
        deltabadger::eline!("deltabadger: {}", refused.message());
        std::process::exit(if refused == Refused::Cancelled { 130 } else { 1 })
    });
    if let Some(why) = policy_message(&password) { fail(&format!("{why}; nothing was changed")) }
    let hash = deltabadger::crypto::hash_password(&password).unwrap_or_else(|_| fail("no random salt for the new password; nothing was changed"));
    match reset_by_owner(&o.primary, user_id, &email, &hash, chrono::Utc::now()).unwrap_or_else(|e| refuse_db(e)) {
        OwnerReset::AccountChanged => fail("the account changed while you typed; nothing was changed"),
        OwnerReset::Changed { confirmed_now, two_factor } => {
            println!("password changed for {email}; every session of that account is signed out");
            if confirmed_now { println!("the account is confirmed now"); }
            if two_factor { println!("two-factor stays on: sign-in still asks for the code"); }
            if let Source::Generate = source { println!("new password: {password}"); }
        }
    }
}

/// The flags of an encryption command, each at most once; anything else is the usage line, nothing read.
fn encryption_flags(usage: &str, allowed: &[&str]) -> std::collections::HashMap<String, String> {
    let args: Vec<String> = std::env::args_os().skip(2).map(|a| a.into_string().unwrap_or_else(|_| fail(usage))).collect();
    let mut flags = std::collections::HashMap::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let (flag, value) = match a.split_once('=') { Some((f, v)) if f == "--confirm" => (f.to_string(), v.to_string()), _ => (a.clone(), String::new()) };
        if !allowed.contains(&flag.as_str()) { fail(usage) }
        let value = if flag == "--confirm" && value.is_empty() && !a.contains('=') { it.next().unwrap_or_else(|| fail(usage)) } else { value };
        if flags.insert(flag, value).is_some() { fail(usage) }
    }
    flags
}

/// The instance's secret and the cipher it resolves to, as `run` reads them (no secret, a partial pair: refused).
fn encryption_secret(env: &dyn Fn(&str) -> Option<String>) -> (String, Cipher) {
    refuse_url_overrides(env);
    let secret = env("SECRET_KEY_BASE").filter(|s| !s.trim().is_empty()).unwrap_or_else(|| fail("SECRET_KEY_BASE is not set: use the instance's own"));
    let keys = EncryptionKeys::resolve(env, &secret).unwrap_or_else(|e| fail_as(Why::KeysIncomplete, &format!("encryption keys: {e:?}")));
    (secret, Cipher::new(&keys))
}

fn read_only_primary(paths: &Paths, env: &dyn Fn(&str) -> Option<String>) -> rusqlite::Connection {
    store::check(paths).unwrap_or_else(|e| refuse_store(e, paths, env));
    rusqlite::Connection::open_with_flags(&paths.primary, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap_or_else(|e| fail(&format!("{e}")))
}

/// `deltabadger encryption-report` (2.x's encryption:report): read-only; runs beside the app. The owed list needs the
/// stopped app's lock (it judges a copy as the next start would), so with the app up it says it wasn't checked.
fn encryption_report(env: &dyn Fn(&str) -> Option<String>) {
    use deltabadger::rotation;
    let flags = encryption_flags("usage: deltabadger encryption-report [--published]", &["--published"]);
    let (secret, cipher) = encryption_secret(env);
    let paths = paths(env);
    let c = read_only_primary(&paths, env);
    let sql = |e: rusqlite::Error| -> ! { fail(&format!("{e}")) };
    let inventory = rotation::inventory(&c, &cipher).unwrap_or_else(|e| sql(e));
    let compromised = rotation::compromised(flags.contains_key("--published"), &secret, &c, &cipher).unwrap_or_else(|e| sql(e));
    let owed = lease::lock(&paths, chrono::Utc::now()).ok().map(|lock| {
        let copy = store::copy_in_memory(&paths).unwrap_or_else(|e| refuse_store(e, &paths, env));
        rotation::owed(&lock, &copy, chrono::Utc::now()).unwrap_or_else(|e| fail(&e))
    });
    print!("{}", rotation::report_text(&inventory, compromised, owed.as_deref()));
}

/// `deltabadger encryption-reset` (2.x's encryption:reset, PLAN-A29): under the engine lock, compromised judged before
/// anything changes, then the confirmation and the owed work, then one transaction that decrypts
/// nothing (rotation::clear).
fn encryption_reset(env: &dyn Fn(&str) -> Option<String>) {
    use deltabadger::rotation;
    let flags = encryption_flags("usage: deltabadger encryption-reset [--confirm clear-credentials] [--published]",
                                 &["--confirm", "--published"]);
    let (secret, cipher) = encryption_secret(env);
    let paths = paths(env);
    let lock = take_lock(&paths);
    let platform = rotation::platform(env);
    let sql = |e: rusqlite::Error| -> ! { fail(&format!("{e}")) };
    let (compromised, readable) = {
        let c = read_only_primary(&paths, env);
        let unreadable = rotation::written_under_another_key(&c, &cipher).unwrap_or_else(|e| sql(e));
        (flags.contains_key("--published") || rotation::published(&secret) || unreadable, !unreadable)
    };
    let refuse = |text: String| -> ! { eprint!("{text}"); std::process::exit(EXIT_REFUSED) };
    if flags.get("--confirm").map(String::as_str) != Some(rotation::CONFIRMATION) { refuse(rotation::unconfirmed_text(compromised, platform)) }
    let now = chrono::Utc::now();
    let copy = store::copy_in_memory(&paths).unwrap_or_else(|e| refuse_store(e, &paths, env));
    let owed = rotation::owed(&lock, &copy, now).unwrap_or_else(|e| fail(&e));
    drop(copy);
    if !owed.is_empty() { refuse(rotation::owed_text(&owed, readable)) }
    let o = store::open(&paths).unwrap_or_else(|e| refuse_store(e, &paths, env));
    let tx = deltabadger::engine::model::immediate(&o.primary).unwrap_or_else(|e| fail(&format!("{e:?}")));
    let summary = rotation::clear(&tx, now).unwrap_or_else(|e| sql(e));
    tx.commit().unwrap_or_else(|e| sql(e));
    print!("{}", rotation::cleared_text(&summary, compromised, rotation::independent(env), platform));
}

/// `deltabadger encryption-derived-keys` (2.x's encryption:derived_keys): read-only, prints, never writes.
fn encryption_derived_keys(env: &dyn Fn(&str) -> Option<String>) {
    use deltabadger::rotation;
    encryption_flags("usage: deltabadger encryption-derived-keys", &[]);
    let (secret, cipher) = encryption_secret(env);
    let paths = paths(env);
    let c = read_only_primary(&paths, env);
    // An error is indeterminate: refused like an unreadable install (2.x's readability).
    let readable = rotation::written_under_another_key(&c, &cipher).ok().map(|unreadable| !unreadable);
    print!("{}", rotation::derived_keys_text(readable, env, &secret, rotation::platform(env)));
}

fn paths(env: &dyn Fn(&str) -> Option<String>) -> Paths {
    let storage = env("STORAGE_DIR").unwrap_or_else(|| "storage".into());
    Paths::from_env(env, storage.as_ref())
}

fn take_lock(paths: &Paths) -> EngineLock {
    lease::lock(paths, chrono::Utc::now()).unwrap_or_else(|e| lock_refused(paths, e))
}

/// `run` and `serve`: `take_lock`, but a 2.x heartbeat under 120 s old is waited out once (lease::lock_waiting_once,
/// PLAN-B2 R1). SIGTERM/SIGINT during the wait exits 0 with nothing held, claimed or written; `serve` shows the wait on
/// its port meanwhile (r2.8) and closes that page before it binds the app there.
fn take_lock_waiting(paths: &Paths) -> EngineLock {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a tokio runtime");
    let taken = rt.block_on(lease::lock_waiting_once(paths, chrono::Utc::now, |ago, wait| async move {
        // Before the line below, so a stop sent after it is never missed. One sent after the wait is held for the engine's
        // own handlers (tests/cli.rs a_stop_between_the_wait_and_the_engine_stops_the_engine).
        let stop = deltabadger::web::refused::stop_signal();
        tokio::pin!(stop);
        log(&format!("the previous version stopped {ago} s ago; waiting {wait} s before taking over"));
        let page = async {
            if let Some(port) = REFUSAL_PORT.get() { deltabadger::eline!("deltabadger: cannot show the wait on port {port}: {}", deltabadger::web::refused::show_starting(*port, wait).await); }
            std::future::pending::<()>().await
        };
        tokio::select! {
            biased; // a stop that arrives with the timer's end wins
            _ = &mut stop => { log("stopped on request"); std::process::exit(0) }
            _ = tokio::time::sleep(std::time::Duration::from_secs(wait)) => {}
            _ = page => {}
        }
        // Tests: a window between the wait and the engine's own handlers, for a stop to land in.
        #[cfg(debug_assertions)]
        if std::env::var("DELTABADGER_TEST_PAUSE").is_ok_and(|s| s == "after-wait") { std::thread::sleep(std::time::Duration::from_secs(3)); }
    }));
    drop(rt); // the page's open connections go with its runtime
    taken.unwrap_or_else(|e| lock_refused(paths, e))
}

/// A stop the desktop's stdin latch took (deltabadger::stop) between two start phases: the phase that ran is complete, the
/// next one is not begun (PLAN-B6 r3.6). Before the claim, so nothing is taken over.
fn stop_if_requested() {
    if deltabadger::stop::requested() { log("stopped on request"); std::process::exit(0) }
}

/// Tests (debug builds): with DELTABADGER_TEST_PAUSE=`point`, start holds here until the file DELTABADGER_TEST_RELEASE
/// names exists, after logging "paused at `point`" (PLAN-B6 r2.5).
fn pause(point: &str) { deltabadger::stop::pause(point) }

/// `pause` inside the runtime, which keeps running its tasks (the engine's stop handlers) meanwhile.
async fn pause_async(point: &str) { deltabadger::stop::pause_async(point).await }

fn lock_refused(paths: &Paths, e: LeaseError) -> ! {
    match e {
        // Not on the refusal page: the engine that holds the lock is the one serving this install.
        LeaseError::Locked => { deltabadger::eline!("deltabadger: another Deltabadger engine is running on this data"); std::process::exit(1) }
        // A heartbeat in the future is a clock ahead of this one: the detail's negative age says so.
        LeaseError::V2Alive { seconds_ago } => fail_with(V2_ALIVE, &format!("2.x looks alive (job heartbeat {seconds_ago}s ago); stop it first")),
        LeaseError::Io(e) => fail(&format!("{}: {e}", paths.lock_file().display())),
        e => fail(&format!("{e:?}")),
    }
}

/// C1, the user's words (no version); the operator's detail names the release that brings the data up to date. It names
/// Umbrel's way too, for Umbrel composes older than the platform marker (PLAN-B5 r5.1, Q9').
const BEHIND: &str = "Deltabadger didn't start: this data is from an older version of Deltabadger. Go back to your previous \
                      Deltabadger, update it to its latest version and start it. Once it has finished starting, stop it and start this \
                      again. On Umbrel, update Deltabadger in the Umbrel App Store instead. Nothing was changed.";
/// C1-U, C1 on Umbrel (PLAN-B5 r2.2): the App Store's update runs the upgrade step; a failed restart on umbrelOS 1.7.4
/// leaves the update button off until the Umbrel restarts.
const BEHIND_UMBREL: &str = "Deltabadger didn't start: this data is from an older version of Deltabadger. Update Deltabadger in the \
                             Umbrel App Store: the update brings your data up to date first. If the update button isn't available, \
                             restart your Umbrel first. Nothing was changed.";

/// C1 for this platform: DELTABADGER_PLATFORM read as 2.x's Installation.platform_from_env reads it (stripped, any case).
fn behind(env: &dyn Fn(&str) -> Option<String>) -> &'static str {
    if env("DELTABADGER_PLATFORM").is_some_and(|p| p.trim().eq_ignore_ascii_case("umbrel")) { BEHIND_UMBREL } else { BEHIND }
}
const V2_ALIVE: &str = "Deltabadger didn't start: your previous version of Deltabadger still seems to be running on this data. \
                           Stop it, then start this again. Nothing was changed.";
// Not "Nothing was changed": the Rust migrations and the backup ran before the takeover refused.
const TAKEOVER_INELIGIBLE: &str = "Deltabadger didn't start: some of your data has to be checked by support first. Nothing was bought or \
                                   sold. Contact support.";

fn behind_detail(missing: usize) -> String {
    format!("this data is behind this build ({missing} migration(s) missing): run Deltabadger 2.70.21's `migrate` on it once (or start 2.70.21 until it has finished starting), then start this again")
}

/// `fail` for a store refusal: Behind in the user's words with the operator's detail, the rest in `explain`'s.
fn refuse_store(e: StoreError, paths: &Paths, env: &dyn Fn(&str) -> Option<String>) -> ! {
    match e {
        StoreError::Behind { missing } => fail_with(behind(env), &behind_detail(missing.len())),
        e => {
            let why = match &e {
                StoreError::Missing { path } if path == &paths.queue => Why::FileMissing,
                StoreError::QueueInTheWay { .. } => Why::FileMissing,
                StoreError::Unrecognised { .. } | StoreError::Unsupported { .. } | StoreError::Diverged { .. } | StoreError::Incompatible { .. } => Why::Foreign,
                StoreError::Migration { .. } => Why::Migration,
                _ => Why::Other,
            };
            fail_as(why, &explain(e, paths, env))
        }
    }
}

/// A store refusal in the operator's words. `paths` tells a missing queue (its install's data is there: the check reads
/// the primary first) from a missing install.
fn explain(e: StoreError, paths: &Paths, env: &dyn Fn(&str) -> Option<String>) -> String {
    match e {
        StoreError::Behind { missing } => format!("{}\n{}", behind(env), behind_detail(missing.len())),
        StoreError::Missing { path } if path == paths.queue => format!("the job queue {} is missing, but this install's data is at {}. Put the queue file back, or set QUEUE_DATABASE_PATH to where it is, then start again.", path.display(), paths.primary.display()),
        StoreError::Missing { path } => format!("there's no Deltabadger data at {} yet. Start \"deltabadger serve\" to set up a new install.", path.display()),
        StoreError::QueueInTheWay { path } => {
            let (queue, primary) = (path.display(), paths.primary.display());
            format!("can't set up a new install: {queue} already has data in it, but {primary} doesn't exist. If this is an existing install, restore {primary} or set DATABASE_PATH to it. To start fresh, move {queue} out of the way.")
        }
        StoreError::Unrecognised { path } => format!("{} is not a Deltabadger database; refusing to touch it", path.display()),
        StoreError::Unsupported { unknown } => format!("this data has migrations this build does not know ({}); use a newer build", unknown.join(", ")),
        StoreError::Diverged { .. } => "this data's migration history differs from this build's; refusing".into(),
        StoreError::Incompatible { problems } => format!("this data's structure differs from what this build expects:\n{}", problems.join("\n")),
        StoreError::ReplacementPending { versions, tables } => format!("this data needs this build's migrations first (Rust migration(s) {} replace {}): start Deltabadger once (or run the build that last ran it), then run this again", versions.join(", "), tables.join(", ")),
        StoreError::Migration { version, name, error } => format!("Rust migration {version}_{name} failed and was rolled back: {error}\nthe migrations before it stay applied; start again once it is fixed"),
        e => format!("{e:?}"),
    }
}

/// The shared start of `run`, `serve`, `handback`, `sync` and `repair-binance-history`: no URL overrides, the instance's
/// SECRET_KEY_BASE, the exclusive lock, and an install this build accepts and this secret reads (check_readable).
/// Refusals here exit 1 before any file is created or changed. `run` and `serve` (`start`) wait out a just-stopped 2.x
/// heartbeat once (take_lock_waiting) and create the install on an empty STORAGE_DIR (store::bootstrap: a new install
/// holds nothing encrypted but its own lease); after check_readable they copy an install the lease does not give to this
/// engine (back_up), then apply this build's pending Rust migrations,
/// before any writable connection is opened (PLAN-B2 r4.6).
fn open_install(env: &dyn Fn(&str) -> Option<String>, start: bool) -> (EngineLock, store::Opened, Cipher) {
    refuse_url_overrides(env);
    let secret = env("SECRET_KEY_BASE").filter(|s| !s.trim().is_empty()).unwrap_or_else(|| fail("SECRET_KEY_BASE is not set: use the instance's own"));
    let keys = EncryptionKeys::resolve(env, &secret).unwrap_or_else(|e| fail_as(Why::KeysIncomplete, &format!("encryption keys: {e:?}")));
    let cipher = Cipher::new(&keys);
    // SecretKeyBaseGuard at start (PLAN-A29 §7): a published or short secret is said, never refused.
    // Line by line, so the desktop's log file rotates (or stops) between them as it does for any other line.
    if start { for line in deltabadger::rotation::warning_for(&secret, env).unwrap_or_default().lines() { deltabadger::eline!("{line}"); } }
    let paths = paths(env);
    let lock = if start { take_lock_waiting(&paths) } else { take_lock(&paths) };
    let created = start && store::bootstrap(&paths, &lock, &cipher, env, deltabadger::VERSION, chrono::Utc::now()).unwrap_or_else(|e| refuse_store(e, &paths, env));
    if created {
        log(&format!("set up a new install at {}", paths.primary.display()));
        #[cfg(debug_assertions)]
        store::abort_point("after-commit");
    }
    check_readable(&paths, &cipher, env);
    // The release gate, before a copy, a migration or any other write (every takeover asks it again).
    {
        let c = rusqlite::Connection::open_with_flags(&paths.primary, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap_or_else(|e| fail(&format!("{e}")));
        if let Some(refusal) = handover::unreleased_refusal(&c).unwrap_or_else(|e| fail(&format!("{e:?}"))) { fail_plain(&refusal) }
    }
    // EncryptionKeyCheck at start (r2.5): one readable sample let the start through; anything else written under other keys
    // is said, never refused. An error is a line only (2.x's indeterminate).
    if start {
        let c = rusqlite::Connection::open_with_flags(&paths.primary, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap_or_else(|e| fail(&format!("{e}")));
        match deltabadger::rotation::written_under_another_key(&c, &cipher) {
            Ok(true) => for line in deltabadger::rotation::KEY_NOTICE.lines() { deltabadger::eline!("{line}"); },
            Ok(false) => {}
            Err(e) => log(&format!("encryption key check did not complete: {e}")),
        }
    }
    if start { pause("before-backup"); stop_if_requested(); }
    // One copy per start at most (PLAN-B7 §4): before a takeover from 2.x, or before this build migrates a desktop install
    // that is already Rust's. A new install has nothing to copy.
    if start && !created {
        if !owned_by_rust(&paths, &cipher) { back_up(&paths, store::TAKEOVER_COPY) }
        else if deltabadger::jobs::app_update::platform(env) == deltabadger::jobs::app_update::Platform::Desktop
            && !store::check(&paths).unwrap_or_else(|e| refuse_store(e, &paths, env)).pending_rust.is_empty() { back_up(&paths, store::UPDATE_COPY) }
    }
    if start {
        pause("after-backup");
        // D-DROP-USERS-NAME: a column drop waits for the claim on an install that is not Rust's yet (claim_install).
        let owned = owned_by_rust(&paths, &cipher);
        for version in store::migrate_unowned(&paths, &lock, owned).unwrap_or_else(|e| refuse_store(e, &paths, env)) { log(&format!("applied Rust migration {version}")); }
        pause("after-migrate");
        #[cfg(debug_assertions)]
        store::abort_point("after-migrate");
    }
    let opened = store::open(&paths).unwrap_or_else(|e| refuse_store(e, &paths, env));
    // An encryption reset 2.x made while Rust was stopped: known account identities are cleared before any is recorded.
    if start { deltabadger::identity::initialize(&opened.primary, &cipher, chrono::Utc::now()).unwrap_or_else(|e| fail(&e)); }
    deltabadger::engine::provider::bind(&opened.primary,&cipher,env).unwrap_or_else(|_| fail("index configuration reader unavailable"));
    (lock, opened, cipher)
}

/// Whether the lease says this engine owns the install (PLAN-B2 §1 row 9). Absent, `none` (rows 6-8) or unreadable is not:
/// a copy too many is harmless, one too few is not.
fn owned_by_rust(paths: &Paths, cipher: &Cipher) -> bool {
    let c = rusqlite::Connection::open_with_flags(&paths.primary, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap_or_else(|e| fail(&format!("{e}")));
    matches!(lease::read(&c, cipher), Ok(Some(v)) if v["engine"] == "rust")
}

/// The copy before a takeover from 2.x (PLAN-B2 r3.4, §5) or before a desktop update migrates (PLAN-B7 §4, `prefix`):
/// C5a once a new copy is complete; a failure stops the start with C5b (r6 Q3) before anything is migrated or claimed, in
/// the user's words: what happened, then what to do.
fn back_up(paths: &Paths, prefix: &str) {
    match store::backup_as(paths, prefix, chrono::Utc::now()) {
        Ok(store::Backup::Made(dir)) => log(&format!("Saved a copy of your data to {} before updating it.", dir.display())),
        Ok(store::Backup::Unchanged(dir)) => log(&format!("Your data hasn't changed since the copy in {}, so no new copy was needed.", dir.display())),
        Err(store::BackupError::SameName(name)) if name == "digest" => fail_plain(&format!("Deltabadger didn't start: one of your data files is called {name}, \
            the name its copy uses for its checksums. Your data hasn't been changed. Rename that file (the DATABASE_PATH or QUEUE_DATABASE_PATH setting), then start again.")),
        Err(store::BackupError::SameName(name)) => fail_plain(&format!("Deltabadger didn't start: your two data files are both called {name}, so it can't keep a \
            copy of both in one folder. Your data hasn't been changed. Rename one of them (the DATABASE_PATH or QUEUE_DATABASE_PATH setting), then start again.")),
        Err(e) => {
            let (reason, todo) = match e {
                store::BackupError::DiskFull => ("the disk is full".to_string(), "Free some space on the disk, then start Deltabadger again."),
                store::BackupError::NotWritable => ("this folder can't be written to".to_string(), "Make sure Deltabadger can write to this folder, then start it again."),
                store::BackupError::Other(why) | store::BackupError::SameName(why) => (why, "Check the disk and this folder, then start Deltabadger again."),
            };
            fail_plain(&format!("Deltabadger didn't start: it couldn't save a copy of your data to {} first ({reason}). Your data hasn't been changed. {todo}",
                          store::backups_dir(paths).display()))
        }
    }
}

/// C9 (PLAN-B2 r2.4, r6): SECRET_KEY_BASE is not the one this install's encrypted data was written with.
const WRONG_SECRET: &str = "can't read this install with this SECRET_KEY_BASE. Use the secret this install was created with.";
/// `check` without SECRET_KEY_BASE: what it could not look at.
const SECRET_NOT_CHECKED: &str = "note: SECRET_KEY_BASE isn't set, so this didn't check that the install's stored keys can be read. Set it to the instance's own to check that too.";

/// The read-only head of every command that writes with the instance's keys (PLAN-B2 r4.6): the store check first (a
/// Behind or foreign install is refused in its own words, before anything else is read), then whether this secret reads
/// the install (crypto::reads_install). Nothing is written before either refusal: `identity::initialize` would clear
/// every known account identity under a wrong secret.
fn check_readable(paths: &Paths, cipher: &Cipher, env: &dyn Fn(&str) -> Option<String>) {
    store::check(paths).unwrap_or_else(|e| refuse_store(e, paths, env));
    let c = rusqlite::Connection::open_with_flags(&paths.primary, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap_or_else(|e| fail(&format!("{e}")));
    if !deltabadger::crypto::reads_install(&c, cipher).unwrap_or_else(|e| fail(&format!("{e}"))) { fail_as(Why::WrongKeys, WRONG_SECRET) }
}

/// The mail sender, ready to become a service: on its own connection (a background service never uses the engine's),
/// with what the environment says about SMTP read now. Opened before the claim, so a failure here leaves the install 2.x's.
fn mail_sender(env: &dyn Fn(&str) -> Option<String>, cipher: &Cipher) -> deltabadger::mail::sender::Sender<SystemClock> {
    let install = paths(env);
    let own = store::open(&install).unwrap_or_else(|e| refuse_store(e, &install, env)).primary;
    deltabadger::mail::sender::Sender::new(own, cipher.clone(), env, SystemClock)
}

/// The sender as the supervisor runs it: stopped by the one stop signal, woken by any engine event (a spent funds
/// budget), and looking every few seconds besides.
fn mail_service<'a>(mail: deltabadger::mail::sender::Sender<SystemClock>, stop: &deltabadger::engine::run::Shutdown,
                    wake: tokio::sync::mpsc::UnboundedReceiver<deltabadger::engine::events::EngineEvent>) -> supervisor::Service<'a> {
    supervisor::Service { name: "mail", run: Box::pin(mail.run(stop.subscribe(), Some(wake))) }
}

/// The scheduler owns its connection, cipher and event subscription and follows the supervisor's one stop signal.
/// Construction logs nothing, preserving the takeover and running lines before any service starts.
fn scheduler_service<'a>(env: &dyn Fn(&str) -> Option<String>, paths: &Paths, engine: &mut Engine<LiveFactory>, clock: &'a dyn Clock, app: Option<&deltabadger::web::App>)
    -> Result<supervisor::Service<'a>, String> {
    let secret = env("SECRET_KEY_BASE").unwrap_or_default();
    let keys = EncryptionKeys::resolve(env, &secret).map_err(|e| format!("encryption keys: {e:?}"))?;
    let own = store::open(paths).map_err(|e| explain(e, paths, env))?;
    let cipher = Cipher::new(&keys);
    // Utilities::Currency's cache entries: one fiat-rate cache for the whole engine process, shared by every run.
    let rates = std::sync::Arc::new(jobs::data_api::RateCache::default());
    let api = jobs::data_api::config(env, &own.primary, &cipher)?.map(|config| jobs::data_api::DataApi::live(config).with_rates(rates.clone()));
    let api = std::rc::Rc::new(api);
    // The tracker's and the tax report's feed (jobs::market): each run rebuilds it from the configuration (resolve::configured).
    let settings = deltabadger::market_data::read(&own.primary, &cipher, &deltabadger::market_data::Env::read(env))?;
    let feed = std::rc::Rc::new(jobs::market::Feed::live(&settings, rates.clone()));
    let mut registered = jobs::reference::shared_jobs(api.clone());
    // Setup::SeedAndSyncJob, which a platform claim on /setup wakes: it reads the data-api configuration the claim wrote.
    registered.push(Box::new(jobs::setup_sync::SeedAndSync::new(env, jobs::data_api::DataApi::live)));
    // AppUpdate::CheckJob: the latest release for the Settings row; nothing is asked on the desktop or once opted out.
    registered.push(jobs::app_update::job(env));
    registered.extend(deltabadger::sync::jobs::register(&own.primary, &LiveFactory::new(), api.clone()).map_err(|e| e.0)?);
    registered.extend(deltabadger::tracker::jobs::register(&own.primary, &LiveFactory::new(), feed.clone(), deltabadger::tracker::jobs::system_wall())?);
    registered.push(deltabadger::tax::job::job(feed, LiveFactory::new(), deltabadger::tax::job::tmp_dir(env)));
    registered.push(Box::new(deltabadger::sync::binance_repair::HistoryRepair::new(LiveFactory::new()).beside()));
    registered.push(Box::new(deltabadger::identity::Discovery { venues: LiveFactory::new() }));
    // The self-hosted catalogue: the bundle at every start, the public snapshot daily.
    registered.extend(jobs::reference::catalogue_jobs(env, std::path::PathBuf::from(jobs::reference::BUNDLE), jobs::reference::LiveFetch::default()));
    // D-BINANCE-ORDER-LINK: stored Binance fills link to their bot orders, at every start.
    registered.push(Box::new(deltabadger::sync::binance_order_links::OrderLinks));
    // A28-1: the lines for 2.x's unrecorded-order candidates, hourly; A28-3: with the served venues' order history read live.
    registered.push(Box::new(deltabadger::engine::v2_unrecorded::Report::new(LiveFactory::new())));
    let resume_setup = jobs::setup_sync::unfinished(&own.primary, &cipher)?;
    // PLAN-B2 r3.3, r4.4: the runs a stopped 2.x left queued (handover::V2_WAKES_KEY), woken until each has run.
    let v2_wakes = handover::due_v2_wakes(&own.primary, chrono::Utc::now()).map_err(|e| format!("{V2_WAKES}: {e:?}", V2_WAKES = handover::V2_WAKES_KEY))?;
    // The charts waiting for a recalculation (an upgrade's newer one): swept from the start, not at the first visit.
    let owed = deltabadger::tracker::backfill::owed_at_start(&own.primary, &cipher).map_err(|e| format!("{e:?}"));
    let registered = registered.into_iter().map(|job| jobs::resolve::configured(job, env, rates.clone())).collect();
    let resolve = jobs::resolve::configured_resolver(jobs::resolve::all(LiveFactory::new(), api, deltabadger::tracker::jobs::system_wall()), env, rates);
    let scheduler = jobs::Scheduler::new(own.primary, cipher, registered, Some(engine.subscribe())).with_resolver(resolve);
    if resume_setup { scheduler.wakers().wake(jobs::setup_sync::NAME, None, None); }
    scheduler.wakers().wake(jobs::reference::BOOTSTRAP, None, None);
    scheduler.wakers().wake(deltabadger::sync::binance_repair::JOB, Some(&deltabadger::sync::binance_repair::REPAIR_VERSION.to_string()), None);
    scheduler.wakers().wake(deltabadger::sync::binance_order_links::JOB, None, None);
    scheduler.wakers().wake(deltabadger::copies::JOB, None, None);
    // Requests a stopped process left queued, and what a crash left mid-publish (tax::job::recover).
    scheduler.wakers().wake(deltabadger::tax::job::JOB, None, None);
    for (job, scope) in &v2_wakes { scheduler.wakers().wake(job, scope.as_deref(), None); }
    for user in owed.as_ref().map_or(&[][..], |o| &o.users[..]) {
        scheduler.wakers().wake(deltabadger::tracker::jobs::PORTFOLIO_BACKFILL, Some(&user.to_string()), None);
    }
    scheduler.wakers().attach_engine(engine.wake_handle());
    let scheduler = if let Some(web) = app {
        web.attach_jobs(scheduler.wakers()).map_err(|_| "could not attach job scheduler".to_string())?;
        scheduler.with_notifications(web.job_notifications()).with_ran(deltabadger::web::figure::warm::job_ran(web.clone()))
    } else { scheduler };
    let stop = engine.stop_handle().subscribe();
    Ok(supervisor::Service { name: "scheduler", run: Box::pin(async move {
        // After `running`, which run and serve print once this service is built.
        match &owed {
            Ok(o) => for (user, e) in &o.unreadable { log(&format!("[tracker] recalculation check at start for user {user} failed: {e}")); },
            Err(e) => log(&format!("[tracker] recalculation check at start failed: {e}")),
        }
        scheduler.run(stop, clock).await
    }) })
}

/// The takeover `run` and `serve` share: Err(exit code, what it printed after "deltabadger: "). Refusals are
/// EXIT_REFUSED before anything is claimed; a takeover that fails after the claim is EXIT_ENGINE_ERROR.
fn claim_install(paths: &Paths, lock: &EngineLock, o: &store::Opened, cipher: &Cipher) -> Result<(), (i32, String)> {
    let refused = |code: i32, message: String| { deltabadger::eline!("deltabadger: {message}"); Err((code, message)) };
    // preflight's refusals (venue, key) are the takeover's own now: a working bot without a key is set aside, one that
    // still owes orders is a hard stop (set_aside::apply).
    let t = match handover::take_over(lock, o, cipher, deltabadger::VERSION, chrono::Utc::now()) {
        Ok(t) => t,
        Err(EngineError::HardStop(message)) => return refused(EXIT_REFUSED, message),
        // The lines are support's (e.g. a 2.x withdrawal to resolve with resolve-withdrawal): stderr only.
        Err(EngineError::Ineligible(p)) => { deltabadger::eline!("deltabadger: {}", p.join("\n")); return refused(EXIT_REFUSED, TAKEOVER_INELIGIBLE.into()) }
        Err(e) => return refused(EXIT_ENGINE_ERROR, format!("takeover failed: {e:?}")),
    };
    for aside in &t.set_aside { log(&deltabadger::engine::set_aside::stopped(aside)); }
    for rule in &t.rules_stopped { log(&format!("stopped rule {rule}: its exchange has no withdrawals in this build")); }
    // D-UPGRADE-V2-WORK-DROPPED: the queued jobs with nothing left to finish are counted here.
    log(&format!("took over ({:?}): {} bot(s), {} queued job(s) removed, {} of them with nothing left to do, {} webhook call(s) taken over, {} bot(s) back to scheduled",
                 t.claim, t.eligible.len(), t.deleted_jobs, t.dropped_jobs, t.imported_calls, t.normalised));
    // D-DROP-USERS-NAME: the install is Rust's now; what open_install left pending for the claim applies here.
    match store::migrate(paths, lock) {
        Ok(applied) => for version in applied { log(&format!("applied Rust migration {version}")); },
        Err(e) => { let message = format!("takeover failed: {e:?}"); deltabadger::eline!("deltabadger: {message}"); return Err((EXIT_ENGINE_ERROR, message)) }
    }
    #[cfg(debug_assertions)]
    store::abort_point("after-claim");
    Ok(())
}

fn run_engine(env: &dyn Fn(&str) -> Option<String>) -> i32 {
    deltabadger::logger::init(env);
    let (lock, o, cipher) = open_install(env, true);
    // Held until this function returns, after the runtime's shutdown: the engine drops its own handle when it returns,
    // and a service may still be draining then.
    let _held = lock.clone();
    let mail = mail_sender(env, &cipher);
    if let Err((code, _)) = claim_install(&paths(env), &lock, &o, &cipher) { return code; }
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a tokio runtime");
    let code = rt.block_on(async move {
        let factory = LiveFactory::for_install(&o.primary, &cipher);
        let mut engine = Engine::new(o.primary, factory, cipher, lock);
        engine.stop_handle().on_signals();
        let scheduler = match scheduler_service(env, &paths(env), &mut engine, &SystemClock, None) {
            Ok(s) => s,
            Err(e) => { deltabadger::eline!("deltabadger: the background scheduler could not start: {e}"); return EXIT_ENGINE_ERROR; }
        };
        let services = vec![mail_service(mail, &engine.stop_handle(), engine.subscribe()), scheduler];
        log("running: SIGTERM finishes the tick in hand and stops; then run `deltabadger handback` before starting 2.x");
        // `serve`'s supervisor without the web: one "ended" rule for both commands.
        match supervisor::serve(engine, None, &SystemClock, services).await {
            Ended::Stopped => { log("stopped on request"); 0 }
            Ended::Engine(e) => { log(&format!("engine stopped: {e:?}")); EXIT_ENGINE_ERROR }
            other => { log(&format!("engine stopped: {other:?}")); EXIT_ENGINE_ERROR } // a service; never the web here
        }
    });
    // As `serve`: a blocking unit a service left running gets up to 5 s; it never holds the exit longer.
    rt.shutdown_timeout(std::time::Duration::from_secs(5));
    code
}

/// `deltabadger serve`: `run` and the web UI in one process. Every refusal, the web side's
/// included (config, the port), comes before the claim, so a `serve` that cannot serve leaves
/// the install 2.x's. Once PORT is read, a refusal shows the refusal page there until SIGTERM (web::refused, PLAN-B2
/// r1.0), except when another engine holds the install or the port cannot be taken. Exit codes: 0 stopped as asked
/// (the refusal page too), 1 refused with nothing shown, 2 ended otherwise.
fn serve(env: &dyn Fn(&str) -> Option<String>) -> i32 {
    deltabadger::logger::init(env);
    if let Some(d) = Desktop::from_env(env) { let _ = DESKTOP.set(d); }
    let port = match env("PORT").filter(|p| !p.trim().is_empty()) {
        Some(port) => port.trim().parse::<u16>().unwrap_or_else(|_| fail("PORT must be a port number")),
        None => 3000,
    };
    // BINDING, the name 2.x's server read for its bind address (PLAN-B6 §1.3): the desktop sets 127.0.0.1.
    if let Some(ip) = env("BINDING").filter(|b| !b.trim().is_empty()) {
        deltabadger::web::server::set_binding(ip.trim().parse().unwrap_or_else(|_| fail("BINDING must be an IP address, such as 127.0.0.1")));
    }
    deltabadger::web::refused::set_ready_token(env("DELTABADGER_READY_TOKEN"));
    deltabadger::stop::watch_stdin(env);
    REFUSAL_PORT.set(port).expect("serve runs once");
    // The refusal page needs no assets, so a build without them says so in the browser too.
    if !deltabadger::web::assets::BUILT {
        fail(deltabadger::web::assets::MISSING);
    }
    let (lock, o, cipher) = open_install(env, true);
    // Held until this function returns, after the runtime's shutdown: the engine drops its own handle when it returns.
    let _held = lock.clone();
    // In `check`'s words, and before anything else prints: each line names the bot and the reason. Venue and key
    // problems stay `preflight`'s (`claim_install`, below).
    // The takeover's own set-aside, on a transaction rolled back: the bots it will stop, or the hard stop, before the web.
    {
        let now = chrono::Utc::now();
        match handover::start_refusal(&o, Some(&cipher), now) {
            Ok(None) => {}
            Ok(Some(refusal)) => fail_plain(&refusal),
            Err(e) => fail_as(Why::SetAside, &Refusal::Failed(e).message()),
        }
        let tx = deltabadger::engine::model::immediate(&o.primary).unwrap_or_else(|e| fail(&format!("{e:?}")));
        let outcome = deltabadger::engine::set_aside::apply(&tx, Some(&cipher), &|c| handover::startup_report(c, &cipher, now), now);
        // Rolled back before anything else: a refusal page must not hold a write transaction on the install.
        drop(tx);
        match outcome {
            Ok(Ok(plan)) => for aside in &plan.bots { log(&deltabadger::engine::set_aside::would_stop(aside)); },
            Ok(Err(hard)) => fail_plain(&deltabadger::engine::set_aside::hard_stop(&hard)),
            Err(e) => fail_as(Why::SetAside, &Refusal::Failed(e).message()),
        }
    }
    let config = deltabadger::web::Config::from_env(env).unwrap_or_else(|e| fail(&web_problem(e)));
    // The web side's own connection; the engine keeps `o.primary`. The install passed the check a moment ago, under this lock.
    let install = paths(env);
    let own = store::open(&install).unwrap_or_else(|e| refuse_store(e, &install, env)).primary;
    let app = deltabadger::web::App::new(config, env, own, std::sync::Arc::new(SystemClock)).and_then(|app| app.with_queue_path(install.queue))
        .unwrap_or_else(|e| fail(&web_problem(e)));
    let mail = mail_sender(env, &cipher);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a tokio runtime");
    // The port cannot be taken: there is nowhere to show the refusal page either.
    let listener = rt.block_on(deltabadger::web::server::bind(&app, port))
        .unwrap_or_else(|e| { deltabadger::eline!("deltabadger: {}", web_problem(e)); std::process::exit(EXIT_REFUSED) });
    pause("before-claim");
    stop_if_requested();
    if let Err((code, message)) = claim_install(&paths(env), &lock, &o, &cipher) {
        if code != EXIT_REFUSED { return code; }
        // Nothing was claimed: the port goes to the refusal page, and the lock goes with this process's other handles.
        drop((listener, mail, app, o, lock, _held, rt));
        return deltabadger::web::refused::serve(port, &message);
    }
    // D-DESKTOP-ACCOUNT (PLAN-B6-3 §2.1): after the migrations and the takeover, before the first request is served.
    if let Err(e) = rt.block_on(deltabadger::web::desktop::prepare(&app)) {
        deltabadger::eline!("deltabadger: the desktop account could not be prepared: {}", web_problem(e));
        return EXIT_ENGINE_ERROR;
    }
    let code = rt.block_on(async move {
        let factory = LiveFactory::for_install(&o.primary, &cipher);
        let mut engine = Engine::new(o.primary, factory, cipher, lock);
        engine.stop_handle().on_signals();
        pause_async("after-handlers").await;
        // Tests (debug builds): a panic once the engine runs, for the desktop app's "stopped unexpectedly" (PLAN-B6 r4.4).
        #[cfg(debug_assertions)]
        if std::env::var("DELTABADGER_TEST_PANIC").is_ok_and(|s| s == "after-handlers") { panic!("DELTABADGER_TEST_PANIC at after-handlers"); }
        let scheduler = match scheduler_service(env, &paths(env), &mut engine, &SystemClock, Some(&app)) {
            Ok(s) => s,
            Err(e) => { deltabadger::eline!("deltabadger: the background scheduler could not start: {e}"); return EXIT_ENGINE_ERROR; }
        };
        // The boot's figures go to the queue first, before any page asks.
        let (booted, order_events, stop) = (app.clone(), engine.subscribe_to(deltabadger::engine::events::EngineEvent::is_order), engine.stop_handle().subscribe());
        let figures = supervisor::Service { name: "figures",
            run: Box::pin(async move { deltabadger::web::figure::warm::boot(&booted).await; deltabadger::web::figure::loading::follow(booted, order_events, stop).await }) };
        let warnings = supervisor::Service { name: "bot warnings",
            run: Box::pin(deltabadger::web::below_minimum::follow(app.clone(), engine.subscribe_to(deltabadger::engine::events::EngineEvent::is_warning), engine.stop_handle().subscribe())) };
        let live = supervisor::Service { name: "bot pages",
            run: Box::pin(deltabadger::web::bot::live::follow(app.clone(), engine.subscribe_to(deltabadger::engine::events::EngineEvent::is_live), app.attach_live(), engine.stop_handle().subscribe())) };
        // D-DESKTOP-NO-MAIL (PLAN-B6-3 §2.5): the desktop sends no mail, whatever SMTP settings a 2.x install left;
        // D-DESKTOP-NOTIFY (§3): its sender offers the account's bot alerts to the launcher instead, and expires every bot's.
        let mail = match (app.desktop_account(), app.desktop_outbox()) {
            (Some(account), Some(outbox)) => supervisor::Service { name: "desktop notices", run: Box::pin(mail.desktop(outbox, account).run(engine.stop_handle().subscribe(), Some(engine.subscribe()))) },
            _ => mail_service(mail, &engine.stop_handle(), engine.subscribe()),
        };
        let services = vec![mail, scheduler, figures, warnings, live];
        log(&format!("running, with the web UI on port {port}: SIGTERM finishes the tick in hand and stops both; \
                      then run `deltabadger handback` before starting 2.x"));
        match supervisor::serve(engine, Some((app, listener)), &SystemClock, services).await {
            Ended::Stopped => { log("stopped on request"); 0 }
            Ended::Engine(e) => { log(&format!("engine stopped: {e:?}; the web UI stopped with it")); EXIT_ENGINE_ERROR }
            Ended::Web(e) => { log(&format!("the web UI stopped: {e:?}; the engine finished its tick and stopped with it")); EXIT_ENGINE_ERROR }
            Ended::Service { name, error } => { log(&format!("{name} stopped: {error}; the engine and the web UI stopped with it")); EXIT_ENGINE_ERROR }
        }
    });
    // Requests still in flight get up to 5 s for their database work; the engine has already returned.
    rt.shutdown_timeout(std::time::Duration::from_secs(5));
    code
}

fn hand_back(env: &dyn Fn(&str) -> Option<String>) -> i32 {
    let (lock, o, cipher) = open_install(env, false);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a tokio runtime");
    // The factory and the wait live inside the runtime; the process start and the wait are hand_back_cli's.
    let result = rt.block_on(async { handover::hand_back_cli(&lock, &o, &LiveFactory::for_install(&o.primary, &cipher), &cipher, &SystemClock).await });
    let code = handover::handback_exit_code(&result);
    match result {
        Ok(n) => log(&format!("handed back: {n} bot(s) scheduled. You can start Deltabadger 2.70.21 now.")),
        Err(EngineError::Unresolved(ids)) => {
            deltabadger::eline!("deltabadger: handback refused: the venue could not yet account for the order of bot(s) {ids:?}.\n\
                       Look each order up on the venue's own site by its client order id (bots.transient_data.rust_placement.cl_ord_id),\n\
                       then run `deltabadger resolve-placement <bot_id> <client_order_id> --placed <order_id>` or `--not-placed`, and run handback again.");
        }
        Err(EngineError::Ineligible(reasons)) => deltabadger::eline!("deltabadger: handback refused: {}", reasons.join("\n")),
        Err(e) => deltabadger::eline!("deltabadger: handback failed: {e:?}"),
    }
    code
}

/// One ledger or balance sync by hand, for one Alpaca key or for every key the nightly jobs read, exactly as the
/// scheduler's job runs it. It holds the exclusive engine lock from before it opens a database until it exits, so it
/// runs only while neither the 2.x app nor another `deltabadger` process (`run`, `serve`) has this install: a sync
/// can never run against an install 2.x is also syncing. It claims nothing and writes no lease: an install 2.x
/// owns stays 2.x's (the rows are the ones 2.x's own job would write). Every split's unit passes
/// `eligibility::guard`, as under the scheduler; nothing else it writes is the engine's business. Balances by hand
/// have no market-data source, so coins keep their last price; stocks and cash are priced. A run is held to the
/// deadline its job declares, as the scheduler's runner would hold it.
fn sync_by_hand(env: &dyn Fn(&str) -> Option<String>) -> i32 {
    use deltabadger::sync::balances::NoPrices;
    use deltabadger::jobs::{Cx, Db, Job, Outcome, Wake};
    use deltabadger::sync::jobs::{BalanceSync, LedgerSync};
    const USAGE: &str = "usage: deltabadger sync ledger|balances [<api_key_id>]";
    let args: Vec<String> = std::env::args().skip(2).collect();
    let kind = match args.first().map(String::as_str) { Some(kind @ ("ledger" | "balances")) if args.len() <= 2 => kind, _ => fail(USAGE) };
    let key = args.get(1).map(|k| k.parse::<i64>().unwrap_or_else(|_| fail(USAGE)));
    let (_lock, o, cipher) = open_install(env, false);
    let keys = match key {
        Some(key) => vec![key],
        None => deltabadger::sync::reading_keys(&o.primary).unwrap_or_else(|e| fail(&e.0)),
    };
    if keys.is_empty() { println!("no Alpaca key to sync"); return 0; }
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a tokio runtime");
    let db = Db::new(o.primary, cipher);
    let mut code = 0;
    for key in keys {
        let job: Box<dyn Job> = match kind {
            "ledger" => Box::new(LedgerSync::new(LiveFactory::new(), key)),
            _ => Box::new(BalanceSync::new(LiveFactory::new(), std::rc::Rc::new(NoPrices), key)),
        };
        let spec = job.spec();
        let name = format!("{}:{}", spec.name, spec.scope.as_deref().unwrap_or_default());
        let result=rt.block_on(deltabadger::sync::jobs::run_within_deadline_attributed(job.as_ref(),Cx{db:db.clone(),clock:&SystemClock,wakers:Default::default()},vec![Wake::Manual(None)]));
        let version=result.origin().clone();
        let outcome=result.value;
        let recorded = rt.block_on(db.run(move |c, _| {
            use deltabadger::jobs::state;
            let at = chrono::Utc::now();
            let tx=deltabadger::engine::model::immediate(c).map_err(|_|"cannot begin job result write")?;
            let fenced=deltabadger::engine::model::check_credential_record(&tx,&version).map_err(|_|"job credentials changed; result discarded")?;
            match &outcome {
                Outcome::Done => state::record_success(&fenced, spec.name, spec.scope.as_deref(), at)?,
                Outcome::NothingNew => state::record_run(&fenced, spec.name, spec.scope.as_deref(), at)?,
                Outcome::Failed(m) | Outcome::Transient(m) | Outcome::RateLimited(m) => state::record_error(&fenced, spec.name, spec.scope.as_deref(), at, m)?,
            }
            tx.commit().map_err(|_|"cannot commit job result")?;
            Ok(outcome)
        }));
        let outcome = match recorded { Ok(outcome) => outcome, Err(_) => { deltabadger::eline!("deltabadger: {name}: cannot save job outcome"); code = EXIT_ENGINE_ERROR; continue; } };
        match outcome {
            Outcome::Done => println!("{name}: done"),
            // An import larger than one run reads: what was read is stored, and the next run continues.
            Outcome::NothingNew => println!("{name}: not complete yet: run it again to continue"),
            Outcome::Failed(m) | Outcome::Transient(m) | Outcome::RateLimited(m) => {
                // The job's stored error, scrubbed when it was recorded: operator output, as a log line.
                deltabadger::eline!("deltabadger: {name} failed: {}",deltabadger::venue::http::log_line(&m));code=EXIT_ENGINE_ERROR;
            }
        }
    }
    code
}

/// Operator-only: a Binance pair's trades older than the oldest one stored (2.x kept a pair's 500 newest), read from the
/// pair's first trade and stored as the sync stores trades (`sync::binance_ledger::backfill`). The install lock excludes
/// run/serve, sync and import meanwhile, so no read of the key is in hand. Fixed text only on failure; never a venue body.
fn binance_backfill(env:&dyn Fn(&str)->Option<String>)->i32 {
    use deltabadger::{sync::{self,binance_ledger::{self,Pacing},jobs::Connect},venue::binance};
    const USAGE:&str="usage: deltabadger binance-backfill <api_key_id> <SYMBOL>...";
    let args:Vec<String>=std::env::args().skip(2).collect();
    let key_id:i64=args.first().and_then(|a|a.parse().ok()).unwrap_or_else(||fail(USAGE));
    let names:Vec<String>=args[1..].to_vec();
    if names.is_empty() || names.iter().any(|n|n.is_empty() || !n.bytes().all(|b|b.is_ascii_uppercase() || b.is_ascii_digit())) {fail(USAGE)}
    let (_lock,o,cipher)=open_install(env,false);
    let key=sync::load_key_of(&o.primary,key_id,&[binance::BINANCE,binance::BINANCE_US]).unwrap_or_else(|e|fail(&e.0));
    let (credentials,_)=sync::credentials_with_version(&o.primary,&cipher,key_id).unwrap_or_else(|e|fail(&e.0));
    let name=if key.exchange_type==binance::BINANCE_US {"binance_us"}else{"binance"};
    let stored=deltabadger::app_config::get(&o.primary,&cipher,&format!("proxy_{name}")).unwrap_or_else(|_|fail("unreadable proxy configuration"));
    let proxy=deltabadger::venue::http::proxy_for(name,stored,env);
    let base=binance::host(&key.exchange_type).expect("supported venue").0;
    let db=deltabadger::jobs::Db::new(o.primary,cipher);
    let rt=tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    let transport=LiveFactory::new().binance_transport(&credentials,proxy.as_deref());
    match rt.block_on(binance_ledger::backfill(&db,transport,base,key_id,&credentials,&SystemClock,Pacing::LIVE,&names)) {
        Ok(done)=>{for d in done {println!("{}: inserted {}, duplicates {}",d.symbol,d.inserted,d.duplicates);} 0}
        Err(e)=>fail(&e.0),
    }
}

/// Operator-only maintenance; the install lock excludes run/serve, sync and import.
fn repair_binance_history(env:&dyn Fn(&str)->Option<String>)->i32 {
    use deltabadger::{sync::{self,binance_repair as repair,binance_ledger::Pacing,jobs::Connect},venue::binance::{self,BinanceVenue}};
    use std::io::Write;
    const USAGE:&str="usage: deltabadger repair-binance-history --dry-run --key ID --manifest FILE --backup FILE | --apply --manifest FILE --approve DIGEST | --inventory";
    let new_file=|path:&str| {
        let mut options=std::fs::OpenOptions::new();options.write(true).create_new(true);
        #[cfg(unix)] {use std::os::unix::fs::OpenOptionsExt;options.mode(0o600);}
        options.open(path)
    };
    let args:Vec<String>=std::env::args().skip(2).collect();
    let mode=args.first().map(String::as_str).unwrap_or_else(||fail(USAGE));
    let mut options=std::collections::BTreeMap::new();
    if args.len().is_multiple_of(2) {fail(USAGE)}
    for pair in args[1..].chunks_exact(2) {if options.insert(pair[0].as_str(),pair[1].as_str()).is_some(){fail(USAGE)}}
    let allowed:&[&str]=match mode {"--dry-run"=>&["--key","--manifest","--backup"],"--apply"=>&["--manifest","--approve"],"--inventory"=>&[],_=>fail(USAGE)};
    if options.len()!=allowed.len() || options.keys().any(|k|!allowed.contains(k)){fail(USAGE)}
    let (_lock,o,cipher)=open_install(env,false);let c=&o.primary;
    repair::require_ownership(c,&cipher).unwrap_or_else(|e|fail(&e.0));
    let inventory=repair::inventory(c).unwrap_or_else(|e|fail(&e.0));
    if mode=="--inventory" {println!("{}",serde_json::to_string_pretty(&inventory).expect("inventory"));return 0}
    for account in inventory.iter().filter(|a|a.key_id.is_none()) {deltabadger::eline!("user {} venue {}: awaiting credentials; history remains incomplete",account.user_id,account.exchange_id);}
    let approved:Option<repair::Manifest>=if mode=="--apply" {
        let bytes=std::fs::read(options["--manifest"]).unwrap_or_else(|_|fail("cannot read repair manifest"));
        let m:repair::Manifest=serde_json::from_slice(&bytes).unwrap_or_else(|_|fail("invalid repair manifest"));
        if m.version!=repair::MANIFEST_VERSION {fail(repair::OLD_MANIFEST)}
        if m.digest()!=options["--approve"] {fail("approved digest does not match manifest")};Some(m)
    }else{None};
    let key_id=approved.as_ref().map(|m|m.key_id).unwrap_or_else(||options["--key"].parse().unwrap_or_else(|_|fail(USAGE)));
    let key=sync::load_key_of(c,key_id,&[binance::BINANCE,binance::BINANCE_US]).unwrap_or_else(|e|fail(&e.0));
    let (credentials,version)=sync::credentials_with_version(c,&cipher,key_id).unwrap_or_else(|e|fail(&e.0));
    let cutoff=approved.as_ref().map_or_else(chrono::Utc::now,|m|m.cutoff.parse().unwrap_or_else(|_|fail("invalid cutoff")));
    if approved.is_none() {
        // create_new prevents overwriting either the source database or an earlier backup.
        let _file=new_file(options["--backup"]).unwrap_or_else(|_|fail("backup must be a new writable file"));
        c.backup(rusqlite::MAIN_DB,options["--backup"],None).unwrap_or_else(|_|fail("consistent backup failed"));
    }
    let name=if key.exchange_type==binance::BINANCE_US {"binance_us"}else{"binance"};
    let stored=deltabadger::app_config::get(c,&cipher,&format!("proxy_{name}")).unwrap_or_else(|_|fail("unreadable proxy configuration"));
    let proxy=deltabadger::venue::http::proxy_for(name,stored,env);
    let rt=tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    let fetched=rt.block_on(async {
        let transport=LiveFactory::new().binance_transport(&credentials,proxy.as_deref());
        let venue=BinanceVenue::new(transport,binance::host(&key.exchange_type).expect("supported venue").0,&credentials.secret).background();
        repair::fetch(&venue,&SystemClock,cutoff,key.exchange_type==binance::BINANCE_US,Pacing::LIVE).await
    });
    let fetched=std::sync::Arc::new(fetched);
    let m=approved.unwrap_or_else(||repair::dry_run(c,&cipher,&key,&version,cutoff,&fetched).unwrap_or_else(|e|fail(&e.0)));
    if mode=="--dry-run" {
        let mut file=new_file(options["--manifest"]).unwrap_or_else(|_|fail("manifest must be a new writable file"));
        file.write_all(serde_json::to_string_pretty(&m).expect("manifest").as_bytes()).unwrap_or_else(|_|fail("cannot write manifest"));file.sync_all().unwrap_or_else(|_|fail("cannot persist manifest"));
        println!("approval digest: {}",m.digest());
    } else {
        repair::validate(c,&cipher,&key,&m,options["--approve"],&fetched).unwrap_or_else(|e|fail(&e.0));
        let mut inserted=0;
        let mut session=repair::ApplySession::new(std::sync::Arc::new(m.clone()),options["--approve"],fetched.clone()).unwrap_or_else(|e|fail(&e.0));
        for n in 0..m.batches.len() {inserted+=session.apply_batch(c,&cipher,&key,n).unwrap_or_else(|e|fail(&e.0));}
        session.verify(c,&cipher,&key).unwrap_or_else(|e|fail(&e.0));
        println!("inserted {inserted} rows; committed batches verified");
    }
    println!("{}",serde_json::to_string_pretty(&m.tally).expect("tally"));
    let gaps=m.coverage.iter().filter(|w|w.unresolved.is_some()).count();
    println!("{} unresolved buckets; {gaps} unreachable/excluded intervals; suppressed events remain unrecovered; no whole-history completion claim",m.unresolved.len());
    0
}

/// 2.x would open the database a URL names; this build only knows paths. Refusing keeps both engines' lock next to
/// the same file, and keeps a command from settling work against an install the operator did not mean.
fn refuse_url_overrides(env: &dyn Fn(&str) -> Option<String>) {
    if let Some(var) = ["DATABASE_URL", "PRIMARY_DATABASE_URL", "QUEUE_DATABASE_URL", "CACHE_DATABASE_URL", "CABLE_DATABASE_URL"]
        .into_iter()
        .find(|v| env(v).is_some_and(|x| !x.trim().is_empty()))
    {
        fail_as(Why::DatabaseUrl, &format!("{var} is set; this build supports only *_DATABASE_PATH"));
    }
}

fn web_problem(e: deltabadger::web::WebError) -> String {
    match e {
        deltabadger::web::WebError::Config(message) => message,
        other => format!("{other:?}"),
    }
}

/// `serve`'s port once it is read: from then on a refusal shows the refusal page there (PLAN-B2 r1.0).
static REFUSAL_PORT: std::sync::OnceLock<u16> = std::sync::OnceLock::new();

/// A refusal in the operator's words: on the desktop page, D5's line instead (`fail_as`).
fn fail(msg: &str) -> ! { fail_as(Why::Other, msg) }

/// A refusal with a desktop line: on the desktop, the page shows `why`'s line and the operator's `msg` goes to the log
/// only (`fail_with`); elsewhere, `msg` on both, as before.
fn fail_as(why: Why, msg: &str) -> ! {
    match DESKTOP.get() {
        Some(d) => fail_with(&d.line(why), msg),
        None => fail_plain(msg),
    }
}

/// A refusal already in the user's words (C5b, C6): the same text on every platform.
fn fail_plain(msg: &str) -> ! {
    deltabadger::eline!("deltabadger: {msg}");
    refuse(msg)
}

/// `serve`'s desktop wording (PLAN-B6 r1.10, r1.9, r2.4, r4.4, r5.2): set under DELTABADGER_PLATFORM=desktop, read as
/// `behind` reads the platform, with the folders the lines name: `<data>` = STORAGE_DIR's parent (the app sets
/// STORAGE_DIR=<data>/db) and the log folder = DELTABADGER_LOG_FILE's. Without either variable, today's wording.
static DESKTOP: std::sync::OnceLock<Desktop> = std::sync::OnceLock::new();

struct Desktop { data: std::path::PathBuf, db: std::path::PathBuf, log: std::path::PathBuf, paths: Paths }

/// What a desktop refusal is about: each has its line (`Desktop::line`).
#[derive(Clone, Copy)]
enum Why { WrongKeys, KeysIncomplete, FileMissing, Foreign, Migration, DatabaseUrl, SetAside, Other }

impl Desktop {
    fn from_env(env: &dyn Fn(&str) -> Option<String>) -> Option<Self> {
        let set = |name: &str| env(name).filter(|v| !v.trim().is_empty()).map(std::path::PathBuf::from);
        if !env("DELTABADGER_PLATFORM").is_some_and(|p| p.trim().eq_ignore_ascii_case("desktop")) { return None }
        let (db, file) = (set("STORAGE_DIR")?, set("DELTABADGER_LOG_FILE")?);
        Some(Self { data: db.parent()?.to_path_buf(), log: file.parent()?.to_path_buf(), paths: paths(env), db })
    }

    /// The page's line. Its phase sentence follows what this start changed (store::changed), never the refusal's kind:
    /// "Nothing was changed." only while nothing was; after a change, where a copy from before the update exists, that
    /// copy's folder. The migration line says what changed instead, and names the copy wherever one exists.
    fn line(&self, why: Why) -> String {
        let (secrets, db, log) = (self.data.join(".secrets"), self.db.display(), self.log.display());
        let copy = || if store::has_backup(&self.paths) {
            format!("A copy of your data from before the update is in {}.", store::backups_dir(&self.paths).display())
        } else { String::new() };
        let phase = if store::changed() { copy() } else { "Nothing was changed.".into() };
        let support = format!("Contact support and send them the files in {log}.");
        let again = format!("Quit Deltabadger and open it again. If this keeps happening, contact support and send them the files in {log}.");
        let parts = match why {
            Why::WrongKeys => vec![format!("Deltabadger didn't start: it can't read your data with the keys in {}. If that file was replaced or \
                deleted, quit Deltabadger, put the original file back, and open it again. If you set Deltabadger's keys yourself, they must be the \
                ones this data was made with.", secrets.display()), phase],
            Why::KeysIncomplete => vec![format!("Deltabadger didn't start: it doesn't have all the keys it needs to read your data. If you supplied \
                Deltabadger's keys yourself, open it again with the same complete keys. Otherwise, quit Deltabadger, put the original {} file back, \
                and open it again.", secrets.display()), phase],
            Why::FileMissing => vec![format!("Deltabadger didn't start: one of its two data files is missing from {db}. If you moved files out of \
                that folder, quit Deltabadger, put them back, and open it again."), phase],
            Why::Foreign => vec![format!("Deltabadger didn't start: the data in {db} isn't data this version can open."), phase, support],
            Why::Migration => vec!["Deltabadger didn't start: updating your data failed, and the last step was undone.".into(), copy(), support],
            Why::DatabaseUrl => vec!["Deltabadger didn't start: a DATABASE_URL setting on this computer points it elsewhere. Remove it, then open \
                Deltabadger again.".into(), phase],
            Why::SetAside => vec!["Deltabadger didn't start: it couldn't check your bots before starting them. Nothing was bought or sold.".into(), phase, again],
            Why::Other => vec!["Deltabadger didn't start.".into(), phase, again],
        };
        parts.into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" ")
    }
}

/// `fail`, with the operator's `detail` after the user's `line` on stderr; the refusal page shows the line alone.
fn fail_with(line: &str, detail: &str) -> ! {
    deltabadger::eline!("deltabadger: {line}\ndeltabadger: {detail}");
    refuse(line)
}

fn refuse(msg: &str) -> ! {
    // Every `fail` in `serve` comes before the takeover (claim_install): nothing was taken over from 2.x and nothing
    // trades. A new install bootstrap created is Rust's from its first commit (lease::begin_created), so a later refusal
    // leaves it Rust's and idle, as an exit did. The lock goes now; the idle handles the frames below read nothing more.
    if let Some(port) = REFUSAL_PORT.get() { lease::release_all(); std::process::exit(deltabadger::web::refused::serve(*port, msg)); }
    std::process::exit(1)
}
