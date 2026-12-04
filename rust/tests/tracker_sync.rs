//! Tracker sync wakes the existing registered jobs for this owner's reading keys.
mod common;
use common::web::{self, Browser, Csrf, TestClock};
use deltabadger::{jobs::{self, Job, JobFuture, Spec, Retry}, web::{csrf, session}};

fn browser(app: &deltabadger::web::App, owner: i64, hash: &str) -> Browser {
    let token = csrf::new_token();
    let data = session::SessionData { user: Some((owner,hash.chars().take(29).collect())), csrf: Some(token.clone()), ..Default::default() };
    Browser { cookie: Some(session::seal(&app.keys.session,&data,app.now())), page:Some(format!("<meta name=\"csrf-token\" content=\"{}\">",csrf::masked(&token))) }
}
const HEADERS: &[(&str,&str)] = &[("origin","http://localhost:3000"),("accept","text/vnd.turbo-stream.html, text/html")];

#[tokio::test(flavor="current_thread")]
async fn sync_no_keys_has_no_content_and_never_changes_credentials() {
    let (dir,opened,s) = common::install_alpaca();
    let c = opened.primary;
    c.execute("UPDATE users SET confirmed_at=created_at,setup_completed=1",[]).unwrap();
    c.execute("UPDATE api_keys SET status=2",[]).unwrap();
    let hash: String = c.query_row("SELECT encrypted_password FROM users WHERE id=?1",[s.user_id],|r|r.get(0)).unwrap();
    let app = web::app(dir.path(),web::SECRET,TestClock::at("2026-09-10T12:00:30.123456Z"));
    let mut b = browser(&app,s.user_id,&hash);
    for (status,kind) in [(2,0),(1,1)] {
        c.execute("UPDATE api_keys SET status=?1,key_type=?2",(status,kind)).unwrap();
        let response = b.send(&app,"POST","/tracker/sync",Some(&[]),Csrf::Header,HEADERS).await;
        assert_eq!(response.status,204);
        assert!(response.body.is_empty());
        assert_eq!(c.query_row("SELECT status FROM api_keys WHERE id=?1",[s.api_key_id],|r|r.get::<_,i64>(0)).unwrap(),status);
    }
}

#[tokio::test(flavor="current_thread")]
async fn sync_renders_the_real_progress_fragment() {
    let (dir,opened,s) = common::install_alpaca();
    let c = opened.primary;
    c.execute("UPDATE users SET confirmed_at=created_at,setup_completed=1",[]).unwrap();
    let hash: String = c.query_row("SELECT encrypted_password FROM users WHERE id=?1",[s.user_id],|r|r.get(0)).unwrap();
    let app = web::app(dir.path(),web::SECRET,TestClock::at("2026-09-10T12:00:30.123456Z"));
    let wakers = deltabadger::jobs::Wakers::default();
    app.attach_jobs(wakers.clone()).unwrap();
    let mut b = browser(&app,s.user_id,&hash);
    let response = b.send(&app,"POST","/tracker/sync",Some(&[]),Csrf::Header,HEADERS).await;
    // D-SYNC-STATUS-STREAM: no toast in the answer; the owner's sync_status stream shows it (web::sync_status), naming the
    // account whose import was just asked for.
    assert_eq!((response.status, response.body.as_str()),(204, ""));
    let pending = wakers.pending();
    let busy = |job: &str, scope: &str| pending.iter().any(|(j, sc)| j == job && sc.as_deref() == Some(scope));
    let accounts = deltabadger::sync::cache::importing(&c, s.user_id, &busy).unwrap();
    assert_eq!(accounts.len(), 1);
    let toast = deltabadger::web::sync_status::message("en", &deltabadger::web::sync_status::Toast::Import(vec!["Alpaca".into()]), false);
    assert!(toast.contains("id=\"sync-progress\"") && toast.contains("Alpaca") && !toast.contains("test-key"));
}

/// Plan Kraken sync K2: a reading Kraken key's tracker sync is announced and wakes its ledger and balance jobs.
#[tokio::test(flavor="current_thread")]
async fn sync_wakes_both_jobs_of_a_reading_kraken_key() {
    let (dir,opened,s) = common::install_alpaca();
    let c = opened.primary;
    c.execute("UPDATE users SET confirmed_at=created_at,setup_completed=1",[]).unwrap();
    c.execute("UPDATE exchanges SET type='Exchanges::Kraken',name='Kraken' WHERE id=?1",[s.exchange_id]).unwrap();
    let hash: String = c.query_row("SELECT encrypted_password FROM users WHERE id=?1",[s.user_id],|r|r.get(0)).unwrap();
    let clock = TestClock::at("2026-09-10T12:00:30.123456Z");
    let app = web::app(dir.path(),web::SECRET,clock.clone());
    let mut b = browser(&app,s.user_id,&hash);
    let (sent,mut heard) = tokio::sync::mpsc::unbounded_channel();
    let key = s.api_key_id;
    let probes: Vec<Box<dyn Job>> = vec![
        Box::new(Probe { name:deltabadger::sync::jobs::LEDGER_SYNC,key,inner:Box::new(deltabadger::sync::jobs::LedgerSync::new(ProbeVenue,key)),heard:sent.clone() }),
        Box::new(Probe { name:deltabadger::sync::jobs::BALANCE_SYNC,key,inner:Box::new(deltabadger::sync::jobs::BalanceSync::new(ProbeVenue,std::rc::Rc::new(deltabadger::sync::balances::NoPrices),key)),heard:sent.clone() }),
    ];
    let scheduler = jobs::Scheduler::new(rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap(),app.cipher.clone(),probes,None);
    app.attach_jobs(scheduler.wakers()).unwrap();
    // D-SYNC-STATUS-STREAM: what the runner reports to the import toast (web::sync_status).
    let reports = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
    let into = reports.clone();
    scheduler.wakers().on_change(move |job, scope| into.lock().unwrap().push((job.to_string(), scope.map(str::to_string))));
    let (stop,stopped) = tokio::sync::watch::channel(false);
    let requests = async {
        let response = b.send(&app,"POST","/tracker/sync",Some(&[]),Csrf::Header,HEADERS).await;
        assert_eq!(response.status,204);
        let mut jobs = vec![];
        for _ in 0..2 { jobs.push(tokio::time::timeout(std::time::Duration::from_secs(2),heard.recv()).await.unwrap().unwrap()); }
        jobs.sort();
        assert_eq!(jobs,vec![("balance_sync",key),("ledger_sync",key)]);
        stop.send(true).unwrap();
    };
    let ((),run) = tokio::join!(requests,scheduler.run(stopped,clock.as_ref()));
    run.unwrap();
    // The wake, the slot woken or started, and its end: the toast follows each; balance syncs are not reported.
    let reports = reports.lock().unwrap();
    let ledger = reports.iter().filter(|(job, scope)| job == "ledger_sync" && scope.as_deref() == Some(&key.to_string())).count();
    assert!(ledger >= 3, "{reports:?}");
    assert!(!reports.iter().any(|(job, _)| job == "balance_sync"), "{reports:?}");
}

// Exercise the real attributed jobs through a local, empty-account protocol adapter.
#[derive(Clone)] struct ProbeVenue;
struct ProbeTransport;
impl deltabadger::venue::http::Transport for ProbeTransport {
    async fn send(&self,r:&deltabadger::venue::http::HttpRequest)->Result<deltabadger::venue::http::HttpResponse,deltabadger::venue::http::TransportError> {
        let body=match r.path.as_str(){
            "/v2/account/activities"|"/v2/positions"=>"[]",
            "/v2/account"=>r#"{"status":"ACTIVE","cash":"0","currency":"USD"}"#,
            path=>panic!("unexpected probe request: {path}"),
        };
        Ok(deltabadger::venue::http::HttpResponse{status:200,body:body.into()})
    }
}
impl deltabadger::sync::jobs::Connect for ProbeVenue {
    type T=ProbeTransport;
    fn connect(&self,_:&deltabadger::crypto::Credentials)->deltabadger::venue::alpaca::AlpacaVenue<Self::T>{
        deltabadger::venue::alpaca::AlpacaVenue::new(ProbeTransport,deltabadger::venue::alpaca::Urls::for_passphrase(None))
    }
}
struct Probe { name: &'static str, key: i64, inner:Box<dyn Job>, heard: tokio::sync::mpsc::UnboundedSender<(&'static str,i64)> }
impl Job for Probe {
    fn spec(&self) -> Spec { Spec { name:self.name, scope:Some(self.key.to_string()),schedule:None,jitter:jobs::schedule::Jitter::NONE,retry:Retry::None,deadline:std::time::Duration::from_secs(5) } }
    fn wants(&self, event: &deltabadger::engine::events::EngineEvent) -> bool { self.inner.wants(event) }
    fn run<'a>(&'a self,cx:jobs::Cx<'a>,wakes:Vec<jobs::Wake>)->JobFuture<'a> {
        Box::pin(async move { self.run_attributed(cx,wakes).await.value })
    }
    fn run_attributed<'a>(&'a self,cx:jobs::Cx<'a>,wakes:Vec<jobs::Wake>)->jobs::AttributedJobFuture<'a> {
        Box::pin(async move { self.heard.send((self.name,self.key)).unwrap();self.inner.run_attributed(cx,wakes).await })
    }
}

#[tokio::test(flavor="current_thread")]
async fn sync_selects_owned_reading_keys_and_wakes_both_jobs_only_after_guard_and_csrf() {
    let (dir,opened,s) = common::install_alpaca();
    let c = opened.primary;
    c.execute("UPDATE users SET confirmed_at=created_at,setup_completed=1",[]).unwrap();
    c.execute("INSERT INTO users(id,email,encrypted_password,created_at,updated_at) VALUES(999,'foreign@example.test','x','2026-01-01','2026-01-01')",[]).unwrap();
    for (id,user,kind,status) in [(100,s.user_id,2,1),(101,s.user_id,1,1),(102,999,0,1),(103,s.user_id,0,2)] {
        c.execute("INSERT INTO api_keys(id,user_id,exchange_id,key,secret,key_type,status,created_at,updated_at) SELECT ?1,?2,exchange_id,key,secret,?3,?4,created_at,updated_at FROM api_keys WHERE id=?5",(id,user,kind,status,s.api_key_id)).unwrap();
    }
    let hash: String = c.query_row("SELECT encrypted_password FROM users WHERE id=?1",[s.user_id],|r|r.get(0)).unwrap();
    let clock = TestClock::at("2026-09-10T12:00:30.123456Z");
    let app = web::app(dir.path(),web::SECRET,clock.clone());
    let mut b = browser(&app,s.user_id,&hash);
    let (sent,mut heard) = tokio::sync::mpsc::unbounded_channel();
    let mut probes: Vec<Box<dyn Job>> = vec![];
    for key in [s.api_key_id,100,101,102,103] {
        for name in [deltabadger::sync::jobs::LEDGER_SYNC,deltabadger::sync::jobs::BALANCE_SYNC] {
            let inner:Box<dyn Job>=if name==deltabadger::sync::jobs::LEDGER_SYNC {
                Box::new(deltabadger::sync::jobs::LedgerSync::new(ProbeVenue,key))
            }else{
                Box::new(deltabadger::sync::jobs::BalanceSync::new(ProbeVenue,std::rc::Rc::new(deltabadger::sync::balances::NoPrices),key))
            };
            probes.push(Box::new(Probe { name,key,inner,heard:sent.clone() }));
        }
    }
    let scheduler = jobs::Scheduler::new(rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap(),app.cipher.clone(),probes,None);
    app.attach_jobs(scheduler.wakers()).unwrap();
    let (stop,stopped) = tokio::sync::watch::channel(false);
    let requests = async {
        assert_eq!(b.send(&app,"POST","/tracker/sync",Some(&[]),Csrf::None,HEADERS).await.status,302);
        assert!(tokio::time::timeout(std::time::Duration::from_millis(40),heard.recv()).await.is_err());
        c.execute("INSERT INTO bots(user_id,exchange_id,type,status,settings,transient_data,created_at,updated_at) VALUES(?1,?2,'Bots::DcaSingleAsset',1,'{}','{}','2026-01-01','2026-01-01')",(s.user_id,s.exchange_id)).unwrap();
        assert_eq!(b.send(&app,"POST","/tracker/sync",Some(&[]),Csrf::Header,HEADERS).await.status,422);
        assert!(tokio::time::timeout(std::time::Duration::from_millis(40),heard.recv()).await.is_err());
        c.execute("DELETE FROM bots",[]).unwrap();
        assert_eq!(b.send(&app,"POST","/tracker/sync",Some(&[]),Csrf::Header,HEADERS).await.status,204);
        let mut jobs = vec![];
        for _ in 0..2 { jobs.push(tokio::time::timeout(std::time::Duration::from_secs(2),heard.recv()).await.unwrap().unwrap()); }
        jobs.sort();
        assert_eq!(jobs,vec![("balance_sync",s.api_key_id),("ledger_sync",s.api_key_id)]);
        assert!(tokio::time::timeout(std::time::Duration::from_millis(40),heard.recv()).await.is_err());
        stop.send(true).unwrap();
    };
    let ((),run) = tokio::join!(requests,scheduler.run(stopped,clock.as_ref()));
    run.unwrap();
}

/// A ledger sync that holds the runner until released, counting its runs. It ends failed, which the runner records without a
/// credential origin.
/// It runs on a recorded order, as the ledger sync does, and keeps each run's wakes.
struct Gate { key: i64, runs: std::sync::Arc<std::sync::atomic::AtomicUsize>, entered: std::sync::Arc<tokio::sync::Notify>, release: std::sync::Arc<tokio::sync::Notify>,
              wakes: std::sync::Arc<std::sync::Mutex<Vec<Vec<jobs::Wake>>>>, narrow: bool }
impl Job for Gate {
    fn spec(&self) -> Spec { Spec { name:deltabadger::sync::jobs::LEDGER_SYNC, scope:Some(self.key.to_string()),schedule:None,jitter:jobs::schedule::Jitter::NONE,retry:Retry::None,deadline:std::time::Duration::from_secs(30) } }
    fn wants(&self, event: &deltabadger::engine::events::EngineEvent) -> bool { matches!(event, deltabadger::engine::events::EngineEvent::OrderRecorded { .. }) }
    fn run<'a>(&'a self,cx:jobs::Cx<'a>,wakes:Vec<jobs::Wake>)->JobFuture<'a> {
        // What the ledger sync says before it reads: whether this run reads narrow.
        cx.wakers.narrows(deltabadger::sync::jobs::LEDGER_SYNC, Some(&self.key.to_string()), self.narrow);
        Box::pin(async move { self.wakes.lock().unwrap().push(wakes); self.runs.fetch_add(1,std::sync::atomic::Ordering::SeqCst); self.entered.notify_one(); self.release.notified().await; jobs::Outcome::Failed("held".into()) })
    }
}
fn gate(key: i64) -> (Gate, std::sync::Arc<std::sync::atomic::AtomicUsize>, std::sync::Arc<tokio::sync::Notify>, std::sync::Arc<tokio::sync::Notify>) {
    let (runs, entered, release) = (std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)), std::sync::Arc::new(tokio::sync::Notify::new()), std::sync::Arc::new(tokio::sync::Notify::new()));
    (Gate { key, runs:runs.clone(), entered:entered.clone(), release:release.clone(), wakes:Default::default(), narrow:false }, runs, entered, release)
}
fn balance(key: i64, heard: &tokio::sync::mpsc::UnboundedSender<(&'static str,i64)>) -> Box<dyn Job> {
    Box::new(Probe { name:deltabadger::sync::jobs::BALANCE_SYNC,key,inner:Box::new(deltabadger::sync::jobs::BalanceSync::new(ProbeVenue,std::rc::Rc::new(deltabadger::sync::balances::NoPrices),key)),heard:heard.clone() })
}

/// 2.x's sync jobs were `limits_concurrency to: 1, on_conflict: :discard`: a press while the key's import runs queues no
/// second import (before, the runner kept the press's wake and ran the whole import again).
#[tokio::test(flavor="current_thread")]
async fn a_press_while_the_import_runs_queues_no_second_import() {
    let (dir,opened,s) = common::install_alpaca();
    let c = opened.primary;
    c.execute("UPDATE users SET confirmed_at=created_at,setup_completed=1",[]).unwrap();
    let hash: String = c.query_row("SELECT encrypted_password FROM users WHERE id=?1",[s.user_id],|r|r.get(0)).unwrap();
    let clock = TestClock::at("2026-09-10T12:00:30.123456Z");
    let app = web::app(dir.path(),web::SECRET,clock.clone());
    let mut b = browser(&app,s.user_id,&hash);
    let (sent,mut heard) = tokio::sync::mpsc::unbounded_channel();
    let key = s.api_key_id;
    let (ledger, runs, entered, release) = gate(key);
    let scheduler = jobs::Scheduler::new(rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap(),app.cipher.clone(),vec![Box::new(ledger),balance(key,&sent)],None);
    app.attach_jobs(scheduler.wakers()).unwrap();
    let (stop,stopped) = tokio::sync::watch::channel(false);
    let requests = async {
        let first = b.send(&app,"POST","/tracker/sync",Some(&[]),Csrf::Header,HEADERS).await;
        // D-SYNC-STATUS-STREAM: the toast is the owner's sync_status stream's (web::sync_status), never in the answer.
        assert_eq!((first.status, first.body.as_str()), (204, ""));
        tokio::time::timeout(std::time::Duration::from_secs(2),entered.notified()).await.unwrap();
        let second = b.send(&app,"POST","/tracker/sync",Some(&[]),Csrf::Header,HEADERS).await;
        assert_eq!((second.status, second.body.as_str()), (204, ""), "nothing to ask: the import in hand is this press's too");
        release.notify_one();
        assert_eq!(tokio::time::timeout(std::time::Duration::from_secs(2),heard.recv()).await.unwrap(), Some(("balance_sync",key)));
        // A second import, had the press queued one, runs after the balance sync.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        release.notify_one();
        stop.send(true).unwrap();
    };
    let ((),run) = tokio::join!(requests,scheduler.run(stopped,clock.as_ref()));
    run.unwrap();
    assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1, "the import ran once");
}

/// Two exchanges, one importing: a press syncs the idle one (and the busy key's balances) and leaves the running import alone.
#[tokio::test(flavor="current_thread")]
async fn a_press_syncs_the_idle_exchange_and_leaves_the_running_import_alone() {
    let (dir,opened,s) = common::install_alpaca();
    let c = opened.primary;
    c.execute("UPDATE users SET confirmed_at=created_at,setup_completed=1",[]).unwrap();
    c.execute("INSERT INTO exchanges (type, name, maker_fee, taker_fee, created_at, updated_at) VALUES ('Exchanges::Kraken', 'Kraken', '0.1', '0.1', '2026-01-01', '2026-01-01')",[]).unwrap();
    let kraken = c.last_insert_rowid();
    c.execute("INSERT INTO api_keys(user_id,exchange_id,key,secret,key_type,status,created_at,updated_at) SELECT user_id,?1,key,secret,key_type,status,created_at,updated_at FROM api_keys WHERE id=?2",(kraken,s.api_key_id)).unwrap();
    let (busy, idle) = (s.api_key_id, c.last_insert_rowid());
    let hash: String = c.query_row("SELECT encrypted_password FROM users WHERE id=?1",[s.user_id],|r|r.get(0)).unwrap();
    let clock = TestClock::at("2026-09-10T12:00:30.123456Z");
    let app = web::app(dir.path(),web::SECRET,clock.clone());
    let mut b = browser(&app,s.user_id,&hash);
    let (sent,mut heard) = tokio::sync::mpsc::unbounded_channel();
    let (ledger, runs, entered, release) = gate(busy);
    let idle_ledger: Box<dyn Job> = Box::new(Probe { name:deltabadger::sync::jobs::LEDGER_SYNC,key:idle,inner:Box::new(deltabadger::sync::jobs::LedgerSync::new(ProbeVenue,idle)),heard:sent.clone() });
    let scheduler = jobs::Scheduler::new(rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap(),app.cipher.clone(),vec![Box::new(ledger),balance(busy,&sent),idle_ledger,balance(idle,&sent)],None);
    let wakers = scheduler.wakers();
    app.attach_jobs(wakers.clone()).unwrap();
    let (stop,stopped) = tokio::sync::watch::channel(false);
    let requests = async {
        wakers.wake(deltabadger::sync::jobs::LEDGER_SYNC,Some(&busy.to_string()),None); // the nightly import, say
        tokio::time::timeout(std::time::Duration::from_secs(2),entered.notified()).await.unwrap();
        let press = b.send(&app,"POST","/tracker/sync",Some(&[]),Csrf::Header,HEADERS).await;
        assert_eq!((press.status, press.body.as_str()), (204, ""));
        release.notify_one();
        let mut jobs = vec![];
        for _ in 0..3 { jobs.push(tokio::time::timeout(std::time::Duration::from_secs(2),heard.recv()).await.unwrap().unwrap()); }
        jobs.sort();
        assert_eq!(jobs,vec![("balance_sync",busy),("balance_sync",idle),("ledger_sync",idle)]);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        release.notify_one();
        stop.send(true).unwrap();
    };
    let ((),run) = tokio::join!(requests,scheduler.run(stopped,clock.as_ref()));
    run.unwrap();
    assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// Item 3: an order-woken ledger sync reads only the account's traded pairs, so it does not cover a press: the press queues
/// one wide (manual) run after it, and a second press while it runs is folded into that same run.
#[tokio::test(flavor="current_thread")]
async fn a_press_while_an_order_woken_import_runs_queues_one_wide_run_after_it() {
    let (dir,opened,s) = common::install_alpaca();
    let c = opened.primary;
    c.execute("UPDATE users SET confirmed_at=created_at,setup_completed=1",[]).unwrap();
    let hash: String = c.query_row("SELECT encrypted_password FROM users WHERE id=?1",[s.user_id],|r|r.get(0)).unwrap();
    let clock = TestClock::at("2026-09-10T12:00:30.123456Z");
    let app = web::app(dir.path(),web::SECRET,clock.clone());
    let mut b = browser(&app,s.user_id,&hash);
    let (sent,_heard) = tokio::sync::mpsc::unbounded_channel();
    let key = s.api_key_id;
    let (mut ledger, runs, entered, release) = gate(key);
    ledger.narrow = true; // an order-woken Binance import of a healthy key
    let wakes = ledger.wakes.clone();
    let mut events = deltabadger::engine::events::EngineEvents::default();
    let rx = events.subscribe();
    let scheduler = jobs::Scheduler::new(rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap(),app.cipher.clone(),vec![Box::new(ledger),balance(key,&sent)],Some(rx));
    app.attach_jobs(scheduler.wakers()).unwrap();
    let (stop,stopped) = tokio::sync::watch::channel(false);
    let requests = async {
        events.send(deltabadger::engine::events::EngineEvent::OrderRecorded { bot_id: 1, transaction_id: 1 });
        tokio::time::timeout(std::time::Duration::from_secs(2),entered.notified()).await.unwrap();
        for _ in 0..2 { assert_eq!(b.send(&app,"POST","/tracker/sync",Some(&[]),Csrf::Header,HEADERS).await.status, 204); }
        release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(2),entered.notified()).await.expect("a wide run follows the order-woken one");
        release.notify_one();
        // A third run, had the second press queued one of its own.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        release.notify_one();
        stop.send(true).unwrap();
    };
    let ((),run) = tokio::join!(requests,scheduler.run(stopped,clock.as_ref()));
    run.unwrap();
    assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 2, "the order's run, then one wide run");
    let wakes = wakes.lock().unwrap();
    assert!(matches!(wakes[0].as_slice(), [jobs::Wake::Event(_)]), "{wakes:?}");
    assert!(!wakes[1].is_empty() && wakes[1].iter().all(|w| *w == jobs::Wake::Manual(None)), "{wakes:?}");
}

/// Alpaca's answers, the first held until released: a real ledger sync held mid-import.
#[derive(Clone)]
struct HeldVenue { entered: std::sync::Arc<tokio::sync::Notify>, release: std::sync::Arc<tokio::sync::Notify>, first: std::sync::Arc<std::sync::atomic::AtomicBool> }
impl deltabadger::sync::jobs::Connect for HeldVenue {
    type T=HeldTransport;
    fn connect(&self,_:&deltabadger::crypto::Credentials)->deltabadger::venue::alpaca::AlpacaVenue<Self::T>{
        deltabadger::venue::alpaca::AlpacaVenue::new(HeldTransport(self.clone()),deltabadger::venue::alpaca::Urls::for_passphrase(None))
    }
}
struct HeldTransport(HeldVenue);
impl deltabadger::venue::http::Transport for HeldTransport {
    async fn send(&self,r:&deltabadger::venue::http::HttpRequest)->Result<deltabadger::venue::http::HttpResponse,deltabadger::venue::http::TransportError> {
        if self.0.first.swap(false,std::sync::atomic::Ordering::SeqCst) { self.0.entered.notify_one(); self.0.release.notified().await; }
        deltabadger::venue::http::Transport::send(&ProbeTransport,r).await
    }
}

/// Whatever a finished sync wakes next (the tracker's walk): here, nothing.
struct Idle(&'static str, Option<String>);
impl Job for Idle {
    fn spec(&self) -> Spec { Spec { name:self.0, scope:self.1.clone(),schedule:None,jitter:jobs::schedule::Jitter::NONE,retry:Retry::None,deadline:std::time::Duration::from_secs(5) } }
    fn run<'a>(&'a self,_cx:jobs::Cx<'a>,_wakes:Vec<jobs::Wake>)->JobFuture<'a> { Box::pin(async { jobs::Outcome::Failed("idle".into()) }) }
}

/// Item 3 (Codex r1 #1): an order woke a sync that reads wide (any venue but Binance: here Alpaca's, the real job): a press
/// while it runs is that run's, as before; no second import follows.
#[tokio::test(flavor="current_thread")]
async fn a_press_while_an_order_woken_wide_import_runs_queues_no_second_import() {
    let (dir,opened,s) = common::install_alpaca();
    let c = opened.primary;
    c.execute("UPDATE users SET confirmed_at=created_at,setup_completed=1",[]).unwrap();
    let hash: String = c.query_row("SELECT encrypted_password FROM users WHERE id=?1",[s.user_id],|r|r.get(0)).unwrap();
    let clock = TestClock::at("2026-09-10T12:00:30.123456Z");
    let app = web::app(dir.path(),web::SECRET,clock.clone());
    let mut b = browser(&app,s.user_id,&hash);
    let (sent,mut heard) = tokio::sync::mpsc::unbounded_channel();
    let key = s.api_key_id;
    let venue = HeldVenue { entered: Default::default(), release: Default::default(), first: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)) };
    let ledger = Box::new(Probe { name:deltabadger::sync::jobs::LEDGER_SYNC,key,inner:Box::new(deltabadger::sync::jobs::LedgerSync::new(venue.clone(),key)),heard:sent.clone() });
    let mut events = deltabadger::engine::events::EngineEvents::default();
    let rx = events.subscribe();
    // The seed's cipher, so the key reads (the app's is the web's test secret).
    let scheduler = jobs::Scheduler::new(rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap(),common::seed::cipher(),vec![ledger,balance(key,&sent)],Some(rx))
        .with_resolver(Box::new(|name, scope| Ok(Box::new(Idle(Box::leak(name.to_string().into_boxed_str()), scope.map(String::from))) as Box<dyn Job>)));
    app.attach_jobs(scheduler.wakers()).unwrap();
    let (stop,stopped) = tokio::sync::watch::channel(false);
    let requests = async {
        events.send(deltabadger::engine::events::EngineEvent::OrderRecorded { bot_id: 1, transaction_id: 1 });
        tokio::time::timeout(std::time::Duration::from_secs(2),venue.entered.notified()).await.expect("the order's import reads the venue");
        assert_eq!(b.send(&app,"POST","/tracker/sync",Some(&[]),Csrf::Header,HEADERS).await.status, 204);
        venue.release.notify_one();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let _ = stop.send(true);
    };
    let ((),run) = tokio::join!(requests,scheduler.run(stopped,clock.as_ref()));
    run.unwrap();
    let mut ran = vec![];
    while let Ok(job) = heard.try_recv() { ran.push(job); }
    ran.sort();
    assert_eq!(ran, vec![("balance_sync",key),("ledger_sync",key)], "the order's import ran once; the press asked only the balances");
}
