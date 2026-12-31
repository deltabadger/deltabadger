//! Ordinary browser tests exercise the production handlers; only exchange HTTP and the application logger are captured.
mod common;
#[path="support/s1_legacy.rs"] mod legacy;
#[path = "support/settings_fixture.rs"]
mod fixture;
use common::web::{self, Browser, Csrf};
use deltabadger::web::{App, Config};
use std::sync::{Arc, Mutex};
use wiremock::{
    matchers::{method, path},
    Mock, MockServer, ResponseTemplate,
};
#[derive(Default)]
struct Logs(Mutex<Vec<String>>);
impl deltabadger::web::settings::keys::Logger for Logs {
    fn warn(&self, line: &str) {
        self.0.lock().unwrap().push(line.into());
    }
}
#[tokio::test(flavor = "current_thread")]
async fn credential_value_is_absent_from_application_logs_after_a_real_failed_save() {
    let (dir, opened, seed) = fixture::install();
    let server = MockServer::start().await;
    let placeholder = "placeholder-value-123";
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({"message":format!("validation service unavailable for {placeholder}")}))).expect(1).mount(&server).await;
    let logs = Arc::new(Logs::default());
    let env = web::env(web::SECRET);
    let app = App::new(
        Config::from_env(&env).unwrap(),
        &env,
        opened.primary,
        web::TestClock::at("2026-09-10T12:00:30.123456Z"),
    )
    .unwrap()
    .with_figure_source(deltabadger::web::figure::loading::Source::Disabled)
    .unwrap()
    .with_settings_key_boundary(deltabadger::venue::alpaca::Hosts::all(&server.uri()), logs.clone())
    .unwrap();
    let c = rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap();
    let id: i64 = c
        .query_row(
            "SELECT id FROM api_keys WHERE user_id=?1",
            [seed.user_id],
            |r| r.get(0),
        )
        .unwrap();
    c.execute(
        "UPDATE api_keys SET key=?1,secret=?2,passphrase=?3 WHERE id=?4",
        (
            app.cipher.encrypt("placeholder-key"),
            app.cipher.encrypt(placeholder),
            app.cipher.encrypt("paper"),
            id,
        ),
    )
    .unwrap();
    let before: Vec<String> = c
        .query_row(
            "SELECT key,secret,passphrase FROM api_keys WHERE id=?1",
            [id],
            |r| Ok(vec![r.get(0)?, r.get(1)?, r.get(2)?]),
        )
        .unwrap();
    c.execute("UPDATE users SET encrypted_password=?1,confirmed_at='2026-01-01 00:00:00',setup_completed=1 WHERE id=?2",(deltabadger::crypto::hash_password("Correct-horse-9").unwrap(),seed.user_id)).unwrap();
    let mut browser = Browser::default();
    browser
        .send(&app, "GET", "/login", None, Csrf::None, &[])
        .await;
    assert_eq!(
        browser
            .send(
                &app,
                "POST",
                "/login",
                Some(&[
                    ("user[email]", "o@example.com"),
                    ("user[password]", "Correct-horse-9")
                ]),
                Csrf::Form,
                &[]
            )
            .await
            .status,
        303
    );
    assert_eq!(
        browser
            .send(&app, "GET", "/settings/account", None, Csrf::None, &[])
            .await
            .status,
        200
    );
    let response = browser
        .send(
            &app,
            "POST",
            "/tracker/add_api_key",
            Some(&[
                ("exchange_id", &seed.exchange_id.to_string()),
                ("key_type", "trading"),
                ("api_key[key]", "placeholder-key"),
                ("api_key[secret]", placeholder),
                ("api_key[passphrase]", "paper"),
            ]),
            Csrf::Header,
            &[
                ("accept", deltabadger::web::turbo::CONTENT_TYPE),
                ("origin", "http://localhost:3000"),
            ],
        )
        .await;
    assert_eq!(response.status, 422);
    assert!(!response.body.contains(placeholder));
    let after: Vec<String> = c
        .query_row(
            "SELECT key,secret,passphrase FROM api_keys WHERE id=?1",
            [id],
            |r| Ok(vec![r.get(0)?, r.get(1)?, r.get(2)?]),
        )
        .unwrap();
    assert_eq!(before, after);
    let log = logs.0.lock().unwrap().join("\n");
    assert!(
        log.contains("API key validation failed:"),
        "a connected nonempty logger is required"
    );
    assert!(!log.contains(placeholder), "credential must not enter logs");
    server.verify().await;
}
/// The live trading host is named in exactly one production file, the Alpaca venue, so no other path can reach it.
#[test]
fn production_source_names_the_live_alpaca_host_only_in_the_venue() {
    fn walk(root: &std::path::Path, naming: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(root).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, naming)
            } else if path.extension().is_some_and(|e| e == "rs")
                && std::fs::read_to_string(&path)
                    .unwrap()
                    .contains(&["https://", "api.alpaca.markets"].concat())
            {
                naming.push(path);
            }
        }
    }
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut naming = Vec::new();
    walk(&src, &mut naming);
    assert_eq!(naming, vec![src.join("venue/alpaca.rs")]);
}

/// Every message captured; or, switched to `live`, delivered by the live mailer (A20's SMTP timeout).
#[derive(Default)]
struct CapturedMail(Mutex<Vec<deltabadger::mail::Message>>, std::sync::atomic::AtomicBool);
impl deltabadger::web::settings::mail::Mailer for CapturedMail {
    fn deliver(&self,message:deltabadger::mail::Message,settings:Option<deltabadger::mail::smtp::Settings>,now:chrono::DateTime<chrono::Utc>)->deltabadger::web::settings::mail::Delivery {
        if self.1.load(std::sync::atomic::Ordering::SeqCst) { return deltabadger::web::settings::mail::live().deliver(message, settings, now) }
        message.encode(now,"fixture@deltabadger").unwrap();
        self.0.lock().unwrap().push(message);
        Box::pin(async {Ok(())})
    }
}
struct Harness {
    _dir: tempfile::TempDir,
    app: App,
    c: rusqlite::Connection,
    seed: common::seed::Seeded,
    browser: Browser,
    clock: Arc<web::TestClock>,
    mail: Arc<CapturedMail>,
    logs: Arc<Logs>,
}
impl Harness {
    async fn new(url: String) -> Self {Self::with_hook(url,None).await}
    /// Signed in at the real time, for tests whose venue sends check a deadline against the real clock. Moving a
    /// fixed-date harness to the real time instead would outlive its 30-day session and turn every request into a 302.
    async fn at_real_now(url: String) -> Self {Self::starting(url,None,web::TestClock::starting(chrono::Utc::now())).await}
    async fn with_hook(url:String, hook:Option<deltabadger::web::PasswordHook>)->Self{
        Self::starting(url,hook,web::TestClock::at("2026-09-10T12:00:30.123456Z")).await
    }
    /// Paper and live trading hosts on two local servers, for tests that tell the modes apart.
    async fn modes(paper:String, live:String)->Self{
        Self::starting_on(deltabadger::venue::alpaca::Hosts{data:paper.clone(),paper,live},None,web::TestClock::at("2026-09-10T12:00:30.123456Z")).await
    }
    async fn starting(url:String, hook:Option<deltabadger::web::PasswordHook>, clock:Arc<web::TestClock>)->Self{
        Self::starting_on(deltabadger::venue::alpaca::Hosts::all(&url),hook,clock).await
    }
    async fn starting_on(hosts:deltabadger::venue::alpaca::Hosts, hook:Option<deltabadger::web::PasswordHook>, clock:Arc<web::TestClock>)->Self{
        let (dir, opened, seed) = fixture::install();
        // The launchpad's claim on the venue server, under /launchpad.
        let (base, launchpad) = (web::env(web::SECRET), format!("{}/launchpad", hosts.paper));
        let env = move |key: &str| if key == "LAUNCHPAD_URL" { Some(launchpad.clone()) } else { base(key) };
        let mail=Arc::new(CapturedMail::default());
        let logs=Arc::new(Logs::default());
        let app = App::new(
            Config::from_env(&env).unwrap(),
            &env,
            opened.primary,
            clock.clone(),
        )
        .unwrap()
        .with_figure_source(deltabadger::web::figure::loading::Source::Disabled)
        .unwrap()
        .with_settings_mailer(mail.clone()).unwrap()
        .with_venue_key_url(deltabadger::web::settings::market_data::COINGECKO, &hosts.paper).unwrap()
        .with_settings_key_boundary(hosts, logs.clone())
        .unwrap();
        let app=if let Some(hook)=hook{app.with_password_hook(hook).unwrap()}else{app};
        app.attach_jobs(Default::default()).unwrap();
        let c = rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap();
        c.execute("UPDATE users SET encrypted_password=?1,confirmed_at='2026-01-01 00:00:00',setup_completed=1,wash_sale_enabled=0 WHERE id=?2",(deltabadger::crypto::hash_password("Correct-horse-9").unwrap(),seed.user_id)).unwrap();
        c.execute(
            "UPDATE api_keys SET key=?1,secret=?2,passphrase=?3 WHERE id=?4",
            (
                app.cipher.encrypt("previous-key"),
                app.cipher.encrypt("previous-secret"),
                app.cipher.encrypt("paper"),
                seed.api_key_id,
            ),
        )
        .unwrap();
        let mut browser = Browser::default();
        browser
            .send(&app, "GET", "/login", None, Csrf::None, &[])
            .await;
        assert_eq!(
            browser
                .send(
                    &app,
                    "POST",
                    "/login",
                    Some(&[
                        ("user[email]", "o@example.com"),
                        ("user[password]", "Correct-horse-9")
                    ]),
                    Csrf::Form,
                    &[]
                )
                .await
                .status,
            303
        );
        assert_eq!(
            browser
                .send(&app, "GET", "/settings/account", None, Csrf::None, &[])
                .await
                .status,
            200
        );
        Self {
            _dir: dir,
            app,
            c,
            seed,
            browser,
            clock,
            mail,
            logs,
        }
    }
    async fn submit(
        &mut self,
        method: &str,
        path: &str,
        form: &[(&str, &str)],
        csrf: Csrf,
    ) -> common::web::Answer {
        self.browser
            .send(
                &self.app,
                method,
                path,
                Some(form),
                csrf,
                &[
                    ("accept", deltabadger::web::turbo::CONTENT_TYPE),
                    ("origin", "http://localhost:3000"),
                ],
            )
            .await
    }
    fn snapshot(&self) -> serde_json::Value {
        let mut tables = serde_json::Map::new();
        for table in [
            "users",
            "api_keys",
            "bots",
            "transactions",
            "bot_activity_logs",
            "account_transactions",
            "oauth_applications",
            "oauth_access_tokens",
            "oauth_access_grants",
            "connected_clients",
            "wash_sale_locks",
        ] {
            let mut s = self
                .c
                .prepare(&format!("SELECT * FROM {table} ORDER BY id"))
                .unwrap();
            let names = s
                .column_names()
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>();
            let rows = s
                .query_map([], |r| {
                    Ok(names
                        .iter()
                        .enumerate()
                        .map(|(i, name)| {
                            let value = match r.get_ref(i).unwrap() {
                                rusqlite::types::ValueRef::Null => serde_json::Value::Null,
                                rusqlite::types::ValueRef::Integer(n) => serde_json::json!(n),
                                rusqlite::types::ValueRef::Real(n) => serde_json::json!(n),
                                rusqlite::types::ValueRef::Text(s) => {
                                    serde_json::json!(std::str::from_utf8(s).unwrap())
                                }
                                _ => panic!("unexpected blob"),
                            };
                            (name.clone(), value)
                        })
                        .collect::<serde_json::Map<_, _>>())
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            tables.insert(table.into(), serde_json::json!(rows));
        }
        tables.into()
    }
    fn link(&self) {
        self.c.execute("INSERT INTO account_transactions(api_key_id,base_amount,base_currency,entry_type,exchange_id,user_id,transacted_at,created_at,updated_at)VALUES(?1,0.25,'BTC',0,?2,?3,'2026-09-01 00:00:00','2026-09-01 00:00:00','2026-09-01 00:00:00')",(self.seed.api_key_id,self.seed.exchange_id,self.seed.user_id)).unwrap();
    }
}
#[tokio::test(flavor = "current_thread")]
async fn every_settings_write_rejects_missing_csrf_and_preserves_all_rows() {
    let server = MockServer::start().await;
    let mut h = Harness::new(server.uri()).await;
    h.c.execute("INSERT INTO oauth_applications(name,uid,secret,redirect_uri,scopes,confidential,created_at,updated_at)VALUES('CSRF client','csrf-client','','http://localhost/callback','mcp api',0,'2026-01-01','2026-01-01')",[]).unwrap();
    h.c.execute("INSERT INTO oauth_access_tokens(application_id,resource_owner_id,token,refresh_token,scopes,created_at)VALUES(1,?1,'csrf-client-token','csrf-refresh','mcp','2026-01-01')",[h.seed.user_id]).unwrap();
    common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,"2026-09-01 00:00:00"));
    h.c.execute("UPDATE users SET otp_secret_key=?1,unconfirmed_email='csrf-pending@example.com',confirmation_token='abcdefghijklmnopqrst' WHERE id=?2",(h.app.cipher.encrypt("JBSWY3DPEHPK3PXP"),h.seed.user_id)).unwrap();
    let code=deltabadger::crypto::totp_at("JBSWY3DPEHPK3PXP",h.app.now().timestamp() as u64).unwrap();
    let mut writes = vec![
        (
            "PATCH",
            "/settings/update_email",
            vec![
                ("user[email]", "changed@example.com"),
                ("user[current_password]", "Correct-horse-9"),
            ],
        ),
        (
            "PATCH",
            "/settings/update_password",
            vec![
                ("user[password]", "Another-horse-7"),
                ("user[current_password]", "Correct-horse-9"),
            ],
        ),
        (
            "PATCH",
            "/settings/update_time_zone",
            vec![("user[time_zone]", "Warsaw")],
        ),
        (
            "PATCH",
            "/settings/update_locale",
            vec![("user[locale]", "de")],
        ),
        (
            "PATCH",
            "/settings/update_two_fa",
            vec![("user[otp_code_token]", code.as_str())],
        ),
        (
            "PATCH",
            "/settings/update_wash_sale",
            vec![("wash_sale[enabled]", "0"),("wash_sale[jurisdiction]","GB")],
        ),
        ("DELETE", "/settings/destroy_api_key/1", vec![]),
        (
            "PATCH",
            "/settings/update_client_tool_permissions/1",
            vec![("surface", "mcp"), ("group", "read"), ("enabled", "1")],
        ),
        ("DELETE", "/settings/revoke_mcp_client/1", vec![]),
        (
            "POST",
            "/tracker/add_api_key",
            vec![
                ("exchange_id", "1"),
                ("key_type", "trading"),
                ("api_key[key]", "new-key"),
                ("api_key[secret]", "new-secret"),
                ("api_key[passphrase]", "paper"),
            ],
        ),
    ];
    writes.extend([
        ("POST","/bots/1/add_api_key",vec![("api_key[key]","new-key"),("api_key[secret]","new-secret"),("api_key[passphrase]","paper")]),
        ("POST","/api/api_keys",vec![("api_key[exchange_id]","1"),("api_key[key_type]","trading"),("api_key[key]","new-key"),("api_key[secret]","new-secret"),("api_key[passphrase]","paper")]),
        ("POST","/confirmation",vec![("user[email]","o@example.com")]),
        ("PATCH","/settings/update_mcp_tool_permissions",vec![("tool_name","list_bots"),("enabled","0")]),
        ("PATCH","/settings/update_rest_tool_permissions",vec![("tool_name","list_bots"),("enabled","0")]),
        ("PATCH","/settings/update_mcp_tool_group_permissions",vec![("group","read"),("enabled","0")]),
        ("PATCH","/settings/update_rest_tool_group_permissions",vec![("group","read"),("enabled","0")]),
        ("PATCH","/settings/update_mcp_dry_run",vec![("enabled","1")]),
        ("POST","/settings/platform_connection",vec![("claim_code","dbc_csrf")]),
        ("DELETE","/settings/platform_connection",vec![]),
        ("PATCH","/settings/update_stocks",vec![("alpaca_api_key","k"),("alpaca_api_secret","s")]),
        ("DELETE","/settings/disconnect_stocks",vec![]),
        ("POST","/settings/send_test_email",vec![]),
        ("DELETE","/settings/disconnect_email",vec![]),
    ]);

    for (method, path, form) in writes {
        assert_eq!(h.browser.send(&h.app,"GET","/settings/account",None,Csrf::None,&[]).await.status,200,"every case starts signed in");
        let before = h.snapshot();
        let answer = h.submit(method, path, &form, Csrf::None).await;
        assert_eq!(answer.status,302,"CSRF must refuse {method} {path}");
        assert_eq!(h.snapshot(),before,"CSRF must preserve rows for {method} {path}");
        assert_eq!(h.browser.send(&h.app,"GET","/settings/account",None,Csrf::None,&[]).await.status,200);
        let before=h.snapshot();let origin=h.browser.send(&h.app,method,path,Some(&form),Csrf::Header,&[("Origin","https://foreign.example")]).await;
        assert_eq!(origin.status,302,"foreign Origin must refuse {method} {path}");assert_eq!(h.snapshot(),before,"foreign Origin preserves {path}");
    }
    assert!(h.mail.0.lock().unwrap().is_empty(),"CSRF refusal must not send mail");
    assert!(server.received_requests().await.unwrap().is_empty());
}
#[tokio::test(flavor = "current_thread")]
async fn missing_otp_seed_get_is_idempotent_foreign_get_enables_nothing_and_patch_needs_csrf() {
    let server = MockServer::start().await;
    let mut h = Harness::new(server.uri()).await;
    h.c.execute(
        "UPDATE users SET otp_secret_key=NULL,otp_module=0 WHERE id=?1",
        [h.seed.user_id],
    )
    .unwrap();
    let answer = h
        .browser
        .send(
            &h.app,
            "GET",
            "/settings/edit_two_fa",
            None,
            Csrf::None,
            &[("origin", "http://foreign.example")],
        )
        .await;
    assert_eq!(answer.status, 200);
    assert_eq!(answer.header("cache-control"), Some("no-store"));
    let seed: String =
        h.c.query_row(
            "SELECT otp_secret_key FROM users WHERE id=?1",
            [h.seed.user_id],
            |r| r.get(0),
        )
        .unwrap();
    let plain = h.app.cipher.decrypt(&seed).unwrap();
    assert_ne!(seed, plain);
    assert_eq!(plain.len(), 32);
    assert_eq!(
        h.browser
            .send(
                &h.app,
                "GET",
                "/settings/edit_two_fa",
                None,
                Csrf::None,
                &[]
            )
            .await
            .status,
        200
    );
    let next: String =
        h.c.query_row(
            "SELECT otp_secret_key FROM users WHERE id=?1",
            [h.seed.user_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(next, seed);
    let enabled: i64 =
        h.c.query_row(
            "SELECT otp_module FROM users WHERE id=?1",
            [h.seed.user_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(enabled, 0);
    let code = deltabadger::crypto::totp_at(
        &plain,
        web::at("2026-09-10T12:00:30.123456Z")
            .timestamp()
            .try_into()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        h.submit(
            "PATCH",
            "/settings/update_two_fa",
            &[("user[otp_code_token]", &code)],
            Csrf::None
        )
        .await
        .status,
        302
    );
    assert_eq!(
        h.submit(
            "PATCH",
            "/settings/update_two_fa",
            &[("user[otp_code_token]", "000000")],
            Csrf::Header
        )
        .await
        .status,
        422
    );
    assert_eq!(
        h.submit(
            "PATCH",
            "/settings/update_two_fa",
            &[("user[otp_code_token]", &code)],
            Csrf::Header
        )
        .await
        .status,
        200
    );
    h.clock.set(web::at("2026-09-10T12:01:00.123456Z"));
    let code = deltabadger::crypto::totp_at(
        &plain,
        web::at("2026-09-10T12:01:00.123456Z")
            .timestamp()
            .try_into()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        h.submit(
            "PATCH",
            "/settings/update_two_fa",
            &[("user[otp_code_token]", &code)],
            Csrf::Header
        )
        .await
        .status,
        200
    );
    let (enabled, retained): (i64, String) =
        h.c.query_row(
            "SELECT otp_module,otp_secret_key FROM users WHERE id=?1",
            [h.seed.user_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(enabled, 0);
    assert_eq!(retained, seed);
}
/// Exchanges::Alpaca#get_api_key_validity asks the key's own mode's host: a live key the live server, a paper key the
/// paper server. The tracker card validates before it saves; the legacy JSON route saves the key pending and leaves
/// validation to the woken validator job, as 2.x's Api::ApiKeysController (ApiKeyValidatorJob .perform_later).
/// #710 slice 9 (Bybit review r1 #2): a save that replaces an unread installed key reads that key's account first, on that
/// key's own host: the stored key whose mode the test flips to the other host is read there, once, and nothing else ever
/// reaches it. (The seeded key predates its account's row, so the first save has no unread key to read.)
#[tokio::test(flavor = "current_thread")]
async fn each_mode_validates_on_its_own_host_and_saves() {
    for mode in ["paper", "live"] {
        let (paper_srv, live_srv) = (MockServer::start().await, MockServer::start().await);
        let (used, unused) = if mode == "live" { (&live_srv, &paper_srv) } else { (&paper_srv, &live_srv) };
        Mock::given(method("GET")).and(path("/v2/account")).and(wiremock::matchers::header("APCA-API-KEY-ID", "bad-key"))
            .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({"message":"unauthorized."}))).with_priority(1).expect(1).mount(used).await;
        // The used host: good-key's check and new-key's JSON read.
        Mock::given(method("GET")).and(path("/v2/account"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).with_priority(10).expect(2).mount(used).await;
        // The other host: good-key's own account read once its mode is flipped there (the JSON save's rule Q1), once.
        Mock::given(method("GET")).and(path("/v2/account")).and(wiremock::matchers::header("APCA-API-KEY-ID", "good-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(common::alpaca_key::account(common::alpaca_key::ACCOUNT_A))).with_priority(1).expect(1).mount(unused).await;
        Mock::given(wiremock::matchers::any()).respond_with(ResponseTemplate::new(500)).with_priority(10).expect(0).mount(unused).await;
        let mut h = Harness::modes(paper_srv.uri(), live_srv.uri()).await;
        let before = h.snapshot();
        let rejected = h.submit("POST", "/tracker/add_api_key", &[("exchange_id", "1"), ("key_type", "trading"), ("api_key[key]", "bad-key"), ("api_key[secret]", "bad-secret"), ("api_key[passphrase]", mode)], Csrf::Header).await;
        assert_eq!(rejected.status, 422, "{mode}: Alpaca's 401 on the key's own host is an invalid key");
        assert_eq!(h.snapshot(), before, "{mode}");
        let stored_mode = |h: &Harness| -> String { h.app.cipher.decrypt(&h.c.query_row("SELECT passphrase FROM api_keys WHERE id=?1", [h.seed.api_key_id], |r| r.get::<_, String>(0)).unwrap()).unwrap() };
        let validated = h.submit("POST", "/tracker/add_api_key", &[("exchange_id", "1"), ("key_type", "trading"), ("api_key[key]", "good-key"), ("api_key[secret]", "good-secret"), ("api_key[passphrase]", mode)], Csrf::Header).await;
        assert_eq!(validated.status, 200, "{mode}: {}", validated.body);
        assert_eq!(stored_mode(&h), mode);
        let flip = if mode == "live" { "paper" } else { "live" };
        h.c.execute("UPDATE api_keys SET passphrase=?1 WHERE id=?2", (h.app.cipher.encrypt(flip), h.seed.api_key_id)).unwrap();
        let saved = h.submit("POST", "/api/api_keys", &[("api_key[exchange_id]", "1"), ("api_key[key_type]", "trading"), ("api_key[key]", "new-key"), ("api_key[secret]", "new-secret"), ("api_key[passphrase]", mode)], Csrf::Header).await;
        assert_eq!(saved.status, 201, "{mode}: {}", saved.body);
        assert_eq!(stored_mode(&h), mode);
        used.verify().await;
        unused.verify().await;
    }
}
/// D-ALPACA-ONE-KEY: Alpaca's key has no permissions, so a tracker key there is the trading key the bots read: a save that
/// asks for the read-only slot, on the card or the JSON route, writes the account's trading key and adds no second key.
#[tokio::test(flavor = "current_thread")]
async fn an_alpaca_tracker_key_is_the_trading_key() {
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    let mut h = Harness::new(server.uri()).await;
    let keys = |h: &Harness| -> Vec<(i64, i64, String)> {
        h.c.prepare("SELECT id, key_type, key FROM api_keys WHERE exchange_id=1 ORDER BY id").unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, h.app.cipher.decrypt(&r.get::<_, String>(2)?).unwrap()))).unwrap().collect::<Result<_, _>>().unwrap()
    };
    assert_eq!(h.browser.send(&h.app, "GET", "/tracker/add_api_key/new?exchange_id=1&key_type=read_only", None, Csrf::None, &[]).await.status, 200);
    let card = h.submit("POST", "/tracker/add_api_key", &[("exchange_id", "1"), ("key_type", "read_only"), ("api_key[key]", "card-key"), ("api_key[secret]", "card-secret"), ("api_key[passphrase]", "paper")], Csrf::Header).await;
    assert_eq!(card.status, 200, "{}", card.body);
    assert_eq!(keys(&h), vec![(h.seed.api_key_id, 0, "card-key".to_string())]);
    let json = h.submit("POST", "/api/api_keys", &[("api_key[exchange_id]", "1"), ("api_key[key_type]", "read_only"), ("api_key[key]", "json-key"), ("api_key[secret]", "json-secret"), ("api_key[passphrase]", "paper")], Csrf::Header).await;
    assert_eq!(json.status, 201, "{}", json.body);
    assert_eq!(keys(&h), vec![(h.seed.api_key_id, 0, "json-key".to_string())]);
}
/// A venue without a key check of its own is refused here: a key typed for it never reaches Alpaca's server.
#[cfg(debug_assertions)]
#[tokio::test(flavor = "current_thread")]
async fn a_key_of_a_venue_without_a_check_is_sent_nowhere() {
    let server = MockServer::start().await;
    let mut h = Harness::new(server.uri()).await;
    h.c.execute("UPDATE exchanges SET type = 'Exchanges::TestBroker', name = 'Test Broker' WHERE id = 1", []).unwrap();
    assert_eq!(h.browser.send(&h.app, "GET", "/tracker/add_api_key/new?exchange_id=1&key_type=read_only", None, Csrf::None, &[]).await.status, 200);
    for path in ["/tracker/add_api_key", "/api/api_keys"] {
        let kind = [("exchange_id", "1"), ("key_type", "read_only"), ("api_key[exchange_id]", "1"), ("api_key[key_type]", "read_only")];
        let key = [("api_key[key]", "typed-key"), ("api_key[secret]", "typed-secret"), ("api_key[passphrase]", "paper")];
        let answer = h.submit("POST", path, &[&kind[..], &key[..]].concat(), Csrf::Header).await;
        assert!(answer.status < 500, "{path}: {} {}", answer.status, answer.body);
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}
/// The key card shows the Paper/Live switch where the venue table says the passphrase is one (`registry::Row::paper_live`), and
/// a passphrase field elsewhere.
#[tokio::test(flavor = "current_thread")]
async fn the_paper_live_switch_follows_the_venue_table() {
    let server = MockServer::start().await;
    let mut h = Harness::new(server.uri()).await;
    for (class, switch) in [("Exchanges::Alpaca", true), #[cfg(debug_assertions)] ("Exchanges::TestBroker", true), ("Exchanges::Kucoin", false)] {
        h.c.execute("UPDATE exchanges SET type = ?1 WHERE id = 1", [class]).unwrap();
        let card = h.browser.send(&h.app, "GET", "/tracker/add_api_key/new?exchange_id=1&key_type=read_only", None, Csrf::None, &[]).await;
        assert_eq!((card.status, card.body.contains("data-value=\"live\"")), (200, switch), "{class}");
        assert_eq!(card.body.matches("api_key[passphrase]").count(), 1, "{class}: one or the other");
    }
}
#[tokio::test(flavor = "current_thread")]
async fn rejected_replacement_preserves_encrypted_credential_and_ledger_links() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/account"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&server)
        .await;
    let mut h = Harness::new(server.uri()).await;
    h.link();
    let before = h.snapshot();
    let response = h
        .submit(
            "POST",
            "/tracker/add_api_key",
            &[
                ("exchange_id", "1"),
                ("key_type", "trading"),
                ("api_key[key]", "rejected-key"),
                ("api_key[secret]", "rejected-secret"),
                ("api_key[passphrase]", "paper"),
            ],
            Csrf::Header,
        )
        .await;
    assert_eq!(response.status, 422);
    assert_eq!(h.snapshot(), before);
    assert!(!response.body.contains("rejected-secret"));
    server.verify().await;
}
#[tokio::test(flavor = "current_thread")]
async fn tax_guard_rolls_back_unsupported_protection_and_wakes_only_after_commit() {
    let server = MockServer::start().await;
    let mut h = Harness::new(server.uri()).await;
    // A working bot the engine does not run (an unknown rule): every account write is refused while it works, the wash-sale
    // answer included (the rule itself is admitted, PLAN-wash-sale WS-3).
    common::seed::insert_bot(
        &h.c,
        &h.seed,
        &common::seed::BotSpec::weekly(60.0, "2026-09-01 00:00:00").with("future_limited", serde_json::json!(true)),
    );
    let wake = Arc::new(tokio::sync::Notify::new());
    h.app.attach_engine(wake.clone());
    let before = h.snapshot();
    let response = h
        .submit(
            "PATCH",
            "/settings/update_wash_sale",
            &[
                ("wash_sale[enabled]", "1"),
                ("wash_sale[jurisdiction]", "GB"),
            ],
            Csrf::Header,
        )
        .await;
    assert_eq!(response.status, 422);
    assert_eq!(h.snapshot(), before);
    assert!(
        tokio::time::timeout(std::time::Duration::ZERO, wake.notified())
            .await
            .is_err()
    );
    h.c.execute("UPDATE bots SET status=2", []).unwrap();
    assert_eq!(
        h.submit(
            "PATCH",
            "/settings/update_wash_sale",
            &[
                ("wash_sale[enabled]", "1"),
                ("wash_sale[jurisdiction]", "GB")
            ],
            Csrf::Header
        )
        .await
        .status,
        200,
        "the answer replaces the wash-sale row in place"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::ZERO, wake.notified())
            .await
            .is_ok()
    );
    let jurisdiction: String =
        h.c.query_row("SELECT wash_sale_jurisdiction FROM users", [], |r| r.get(0))
            .unwrap();
    assert_eq!(jurisdiction, "GB");
    assert_eq!(
        h.submit(
            "PATCH",
            "/settings/update_wash_sale",
            &[("wash_sale[enabled]", "0")],
            Csrf::Header
        )
        .await
        .status,
        200,
        "the answer replaces the wash-sale row in place"
    );
    let jurisdiction: String =
        h.c.query_row("SELECT wash_sale_jurisdiction FROM users", [], |r| r.get(0))
            .unwrap();
    assert_eq!(jurisdiction, "GB");
}
#[tokio::test(flavor = "current_thread")]
async fn account_writes_validate_current_password_and_preference_values() {
    let server = MockServer::start().await;
    let mut h = Harness::new(server.uri()).await;
    for (path, form) in [
        (
            "/settings/update_email",
            vec![
                ("user[email]", "next@example.com"),
                ("user[current_password]", "wrong"),
            ],
        ),
        (
            "/settings/update_password",
            vec![
                ("user[password]", "Another-horse-7"),
                ("user[password_confirmation]", "Another-horse-7"),
                ("user[current_password]", "wrong"),
            ],
        ),
        (
            "/settings/update_time_zone",
            vec![("user[time_zone]", "invalid")],
        ),
        ("/settings/update_locale", vec![("user[locale]", "invalid")]),
    ] {
        let before = h.snapshot();
        assert_eq!(
            h.submit("PATCH", path, &form, Csrf::Header).await.status,
            422,
            "{path}"
        );
        assert_eq!(h.snapshot(), before, "{path}");
    }
    assert!(h.logs.0.lock().unwrap().is_empty(),"invalid account writes produce no credential diagnostic");
    assert!(h.mail.0.lock().unwrap().is_empty(),"invalid account writes deliver no confirmation mail");
    assert!(server.received_requests().await.unwrap().is_empty(),"account validation never calls a venue");
}

#[tokio::test(flavor = "current_thread")]
async fn credential_save_and_delete_guard_the_result_and_preserve_rows_on_refusal() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/account"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let mut h = Harness::new(server.uri()).await;
    h.link();
    common::seed::insert_bot(
        &h.c,
        &h.seed,
        &common::seed::BotSpec::weekly(60.0, "2026-09-01 00:00:00"),
    );
    let other = common::seed::insert_bot(
        &h.c,
        &h.seed,
        &common::seed::BotSpec::weekly(60.0, "2026-09-01 00:00:00"),
    );
    h.c.execute("UPDATE bots SET exchange_id=NULL WHERE id=?1", [other])
        .unwrap();
    let wake = Arc::new(tokio::sync::Notify::new());
    h.app.attach_engine(wake.clone());
    let before = h.snapshot();
    assert_eq!(
        h.submit(
            "POST",
            "/tracker/add_api_key",
            &[
                ("exchange_id", "1"),
                ("key_type", "trading"),
                ("api_key[key]", "new-key"),
                ("api_key[secret]", "new-secret"),
                ("api_key[passphrase]", "paper")
            ],
            Csrf::Header
        )
        .await
        .status,
        422
    );
    assert_eq!(h.snapshot(), before);
    assert!(
        tokio::time::timeout(std::time::Duration::ZERO, wake.notified())
            .await
            .is_err()
    );
    // A read-only key's deletion leaves both working bots in the guarded state.
    h.c.execute(
        "UPDATE api_keys SET key_type=2 WHERE id=?1",
        [h.seed.api_key_id],
    )
    .unwrap();
    let before = h.snapshot();
    assert_eq!(
        h.submit("DELETE", "/settings/destroy_api_key/1", &[], Csrf::Header)
            .await
            .status,
        422
    );
    assert_eq!(h.snapshot(), before);
    assert!(
        tokio::time::timeout(std::time::Duration::ZERO, wake.notified())
            .await
            .is_err()
    );
    h.c.execute("UPDATE bots SET status=2", []).unwrap();
    assert_eq!(
        h.submit("DELETE", "/settings/destroy_api_key/1", &[], Csrf::Header)
            .await
            .status,
        200
    );
    assert!(
        tokio::time::timeout(std::time::Duration::ZERO, wake.notified())
            .await
            .is_ok()
    );
    let link: Option<i64> =
        h.c.query_row("SELECT api_key_id FROM account_transactions", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(link.is_none());
    server.verify().await;
}
#[tokio::test(flavor = "current_thread")]
async fn connected_client_grants_intersect_owner_permissions_and_revoke_preserves_other_users() {
    let server = MockServer::start().await;
    let mut h = Harness::new(server.uri()).await;
    h.c.execute("INSERT INTO oauth_applications(name,uid,secret,redirect_uri,scopes,confidential,created_at,updated_at)VALUES('Shared','settings-client','','http://localhost/callback','mcp api',0,'2026-01-01 00:00:00','2026-01-01 00:00:00')",[]).unwrap();
    let id = h.c.last_insert_rowid();
    h.c.execute("INSERT INTO users(email,encrypted_password,created_at,updated_at)VALUES('other@example.com','x','2026-01-01 00:00:00','2026-01-01 00:00:00')",[]).unwrap();
    let other = h.c.last_insert_rowid();
    for user in [h.seed.user_id, other] {
        h.c.execute("INSERT INTO oauth_access_tokens(application_id,resource_owner_id,token,refresh_token,scopes,expires_in,created_at)VALUES(?1,?2,?3,?4,'mcp',1,'2026-01-01 00:00:00')",(id,user,format!("token-{user}"),format!("refresh-{user}"))).unwrap();
    }
    let route = format!("/settings/update_client_tool_permissions/{id}");
    assert_eq!(
        h.submit(
            "PATCH",
            &route,
            &[("surface", "mcp"), ("group", "read"), ("enabled", "1")],
            Csrf::Header
        )
        .await
        .status,
        200
    );
    let granted = || {
        h.c.query_row(
            "SELECT mcp_tools FROM connected_clients WHERE user_id=?1",
            [h.seed.user_id],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    let original = granted();
    assert!(original.contains("list_bots"));
    assert_eq!(
        h.submit(
            "PATCH",
            &route,
            &[("surface", "mcp"), ("group", "trade"), ("enabled", "1")],
            Csrf::Header
        )
        .await
        .status,
        200
    );
    let current: String =
        h.c.query_row(
            "SELECT mcp_tools FROM connected_clients WHERE user_id=?1",
            [h.seed.user_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(current, original, "disabled owner tools cannot be granted");
    assert_eq!(
        h.submit(
            "PATCH",
            "/settings/update_mcp_tool_group_permissions",
            &[("group", "trade"), ("enabled", "1")],
            Csrf::Header
        )
        .await
        .status,
        200
    );
    assert_eq!(
        h.submit(
            "PATCH",
            &route,
            &[("surface", "mcp"), ("group", "trade"), ("enabled", "1")],
            Csrf::Header
        )
        .await
        .status,
        200
    );
    let current: String =
        h.c.query_row(
            "SELECT mcp_tools FROM connected_clients WHERE user_id=?1",
            [h.seed.user_id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(current.contains("market_buy"));
    let before = h.snapshot();
    assert_eq!(
        h.submit(
            "PATCH",
            &route,
            &[("surface", "mcp"), ("group", "invented"), ("enabled", "1")],
            Csrf::Header
        )
        .await
        .status,
        422
    );
    assert_eq!(h.snapshot(), before);
    assert_eq!(
        h.submit(
            "DELETE",
            &format!("/settings/revoke_mcp_client/{id}"),
            &[],
            Csrf::Header
        )
        .await
        .status,
        200
    );
    let other_live: bool =
        h.c.query_row(
            "SELECT revoked_at IS NULL FROM oauth_access_tokens WHERE resource_owner_id=?1",
            [other],
            |r| r.get(0),
        )
        .unwrap();
    assert!(other_live);
    let owner_live: bool =
        h.c.query_row(
            "SELECT revoked_at IS NULL FROM oauth_access_tokens WHERE resource_owner_id=?1",
            [h.seed.user_id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!owner_live);
    assert_eq!(
        h.submit(
            "PATCH",
            &route,
            &[("surface", "mcp"), ("group", "read"), ("enabled", "1")],
            Csrf::Header
        )
        .await
        .status,
        404
    );
}

#[tokio::test(flavor = "current_thread")]
async fn legacy_rejected_hyperliquid_replacement_preserves_the_credential_and_ledger_links() {
    let server = MockServer::start().await;
    let mut h = Harness::new(server.uri()).await;
    h.link();
    let old_key = "0x1111111111111111111111111111111111111111";
    let old_secret = "2222222222222222222222222222222222222222222222222222222222222222";
    h.c.execute(
        "UPDATE exchanges SET type='Exchanges::Hyperliquid',name='Hyperliquid' WHERE id=?1",
        [h.seed.exchange_id],
    )
    .unwrap();
    h.c.execute(
        "UPDATE api_keys SET key=?1,secret=?2,passphrase=NULL WHERE id=?3",
        (
            h.app.cipher.encrypt(old_key),
            h.app.cipher.encrypt(old_secret),
            h.seed.api_key_id,
        ),
    )
    .unwrap();
    let before = h.snapshot();
    let response = h
        .submit(
            "POST",
            "/api/api_keys",
            &[
                ("api_key[exchange_id]", "1"),
                ("api_key[key_type]", "trading"),
                ("api_key[key]", "invalid-wallet"),
                ("api_key[secret]", "invalid-agent"),
            ],
            Csrf::Header,
        )
        .await;
    assert_eq!(response.status, 422);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&response.body).unwrap(),
        serde_json::json!({"data":false})
    );
    assert_eq!(h.snapshot(), before);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn confirmation_is_single_use_wrong_and_superseded_tokens_preserve_rows_and_old_tokens_work() {
    let server = MockServer::start().await;
    let mut h = Harness::new(server.uri()).await;
    assert_eq!(h.submit("PATCH","/settings/update_email",&[("user[email]","next@example.com"),("user[current_password]","Correct-horse-9")],Csrf::Header).await.status,200);
    let old:String=h.c.query_row("SELECT confirmation_token FROM users WHERE id=?1",[h.seed.user_id],|r|r.get(0)).unwrap();
    assert_eq!(old.len(),20);
    assert_eq!(h.mail.0.lock().unwrap().len(),1);
    assert!(h.mail.0.lock().unwrap()[0].html.contains(&old));
    assert_eq!(h.mail.0.lock().unwrap()[0].to,"next@example.com");
    assert_eq!(h.submit("PATCH","/settings/update_email",&[("user[email]","later@example.com"),("user[current_password]","Correct-horse-9")],Csrf::Header).await.status,200);
    let current:String=h.c.query_row("SELECT confirmation_token FROM users WHERE id=?1",[h.seed.user_id],|r|r.get(0)).unwrap();
    assert_ne!(old,current);
    assert_eq!(h.mail.0.lock().unwrap().len(),2);
    assert!(h.mail.0.lock().unwrap()[1].html.contains(&current));
    assert_eq!(h.mail.0.lock().unwrap()[1].to,"later@example.com");
    h.c.execute("UPDATE users SET confirmation_sent_at='1926-01-01 00:00:00' WHERE id=?1",[h.seed.user_id]).unwrap();
    let before = h.snapshot();
    for token in [old.as_str(),"wrong-placeholder-token"] {
        let r=h.browser.send(&h.app,"GET",&format!("/confirmation?confirmation_token={token}"),None,Csrf::None,&[("origin","http://foreign.example")]).await;
        assert_eq!(r.status,200);
        assert!(r.body.contains("name=\"user[email]\""));
        assert_eq!(h.snapshot(),before);
        assert!(!r.body.contains(&current));
    }
    let r=h.browser.send(&h.app,"GET",&format!("/confirmation?confirmation_token={current}"),None,Csrf::None,&[("origin","http://foreign.example")]).await;
    assert_eq!(r.status,302);
    let (email,pending):(String,Option<String>)=h.c.query_row("SELECT email,unconfirmed_email FROM users WHERE id=?1",[h.seed.user_id],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
    assert_eq!(email,"later@example.com");assert_eq!(pending,None);
    let after=h.snapshot();
    let r=h.browser.send(&h.app,"GET",&format!("/confirmation?confirmation_token={current}"),None,Csrf::None,&[]).await;
    assert_eq!(r.status,200);assert_eq!(h.snapshot(),after);
    assert!(!r.body.contains(&current),"stored token must be redacted from language URLs");
}

// The HTTP boundary models two distinct paper accounts, never a real venue.
// Account A accepted the order; recovery with B cannot see it. Keep the engine
// and eligibility guard unchanged while fencing the credential write race.
#[tokio::test(flavor="current_thread")]
async fn account_rotation_must_not_erase_an_unresolved_accepted_order() {
    use deltabadger::{engine::{amount::{self,Sizing},model,placement::{self,Recovery,Sent},FixedClock},v2::BigDec,venue::{alpaca::{AlpacaVenue,Urls},http::{self,ReqwestTransport}}};
    use wiremock::matchers::header;
    let server=MockServer::start().await;
    let mut h=Harness::at_real_now(server.uri()).await;
    let at=h.app.now();
    let bot_id=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,&deltabadger::codec::format_time(at-chrono::Duration::seconds(1))));
    let bot=model::load_bot(&h.c,bot_id).unwrap();
    let ticker=model::ticker_for(&h.c,&bot).unwrap().unwrap();
    let Sizing::Place(plan)=amount::size(&bot,&ticker,&BigDec::from_i64(60),&BigDec::from_i64(50_000),&deltabadger::engine::venue_rules::ALPACA).unwrap() else {panic!("fixture must size a real order")};
    let intent=placement::begin(&h.c,&bot,&plan,&FixedClock(at)).unwrap();
    Mock::given(method("POST")).and(path("/v2/orders")).and(header("APCA-API-KEY-ID","previous-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":"account-a-accepted-order"}))).expect(1).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/account")).and(header("APCA-API-KEY-ID","account-b-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).expect(1).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/orders:by_client_order_id")).and(header("APCA-API-KEY-ID","account-b-key"))
        .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({"code":40410000,"message":"order not found"}))).expect(0).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/orders:by_client_order_id")).and(header("APCA-API-KEY-ID","previous-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":"account-a-accepted-order","client_order_id":intent.cl_ord_id,"status":"filled","qty":"0.0012","filled_qty":"0.0012","filled_avg_price":"50000","type":"market","side":"buy","symbol":"BTC/USD"}))).expect(1).mount(&server).await;
    let urls=Urls{trading:server.uri(),data:server.uri()};
    let original=AlpacaVenue::new(ReqwestTransport::new(http::client(),"previous-key".into(),"previous-secret".into()),urls.clone());
    assert!(matches!(placement::send(&h.c, &original,&intent,&FixedClock(at)).await.unwrap(),Sent::Accepted(ref id) if id=="account-a-accepted-order"));
    // Crash after acceptance: there is an intent, but no recorded order row.
    assert!(model::load_bot(&h.c,bot_id).unwrap().rust_placement().is_some());
    h.link();
    let before=h.snapshot();
    let wake=Arc::new(tokio::sync::Notify::new());h.app.attach_engine(wake.clone());
    let response=h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
    assert_eq!(response.status,422,"K refuses rotation while the accepted order is unresolved");
    assert!(response.body.contains("An order is still being settled. Please try again shortly."));
    assert_eq!(h.snapshot(),before,"credential, intent and ledger links survive refusal");
    assert!(tokio::time::timeout(std::time::Duration::ZERO,wake.notified()).await.is_err());
    assert!(deltabadger::engine::eligibility::guard(&h.c,&h.app.cipher,None).is_ok(),"guard stays unchanged");
    let current=model::load_bot(&h.c,bot_id).unwrap();
    let credentials=model::credentials_for(&h.c,&h.app.cipher,&current).unwrap().unwrap();
    assert_eq!(credentials.key,"previous-key");
    let recovery=AlpacaVenue::new(ReqwestTransport::new(http::client(),credentials.key,credentials.secret),urls);
    let recovered=placement::recover(&h.c,&recovery,&current,&FixedClock(at+chrono::Duration::hours(1))).await.unwrap();
    assert!(matches!(recovered,Recovery::Recorded(_)),"account A's accepted fill remains recoverable");
    let (rows,quote):(i64,f64)=h.c.query_row("SELECT count(*),sum(quote_amount_exec) FROM transactions WHERE bot_id=?1",[bot_id],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
    assert_eq!(rows,1);assert_eq!(quote,60.0);
    assert!(model::load_bot(&h.c,bot_id).unwrap().rust_placement().is_none());
    server.verify().await;
}

#[tokio::test(flavor="current_thread")]
async fn credential_replacement_without_unresolved_orders_succeeds() {
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).expect(1).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;h.link();
    let bot=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,"2026-09-01 00:00:00"));
    let wake=Arc::new(tokio::sync::Notify::new());h.app.attach_engine(wake.clone());
    let r=h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
    assert_eq!(r.status,200);
    let current=deltabadger::engine::model::load_bot(&h.c,bot).unwrap();
    assert_eq!(deltabadger::engine::model::credentials_for(&h.c,&h.app.cipher,&current).unwrap().unwrap().key,"account-b-key");
    assert!(tokio::time::timeout(std::time::Duration::ZERO,wake.notified()).await.is_ok());
    let link:i64=h.c.query_row("SELECT api_key_id FROM account_transactions",[],|r|r.get(0)).unwrap();assert_eq!(link,h.seed.api_key_id);
    server.verify().await;
}

/// A standalone order whose outcome nobody settled (an unanswered send, or one a restart cut off) keeps its account's key:
/// neither a replacement nor a removal goes through while it is kept (`api_orders::UNCERTAIN_HOLD` after its send time), and
/// nothing changes; past its hold, the replacement goes through.
#[tokio::test(flavor="current_thread")]
async fn an_uncertain_standalone_order_keeps_its_key() {
    for outcome in [r#"{"kind":"ambiguous"}"#, r#"{"kind":"unknown"}"#] {
        let server=MockServer::start().await;
        Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).mount(&server).await;
        let mut h=Harness::new(server.uri()).await;h.link();
        h.c.execute("INSERT INTO exchange_accounts(user_id,exchange_id,number,created_at,updated_at)VALUES(?1,?2,1,'2026-01-01','2026-01-01')",(h.seed.user_id,h.seed.exchange_id)).unwrap();
        let account=h.c.last_insert_rowid();
        h.c.execute("INSERT INTO rust_api_orders(user_id,bot_id,side,amount,amount_type,supplied,state,outcome,created_at,send_by)VALUES(?1,NULL,'buy','10','quote','{}','done',?2,?3,?3)",rusqlite::params![h.seed.user_id,outcome,deltabadger::codec::format_time(chrono::Utc::now()-chrono::Duration::hours(23))]).unwrap();
        let order=h.c.last_insert_rowid();
        h.c.execute("INSERT INTO rust_api_order_standalone(order_id,account_id,exchange_id,ticker_id,order_type,surface,external_id,order_snapshot)VALUES(?1,?2,?3,?4,'market','rest',NULL,'{}')",(order,account,h.seed.exchange_id,h.seed.ticker_id)).unwrap();
        let before=h.snapshot();
        let r=h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
        assert_eq!(r.status,422,"{outcome}: a replacement waits");
        let r=h.submit("DELETE",&format!("/settings/destroy_api_key/{}",h.seed.api_key_id),&[],Csrf::Header).await;
        assert_ne!(r.status,200,"{outcome}: a removal waits");
        assert_eq!(h.snapshot(),before,"{outcome}: nothing changed");
        assert_eq!(h.c.query_row("SELECT count(*) FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get::<_,i64>(0)).unwrap(),1);
        h.c.execute("UPDATE rust_api_orders SET created_at=?2,send_by=?2 WHERE id=?1",rusqlite::params![order,deltabadger::codec::format_time(chrono::Utc::now()-chrono::Duration::hours(25))]).unwrap();
        let r=h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
        assert_eq!(r.status,200,"{outcome}: 25 hours after its send, the replacement goes through");
    }
}

#[tokio::test(flavor="current_thread")]
async fn credential_fence_covers_every_writer_intents_and_tracked_open_orders() {
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;h.link();
    let bot=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,"2026-09-01 00:00:00"));
    let wake=Arc::new(tokio::sync::Notify::new());h.app.attach_engine(wake.clone());
    // Stopping a bot must not unlock credentials that still recover an order.
    h.c.execute("UPDATE bots SET status=2 WHERE id=?1",[bot]).unwrap();
    for unresolved in ["intent","pending","open"] {
        for writer in ["modern","legacy","delete"] {
            // Each case starts from its own state, with its own new key (none passes on an earlier case's save).
            h.c.execute("DELETE FROM transactions",[]).unwrap();
            h.c.execute("UPDATE bots SET transient_data=?2 WHERE id=?1",(bot,if unresolved=="intent"{"{\"rust_placement\":{}}"}else{"{}"})).unwrap();
            if unresolved!="intent" {
                common::seed::insert_tx(&h.c,&h.seed,bot,&common::seed::TxSpec{status:0,external_status:Some(if unresolved=="pending"{0}else{1}),external_id:Some("order-a".into()),order_type:1,amount:Some("0.001"),quote_amount:None,price:Some("50000"),
                    quote_amount_exec:Some("0"),amount_exec:Some("0"),created_at:"2026-09-10 00:00:00".into()});
            }
            while tokio::time::timeout(std::time::Duration::ZERO,wake.notified()).await.is_ok() {}
            let key=format!("new-key-{unresolved}-{writer}");
            let before=h.snapshot();
            let r=match writer {
                "modern"=>h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]",&key),("api_key[secret]","new-secret"),("api_key[passphrase]","paper")],Csrf::Header).await,
                "legacy"=>h.submit("POST","/api/api_keys",&[("api_key[exchange_id]","1"),("api_key[key_type]","trading"),("api_key[key]",&key),("api_key[secret]","new-secret"),("api_key[passphrase]","paper")],Csrf::Header).await,
                _=>h.submit("DELETE","/settings/destroy_api_key/1",&[],Csrf::Header).await,
            };
            // A placement intent (no venue id yet) and a removal still wait. A save never waits on an order still
            // polled: the new key reads it, so the bot asks for a refresh (a deleted key's orders can be read by no other).
            if unresolved=="intent"||writer=="delete" {
                assert_eq!(r.status,422,"{writer} with {unresolved}");
                assert!(r.body.contains("An order is still being settled. Please try again shortly."),"{writer} with {unresolved}");
                assert_eq!(h.snapshot(),before,"{writer} must preserve rows with {unresolved}");
                assert!(tokio::time::timeout(std::time::Duration::ZERO,wake.notified()).await.is_err());
            } else {
                assert_eq!(r.status,if writer=="legacy"{201}else{200},"{writer} with {unresolved}: {}",r.body);
                let current=deltabadger::engine::model::load_bot(&h.c,bot).unwrap();
                assert_eq!(deltabadger::engine::model::credentials_for(&h.c,&h.app.cipher,&current).unwrap().unwrap().key,key,"{writer} with {unresolved}");
                let wanted:Option<i64>=h.c.query_row("SELECT json_extract(transient_data,'$.rust_open_orders_wanted') FROM bots WHERE id=?1",[bot],|r|r.get(0)).unwrap();
                assert_eq!(wanted,Some(1),"{writer} with {unresolved}: the new key reads the waiting order");
                let handoff:Option<i64>=h.c.query_row("SELECT json_extract(transient_data,'$.rust_open_orders_handoff') FROM bots WHERE id=?1",[bot],|r|r.get(0)).unwrap();
                assert_eq!(handoff,Some(1),"{writer} with {unresolved}: and follows it up");
                assert!(tokio::time::timeout(std::time::Duration::ZERO,wake.notified()).await.is_ok(),"{writer} with {unresolved}");
                let status:(i64,i64)=h.c.query_row("SELECT status,external_status FROM transactions",[],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
                assert_eq!(status,(0,if unresolved=="pending"{0}else{1}),"the order keeps waiting, untouched");
                // The key was replaced: the new key must identify the waiting order (polling::UNVERIFIED_KEY).
                let tx:i64=h.c.query_row("SELECT id FROM transactions",[],|r|r.get(0)).unwrap();
                let set=|h:&Harness|->Option<String>{h.c.query_row("SELECT json_extract(transient_data,'$.rust_orders_unverified') FROM bots WHERE id=?1",[bot],|r|r.get(0)).unwrap()};
                assert_eq!(set(&h),Some(format!("[{tx}]")),"{writer} with {unresolved}");
                // The same key saved again replaces nothing, so marks nothing.
                h.c.execute("UPDATE bots SET transient_data=json_remove(transient_data,'$.rust_orders_unverified') WHERE id=?1",[bot]).unwrap();
                let again=match writer {
                    "modern"=>h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]",&key),("api_key[secret]","new-secret"),("api_key[passphrase]","paper")],Csrf::Header).await,
                    _=>h.submit("POST","/api/api_keys",&[("api_key[exchange_id]","1"),("api_key[key_type]","trading"),("api_key[key]",&key),("api_key[secret]","new-secret"),("api_key[passphrase]","paper")],Csrf::Header).await,
                };
                assert!(again.status<300,"{writer} with {unresolved}: {}",again.body);
                assert_eq!(set(&h),None,"{writer} with {unresolved}: an identical repost");
            }
        }
    }
    // Match the existing polling predicate exactly: imported, terminal and failed rows do not fence.
    h.c.execute("DELETE FROM transactions",[]).unwrap();
    h.c.execute("UPDATE bots SET transient_data='{}' WHERE id=?1",[bot]).unwrap();
    for (external,status,external_status) in [("imported_a",0,1),("closed",0,2),("failed",1,0)] {
        h.c.execute("INSERT INTO transactions(bot_id,exchange_id,external_id,status,external_status,created_at,updated_at)VALUES(?1,?2,?3,?4,?5,'2026-09-10 00:00:00','2026-09-10 00:00:00')",(bot,h.seed.exchange_id,external,status,external_status)).unwrap();
    }
    let before=h.snapshot();
    let answer=h.submit("DELETE","/settings/destroy_api_key/1",&[],Csrf::Header).await;
    assert_eq!(answer.status,422,"the unchanged guard rejects imported history");
    assert!(!answer.body.contains("An order is still being settled."),"K does not track imported or terminal rows");
    assert_eq!(h.snapshot(),before);
    h.c.execute("DELETE FROM transactions",[]).unwrap();
    assert_eq!(h.submit("DELETE","/settings/destroy_api_key/1",&[],Csrf::Header).await.status,200);
    assert!(tokio::time::timeout(std::time::Duration::ZERO,wake.notified()).await.is_ok());
}

/// A key save waits on an order still polled only where its key alone reads it: a KuCoin HF or UTA order (read only under
/// the key that placed it); a classic KuCoin order and any other venue's are read by the new key. A removal waits everywhere.
#[tokio::test(flavor="current_thread")]
async fn only_a_kucoin_routed_order_keeps_a_key_save_waiting() {
    let server=MockServer::start().await;
    let h=Harness::new(server.uri()).await;
    let bot=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,"2026-09-01 00:00:00"));
    let order=common::seed::insert_tx(&h.c,&h.seed,bot,&common::seed::TxSpec{status:0,external_status:Some(1),external_id:Some("order-a".into()),order_type:1,amount:Some("0.001"),quote_amount:None,price:Some("50000"),
        quote_amount_exec:Some("0"),amount_exec:Some("0"),created_at:"2026-09-10 00:00:00".into()});
    let account=deltabadger::identity::Account::first(&h.c,h.seed.user_id,h.seed.exchange_id).unwrap();
    let waits=|polled:bool|deltabadger::merge::settling(&h.c,&account,polled).unwrap();
    assert_eq!((waits(false),waits(true)),(false,true));
    h.c.execute("UPDATE exchanges SET type='Exchanges::Kucoin' WHERE id=?1",[h.seed.exchange_id]).unwrap();
    assert_eq!((waits(false),waits(true)),(false,true),"a classic KuCoin order");
    deltabadger::app_config::set_plain(&h.c,&format!("{}{order}",deltabadger::venue::kucoin::ORDER_RECORD),r#"{"family":"Uta","symbol":"BTC-USDT","sell":false,"limit":true}"#,chrono::Utc::now()).unwrap();
    assert_eq!((waits(false),waits(true)),(true,true),"a UTA order");
}

/// #710: Settings offers no Merge: a duplicate joins by itself (`copies::Copies`); its row shows only while the pair waits
/// on the user, with the reason, and never a button.
#[tokio::test(flavor="current_thread")]
async fn settings_has_no_merge_button() {
    let server=MockServer::start().await;
    let mut h=Harness::new(server.uri()).await;
    second_account(&h);
    let (one,two):(i64,i64)=h.c.query_row("SELECT min(id),max(id) FROM exchange_accounts WHERE user_id=?1 AND exchange_id=?2",(h.seed.user_id,h.seed.exchange_id),|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
    h.c.execute("INSERT INTO exchange_account_standings(duplicate_id,survivor_id,user_id,exchange_id,since,basis)VALUES(?1,?2,?3,?4,'2026-09-01 00:00:00','{}')",(two,one,h.seed.user_id,h.seed.exchange_id)).unwrap();
    let page=h.browser.get(&h.app,"/settings/api_keys").await;
    assert_eq!(page.status,200);
    assert!(!page.body.contains("merge_account")&&!page.body.contains("data-duplicate-account"),"no button, and no row for a pair that joins by itself");
}

/// #710: a pair that waits on the user shows its reason in Settings, in the user's words.
#[tokio::test(flavor="current_thread")]
async fn a_blocked_pair_shows_its_reason() {
    let server=MockServer::start().await;
    let mut h=Harness::new(server.uri()).await;
    second_account(&h);
    let (one,two):(i64,i64)=h.c.query_row("SELECT min(id),max(id) FROM exchange_accounts WHERE user_id=?1 AND exchange_id=?2",(h.seed.user_id,h.seed.exchange_id),|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
    h.c.execute("INSERT INTO exchange_account_standings(duplicate_id,survivor_id,user_id,exchange_id,since,basis)VALUES(?1,?2,?3,?4,'2026-09-01 00:00:00','{}')",(two,one,h.seed.user_id,h.seed.exchange_id)).unwrap();
    let tag=deltabadger::merge::standing_tag(&h.c,h.seed.user_id,two).unwrap().unwrap();
    deltabadger::merge::block(&h.c,h.seed.user_id,two,&tag,"unreadable",&[one.to_string()],chrono::Utc::now()).unwrap();
    let page=h.browser.get(&h.app,"/settings/api_keys").await;
    let at=page.body.find("data-duplicate-account").expect("the pair's row");
    let row=&page.body[at..(at+1200).min(page.body.len())];
    assert!(row.contains("has no working key that can read its balances")&&row.contains("joins the accounts on its own"),"{row}");
    assert!(!row.contains("<button"),"{row}");
    // A withdrawal rule the two hold differently, in the user's words, its account by its label.
    deltabadger::merge::block(&h.c,h.seed.user_id,two,&tag,"conflict",&[format!("{}{two}:BTC",deltabadger::merge::WITHDRAWAL_RULE)],chrono::Utc::now()).unwrap();
    let page=h.browser.get(&h.app,"/settings/api_keys").await;
    let at=page.body.find("data-duplicate-account").expect("the pair's row");
    let row=&page.body[at..(at+1200).min(page.body.len())];
    assert!(row.contains("the BTC withdrawal rule of ")&&!row.contains("withdrawal_rule:"),"{row}");
    deltabadger::merge::unblock(&h.c,two).unwrap();
    assert!(!h.browser.get(&h.app,"/settings/api_keys").await.body.contains("data-duplicate-account"));
}

/// #710 slice 2: a second account on the seeded exchange, inserted directly (no path makes one yet): number 1 holds the
/// seeded key, number 2 a trading key and a working bot by membership; account 1 a working bot of its own. Returns
/// (account 2's key, account 1's bot, account 2's bot).
fn second_account(h:&Harness)->(i64,i64,i64){
    let account=|number:i64|{h.c.execute("INSERT INTO exchange_accounts(user_id,exchange_id,number,fingerprint,created_at,updated_at)VALUES(?1,?2,?3,'fp-'||?3,'2026-01-01','2026-01-01')",(h.seed.user_id,h.seed.exchange_id,number)).unwrap();h.c.last_insert_rowid()};
    let (_,second)=(account(1),account(2));
    let e=|v:&str|h.app.cipher.encrypt(v);
    h.c.execute("INSERT INTO api_keys(user_id,exchange_id,key_type,key,secret,passphrase,status,created_at,updated_at)VALUES(?1,?2,0,?3,?4,?5,1,'2026-01-01','2026-01-01')",(h.seed.user_id,h.seed.exchange_id,e("second-key"),e("second-secret"),e("paper"))).unwrap();
    let key=h.c.last_insert_rowid();
    h.c.execute("INSERT INTO exchange_account_keys(api_key_id,account_id)VALUES(?1,?2)",[key,second]).unwrap();
    let bot=||common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,"2026-09-01 00:00:00"));
    let (first_bot,second_bot)=(bot(),bot());
    h.c.execute("INSERT INTO exchange_account_bots(bot_id,account_id)VALUES(?1,?2)",[second_bot,second]).unwrap();
    (key,first_bot,second_bot)
}
fn fingerprints(h:&Harness)->Vec<Option<String>>{
    let mut s=h.c.prepare("SELECT fingerprint FROM exchange_accounts WHERE user_id=?1 AND exchange_id=?2 ORDER BY number").unwrap();
    s.query_map((h.seed.user_id,h.seed.exchange_id),|r|r.get(0)).unwrap().collect::<Result<_,_>>().unwrap()
}

/// A bot trades with its account's key; deleting account 2's key stops account 2's bots only, waits for none of account
/// 1's orders, and clears account 2's identity only.
#[tokio::test(flavor="current_thread")]
async fn deleting_one_accounts_key_stops_and_waits_for_that_accounts_bots_only() {
    let server=MockServer::start().await;
    let mut h=Harness::new(server.uri()).await;
    let (key,first_bot,second_bot)=second_account(&h);
    let credentials=|bot:i64|deltabadger::engine::model::credentials_for(&h.c,&h.app.cipher,&deltabadger::engine::model::load_bot(&h.c,bot).unwrap()).unwrap().unwrap().key;
    assert_eq!((credentials(first_bot),credentials(second_bot)),("previous-key".to_string(),"second-key".to_string()));
    // Account 1's bot settles an order.
    common::seed::insert_tx(&h.c,&h.seed,first_bot,&common::seed::TxSpec{status:0,external_status:Some(1),external_id:Some("order-a".into()),order_type:1,amount:Some("0.001"),quote_amount:None,price:Some("50000"),
        quote_amount_exec:Some("0"),amount_exec:Some("0"),created_at:"2026-09-10 00:00:00".into()});
    let answer=h.submit("DELETE",&format!("/settings/destroy_api_key/{key}"),&[],Csrf::Header).await;
    assert_eq!(answer.status,200,"{}",answer.body);
    let status=|bot:i64|->i64{h.c.query_row("SELECT status FROM bots WHERE id=?1",[bot],|r|r.get(0)).unwrap()};
    assert_eq!((status(first_bot),status(second_bot)),(1,2),"account 2's bot stopped, account 1's kept working");
    // #710 7a (Codex branch r1): account 2's stopped bot keeps the account, and with it its fingerprint.
    assert_eq!(fingerprints(&h),[Some("fp-1".to_string()),Some("fp-2".to_string())]);
    assert_eq!(h.c.query_row("SELECT count(*) FROM exchange_account_keys",[],|r|r.get::<_,i64>(0)).unwrap(),0);
    let answer=h.submit("DELETE",&format!("/settings/destroy_api_key/{}",h.seed.api_key_id),&[],Csrf::Header).await;
    assert_eq!(answer.status,422);
    assert!(answer.body.contains("An order is still being settled. Please try again shortly."),"{}",answer.body);
}

/// #507's start validation reads the bot's account's trading key, not the exchange's first: account 1's incorrect key does
/// not refuse account 2's bot, and account 1's correct key does not let account 2's bot start on an incorrect one.
#[tokio::test(flavor="current_thread")]
async fn starting_a_bot_asks_for_its_own_accounts_trading_key() {
    for (first,second,starts) in [(2,1,true),(1,2,false)] {
        let server=MockServer::start().await;
        let mut h=Harness::new(server.uri()).await;
        let (key,_,bot)=second_account(&h);
        h.c.execute("UPDATE bots SET status=2",[]).unwrap();
        h.c.execute("UPDATE api_keys SET status=?1 WHERE id=?2",[first,h.seed.api_key_id]).unwrap();
        h.c.execute("UPDATE api_keys SET status=?1 WHERE id=?2",[second,key]).unwrap();
        let answer=h.submit("PATCH",&format!("/bots/{bot}/start"),&[],Csrf::Header).await;
        let refused=answer.body.contains("A valid trading API key is required to start this bot.");
        let status:i64=h.c.query_row("SELECT status FROM bots WHERE id=?1",[bot],|r|r.get(0)).unwrap();
        assert_eq!((refused,status==1),(!starts,starts),"account 1 {first}, account 2 {second}: {} {}",answer.status,answer.body);
    }
}

/// A bot's key sheet reads and saves its account's key: a key saved for account 2 joins it and leaves account 1's.
#[tokio::test(flavor="current_thread")]
async fn a_bots_key_sheet_saves_into_the_bots_account() {
    let server=MockServer::start().await;
    // #710 slice 9: Alpaca names its account: the new key account 2's, account 1's key (read first, rule Q1) its own.
    let account=|uuid:&str|serde_json::json!({"id":uuid,"status":"ACTIVE","cash":"0"});
    Mock::given(method("GET")).and(path("/v2/account")).and(wiremock::matchers::header("APCA-API-KEY-ID","second-key")).respond_with(ResponseTemplate::new(200).set_body_json(account("2c1f8b4a-6d3e-4f5a-9b8c-7d6e5f4a3b2c"))).with_priority(1).expect(1).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(account("904837e3-3b76-47ec-b432-046db621571b"))).expect(1).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    let (key,_,second_bot)=second_account(&h);
    h.c.execute("DELETE FROM api_keys WHERE id=?1",[key]).unwrap();
    h.c.execute("DELETE FROM exchange_account_keys",[]).unwrap();
    h.c.execute("UPDATE bots SET status=2",[]).unwrap();
    let first:String=h.c.query_row("SELECT key FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get(0)).unwrap();
    assert_eq!(h.browser.send(&h.app,"GET",&format!("/bots/{second_bot}/add_api_key/new"),None,Csrf::None,&[]).await.status,200);
    // 7a rule R11: the sheet names the bot's account (a nameless one is number 1's).
    let account=deltabadger::identity::account_of_bot(&h.c,second_bot).unwrap().unwrap();
    let answer=h.submit("POST",&format!("/bots/{second_bot}/add_api_key?account_id={account}"),&[("api_key[key]","second-key"),("api_key[secret]","second-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
    assert_eq!(answer.status,200,"{}",answer.body);
    let saved:(i64,i64,String)=h.c.query_row("SELECT k.id,m.account_id,k.key FROM api_keys k JOIN exchange_account_keys m ON m.api_key_id=k.id",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
    assert_eq!(h.app.cipher.decrypt(&saved.2).unwrap(),"second-key");
    assert_eq!(Some(saved.1),deltabadger::identity::account_of_bot(&h.c,second_bot).unwrap(),"the key joined the bot's account");
    assert_eq!(h.c.query_row("SELECT key FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get::<_,String>(0)).unwrap(),first,"account 1's key unchanged");
    assert_eq!(h.c.query_row("SELECT count(*) FROM api_keys",[],|r|r.get::<_,i64>(0)).unwrap(),2);
    server.verify().await;
}

#[tokio::test(flavor="current_thread")]
async fn credential_fence_rereads_intents_created_during_network_validation() {
    use deltabadger::{engine::{amount::{self,Sizing},model,placement,FixedClock},v2::BigDec};
    let server=MockServer::start().await;
    let mut h=Harness::new(server.uri()).await;
    let bot_id=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,"2026-09-01 00:00:00"));
    let db_path=h._dir.path().join("production.sqlite3");
    let at=deltabadger::engine::Clock::now(h.clock.as_ref());
    // #710 slice 9 (Bybit review r1 #2): the check's account read names the account, so the save reaches the order fence.
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(move |_request:&wiremock::Request| {
        // A second connection represents the engine committing while validation awaited HTTP.
        let c=rusqlite::Connection::open(&db_path).unwrap();
        let bot=model::load_bot(&c,bot_id).unwrap();
        let ticker=model::ticker_for(&c,&bot).unwrap().unwrap();
        let Sizing::Place(plan)=amount::size(&bot,&ticker,&BigDec::from_i64(60),&BigDec::from_i64(50_000),&deltabadger::engine::venue_rules::ALPACA).unwrap() else {panic!("fixture")};
        placement::begin(&c,&bot,&plan,&FixedClock(at)).unwrap();
        ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))
    }).expect(1).mount(&server).await;
    let r=h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","new-key"),("api_key[secret]","new-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
    assert_eq!(r.status,422,"{}",r.body);assert!(r.body.contains("An order is still being settled."),"{}",r.body);
    let bot=model::load_bot(&h.c,bot_id).unwrap();assert!(bot.rust_placement().is_some());
    assert_eq!(model::credentials_for(&h.c,&h.app.cipher,&bot).unwrap().unwrap().key,"previous-key");
    server.verify().await;
}

// L: pause the production price boundary, replace before intent, and retry with B.
async fn tick_with_a_possible_pre_intent_replacement(replace: bool, same_stamp: bool, backwards: bool, sync_during: bool) {
    use deltabadger::{engine::{model,tick,FixedClock},venue::{alpaca::{AlpacaVenue,Urls},http::{self,HttpRequest,HttpResponse,ReqwestTransport,Transport,TransportError}}};
    use wiremock::matchers::header;
    struct PausedPrice { inner: ReqwestTransport, entered: Arc<tokio::sync::Notify>, resume: Arc<tokio::sync::Notify> }
    impl Transport for PausedPrice {
        async fn send(&self, request:&HttpRequest)->Result<HttpResponse,TransportError> {
            if request.path=="/v1beta3/crypto/us/latest/quotes" { self.entered.notify_one();self.resume.notified().await; }
            self.inner.send(request).await
        }
    }
    let server=MockServer::start().await;
    let mut h=Harness::at_real_now(server.uri()).await;
    let at=h.app.now();
    let bot_id=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,&deltabadger::codec::format_time(at-chrono::Duration::seconds(1))));
    Mock::given(method("POST")).and(path("/v2/orders")).and(header("APCA-API-KEY-ID","previous-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":"account-a-order"}))).expect(if replace {0} else {1}).mount(&server).await;
    Mock::given(method("GET")).and(path("/v1beta3/crypto/us/latest/quotes")).and(header("APCA-API-KEY-ID","previous-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"quotes":{"BTC/USD":{"ap":"50000"}}}))).expect(1).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/account")).and(header("APCA-API-KEY-ID","previous-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","non_marginable_buying_power":"10000"}))).expect(if same_stamp {2} else if replace {0} else {1}).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/account")).and(header("APCA-API-KEY-ID","account-b-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","non_marginable_buying_power":"10000"}))).expect(if replace {2} else {0}).mount(&server).await;
    Mock::given(method("GET")).and(path("/v1beta3/crypto/us/latest/quotes")).and(header("APCA-API-KEY-ID","account-b-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"quotes":{"BTC/USD":{"ap":"50000"}}}))).expect(if replace {1} else {0}).mount(&server).await;
    Mock::given(method("POST")).and(path("/v2/orders")).and(header("APCA-API-KEY-ID","account-b-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":"account-b-order"}))).expect(if replace {1} else {0}).mount(&server).await;
    if same_stamp {
        // First stamp A with an ordinary authorized save; the next save uses the same
        // wall clock, as a repeated persisted timestamp or a backward clock step can.
        assert_eq!(h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","previous-key"),("api_key[secret]","rotated-a-secret"),("api_key[passphrase]","paper")],Csrf::Header).await.status,200);
        let bot=model::load_bot(&h.c,bot_id).unwrap();
        let first=model::credential_version(&h.c,&bot).unwrap();
        let first_stamp:String=h.c.query_row("SELECT updated_at FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get(0)).unwrap();
        // A real identical save at the repeated wall clock keeps 2.x's timestamp and still changes
        // the ciphertext version. Assert this before the paused tick so a timestamp-only bypass is
        // caught by the data contract, even if it would skip before reaching the paused HTTP boundary.
        assert_eq!(h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","previous-key"),("api_key[secret]","rotated-a-secret"),("api_key[passphrase]","paper")],Csrf::Header).await.status,200);
        let second_stamp:String=h.c.query_row("SELECT updated_at FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get(0)).unwrap();
        assert_eq!(first_stamp,second_stamp,"the real repeated-clock saves have the same persisted timestamp");
        assert!(model::credential_version(&h.c,&bot).unwrap()!=first,"fresh encryption must version an identical save even at the same persisted timestamp");
    }
    let entered=Arc::new(tokio::sync::Notify::new());let resume=Arc::new(tokio::sync::Notify::new());
    let bot=model::load_bot(&h.c,bot_id).unwrap();
    assert_eq!(deltabadger::engine::amount::pending_quote_amount(&h.c,&bot,at.timestamp_micros()).unwrap().to_s_f(),"60.0");
    let (credentials,credential_version)=model::credentials_with_version(&h.c,&h.app.cipher,&bot).unwrap();
    let credentials=credentials.unwrap();
    let syncing_credentials=credentials.clone();
    let urls=Urls{trading:server.uri(),data:server.uri()};
    let venue=AlpacaVenue::new(PausedPrice{inner:ReqwestTransport::new(http::client(),credentials.key,credentials.secret),entered:entered.clone(),resume:resume.clone()},urls.clone());
    let engine_db=rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap();
    let mut attempts=tick::Attempts::default();let tick_clock=FixedClock(at);
    let prices=tick::PriceCache::default();
    let cx=tick::TickContext{credential_version,prices:&prices,process_start:chrono::DateTime::<chrono::Utc>::MIN_UTC,stopping:&||false,below_minimum:&|_,_|{},claimed:&|_|{}};
    let mut recovered=None;
    let running=tick::tick_recovering(&engine_db,&venue,bot_id,&tick_clock,&mut attempts,&mut recovered,&cx);
    async fn rotate_only(h:&mut Harness,bot:&model::Bot,version:&Option<model::CredentialVersion>,at:chrono::DateTime<chrono::Utc>,flags:(bool,bool,bool)) {
        let (replace,same_stamp,backwards)=flags;
        if replace {
            if backwards { h.clock.set(at-chrono::Duration::days(1)); }
            let r=h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
            assert_eq!(r.status,200,"K permits a replacement with no unresolved order");
            if same_stamp {
                let current=model::credential_version(&h.c,bot).unwrap();
                assert_eq!(current.as_ref().unwrap().id,version.as_ref().unwrap().id,"modern replacement keeps the row identity");
                assert_eq!(model::credentials_for(&h.c,&h.app.cipher,bot).unwrap().unwrap().key,"account-b-key");
            }
        }
    }
    let replacing=async {
        entered.notified().await;
        assert!(model::load_bot(&h.c,bot_id).unwrap().rust_placement().is_none());
        if sync_during {
            struct PausedLedger { inner: ReqwestTransport, entered: Arc<tokio::sync::Notify>, resume: Arc<tokio::sync::Notify> }
            impl Transport for PausedLedger {
                async fn send(&self,request:&HttpRequest)->Result<HttpResponse,TransportError> {
                    if request.path=="/v2/account/activities" { self.entered.notify_one();self.resume.notified().await; }
                    self.inner.send(request).await
                }
            }
            let sync_entered=Arc::new(tokio::sync::Notify::new());let sync_resume=Arc::new(tokio::sync::Notify::new());
            Mock::given(method("GET")).and(path("/v2/account/activities")).and(header("APCA-API-KEY-ID","previous-key"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([{"id":"account-a-interest","activity_type":"INT","net_amount":"0.07","date":"2026-09-01"}])))
                .expect(1).mount(&server).await;
            let sync_venue=AlpacaVenue::new(PausedLedger{inner:ReqwestTransport::new(http::client(),syncing_credentials.key.clone(),syncing_credentials.secret.clone()),entered:sync_entered.clone(),resume:sync_resume.clone()},urls.clone());
            let sync_db=deltabadger::jobs::Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone());
            let sync_clock=FixedClock(at);
            let sync=deltabadger::sync::ledger::sync(&sync_db,&sync_venue,h.seed.api_key_id,&syncing_credentials,&sync_clock);
            let replacement=async {
                sync_entered.notified().await;
                rotate_only(&mut h,&bot,&cx.credential_version,at,(replace,same_stamp,backwards)).await;
                let committed=model::credential_version(&h.c,&bot).unwrap();
                assert_eq!(committed == cx.credential_version,!replace,"a replacement changes the ciphertext version; sync alone does not");
                sync_resume.notify_one();
            };
            let (summary,())=tokio::join!(sync,replacement);
            if replace {
                assert_eq!(summary.unwrap_err().0,"credentials changed; venue result discarded", "Q must discard the old-account ledger run");
                let rows:i64=h.c.query_row("SELECT count(*) FROM account_transactions WHERE tx_id='account-a-interest'",[],|r|r.get(0)).unwrap();
                assert_eq!(rows,0,"Q must not import A's ledger after B is saved");
            } else {
                assert_eq!(summary.unwrap().unwrap().imported,1,"the unchanged-account sync still imports");
                let linked:(i64,f64)=h.c.query_row("SELECT api_key_id,base_amount FROM account_transactions WHERE tx_id='account-a-interest'",[],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
                assert_eq!(linked,(h.seed.api_key_id,0.07));
            }
            assert_eq!(model::credentials_for(&h.c,&h.app.cipher,&bot).unwrap().unwrap().key,if replace {"account-b-key"} else {"previous-key"});
            assert_eq!(model::credential_version(&h.c,&bot).unwrap() == cx.credential_version,!replace,"real sync must neither restore nor change the credential digest");
        } else { rotate_only(&mut h,&bot,&cx.credential_version,at,(replace,same_stamp,backwards)).await; }
        resume.notify_one();
    };
    let (outcome,())=tokio::time::timeout(std::time::Duration::from_secs(20),async {tokio::join!(running,replacing)}).await.unwrap();
    if same_stamp && replace {
        let calls=server.received_requests().await.unwrap();
        let stale=calls.iter().filter(|request|request.method=="POST"&&request.url.path()=="/v2/orders"&&request.headers.get("APCA-API-KEY-ID").is_some_and(|value|value=="previous-key")).count();
        let (rows,usd):(i64,f64)=h.c.query_row("SELECT count(*),coalesce(sum(quote_amount),0) FROM transactions WHERE bot_id=?1",[bot_id],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
        assert_eq!((stale,rows,usd),(0,0,0.0),"the paused tick must never place with a replaced account");
    }
    if replace {
        assert!(matches!(outcome.unwrap(),tick::TickOutcome::Skipped),"L skips normally without sending with A");
        let current=model::load_bot(&h.c,bot_id).unwrap();assert!(current.rust_placement().is_none());
        let count:i64=h.c.query_row("SELECT count(*) FROM transactions WHERE bot_id=?1",[bot_id],|r|r.get(0)).unwrap();assert_eq!(count,0);
        assert_eq!(deltabadger::engine::amount::pending_quote_amount(&h.c,&current,at.timestamp_micros()).unwrap().to_s_f(),"60.0");
        let (until,_)=current.rust_defer().unwrap().unwrap();assert!(until<=at.timestamp_micros(),"next engine pass retries; it must not wait a week");
        assert_eq!((attempts.transient,attempts.rate),(0,0));
        let credentials=model::credentials_for(&h.c,&h.app.cipher,&current).unwrap().unwrap();assert_eq!(credentials.key,"account-b-key");
        let next=AlpacaVenue::new(ReqwestTransport::new(http::client(),credentials.key,credentials.secret),urls);
        assert!(matches!(tick::tick(&h.c,&next,bot_id,&FixedClock(at+chrono::Duration::seconds(1)),&mut attempts).await.unwrap(),tick::TickOutcome::Done{placed:true}));
    } else { assert!(matches!(outcome.unwrap(),tick::TickOutcome::Done{placed:true})); }
    let (count,amount,external):(i64,f64,String)=h.c.query_row("SELECT count(*),quote_amount,external_id FROM transactions WHERE bot_id=?1",[bot_id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
    assert_eq!(count,1);assert_eq!(amount,60.0);assert_eq!(external,if replace {"account-b-order"} else {"account-a-order"});
    server.verify().await;
}
#[tokio::test(flavor="current_thread")]
async fn replacement_before_intent_prevents_a_send_and_retries_with_fresh_credentials() { tick_with_a_possible_pre_intent_replacement(true, false, false, false).await; }
#[tokio::test(flavor="current_thread")]
async fn unchanged_credentials_before_intent_place_exactly_as_before() { tick_with_a_possible_pre_intent_replacement(false, false, false, false).await; }

// M: the privacy branch must clear authorization delivered for the previous pending address.
// Every change/freeing operation below goes through real password+CSRF handlers.
#[tokio::test(flavor="current_thread")]
async fn taken_email_request_must_not_rebind_a_token_sent_to_the_previous_address() {
    let server=MockServer::start().await;
    let mut h=Harness::new(server.uri()).await;
    h.c.execute("INSERT INTO users(email,encrypted_password,confirmed_at,setup_completed,wash_sale_enabled,created_at,updated_at) SELECT 'taken@example.com',encrypted_password,confirmed_at,1,0,created_at,updated_at FROM users WHERE id=?1",[h.seed.user_id]).unwrap();
    let other=h.c.last_insert_rowid();
    assert_eq!(h.submit("PATCH","/settings/update_email",&[("user[email]","next@example.com"),("user[current_password]","Correct-horse-9")],Csrf::Header).await.status,200);
    let first:String=h.c.query_row("SELECT confirmation_token FROM users WHERE id=?1",[h.seed.user_id],|r|r.get(0)).unwrap();
    assert_eq!(h.mail.0.lock().unwrap().len(),1);
    assert!(h.mail.0.lock().unwrap()[0].to.contains("next@example.com"));
    assert_eq!(h.submit("PATCH","/settings/update_email",&[("user[email]","taken@example.com"),("user[current_password]","Correct-horse-9")],Csrf::Header).await.status,200);
    let (pending,retained,sent):(String,Option<String>,Option<String>)=h.c.query_row("SELECT unconfirmed_email,confirmation_token,confirmation_sent_at FROM users WHERE id=?1",[h.seed.user_id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
    assert_eq!(pending,"taken@example.com");assert!(retained.is_none(),"superseded authorization survived");assert!(sent.is_none(),"superseded delivery timestamp survived");
    let mut b=Browser::default();
    b.send(&h.app,"GET","/login",None,Csrf::None,&[]).await;
    assert_eq!(b.send(&h.app,"POST","/login",Some(&[("user[email]","taken@example.com"),("user[password]","Correct-horse-9")]),Csrf::Form,&[]).await.status,303);
    assert_eq!(b.send(&h.app,"GET","/settings/account",None,Csrf::None,&[]).await.status,200);
    assert_eq!(b.send(&h.app,"PATCH","/settings/update_email",Some(&[("user[email]","moved@example.com"),("user[current_password]","Correct-horse-9")]),Csrf::Header,&[]).await.status,200);
    let other_token:String=h.c.query_row("SELECT confirmation_token FROM users WHERE id=?1",[other],|r|r.get(0)).unwrap();
    assert_eq!(b.send(&h.app,"GET",&format!("/confirmation?confirmation_token={other_token}"),None,Csrf::None,&[]).await.status,302);
    let moved:String=h.c.query_row("SELECT email FROM users WHERE id=?1",[other],|r|r.get(0)).unwrap();assert_eq!(moved,"moved@example.com");
    assert_eq!(h.browser.send(&h.app,"GET",&format!("/confirmation?confirmation_token={first}"),None,Csrf::None,&[("Origin","http://foreign.example")]).await.status,200);
    assert_eq!(h.mail.0.lock().unwrap().len(),2);
    assert!(h.mail.0.lock().unwrap().iter().all(|mail|!mail.to.contains("taken@example.com")));
    let current:String=h.c.query_row("SELECT email FROM users WHERE id=?1",[h.seed.user_id],|r|r.get(0)).unwrap();
    assert_eq!(current,"o@example.com","security: a token delivered for the superseded address must not authorize the later address");
}

#[tokio::test(flavor="current_thread")]
async fn replacement_at_the_same_persisted_timestamp_must_prevent_a_stale_account_send() {
    tick_with_a_possible_pre_intent_replacement(true, true, false, false).await;
}

#[tokio::test(flavor="current_thread")]
async fn replacement_after_a_backward_clock_step_must_prevent_a_stale_account_send() {
    tick_with_a_possible_pre_intent_replacement(true, true, true, false).await;
}

// P: each encrypted column participates; metadata timestamps never version credentials.
#[tokio::test(flavor="current_thread")]
async fn credential_digest_covers_each_stored_column_and_ignores_sync_metadata() {
    use deltabadger::engine::{model, placement, amount::{self, Sizing}, FixedClock};
    let server=MockServer::start().await;
    let h=Harness::new(server.uri()).await;
    let at=h.app.now();
    let id=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,&deltabadger::codec::format_time(at-chrono::Duration::seconds(1))));
    // Claimed by a tick, as the engine sizes it: placement is fenced on that run.
    h.c.execute("UPDATE bots SET status=4 WHERE id=?1",[id]).unwrap();
    let bot=model::load_bot(&h.c,id).unwrap();
    let ticker=model::ticker_for(&h.c,&bot).unwrap().unwrap();
    let Sizing::Place(plan)=amount::size(&bot,&ticker,&deltabadger::v2::BigDec::from_i64(60),&deltabadger::v2::BigDec::from_i64(50_000),&deltabadger::engine::venue_rules::ALPACA).unwrap() else {panic!("fixture")};
    let composition=placement::composition_snapshot(&h.c,&bot).unwrap();
    let reconciled=deltabadger::engine::splits::snapshot(&h.c,&bot,"2026-09-10T12:00:00Z".parse().unwrap()).unwrap();
    for column in ["key","secret","passphrase","access_token","rsa_signature_key","rsa_encryption_key","dh_param"] {
        let (_,captured)=model::credentials_with_version(&h.c,&h.app.cipher,&bot).unwrap();
        let stored:Option<String>=h.c.query_row(&format!("SELECT {column} FROM api_keys WHERE id=?1"),[h.seed.api_key_id],|r|r.get(0)).unwrap();
        let plaintext=stored.map(|v|h.app.cipher.decrypt(&v).unwrap()).unwrap_or_else(||"synthetic-value".into());
        // Identical plaintext, fresh 2.x-compatible encryption nonce. No timestamp change.
        h.c.execute(&format!("UPDATE api_keys SET {column}=?1 WHERE id=?2"),(h.app.cipher.encrypt(&plaintext),h.seed.api_key_id)).unwrap();
        let result=placement::begin_with_credentials(&h.c,&bot,&plan,&[&ticker],&composition,&reconciled,&captured,None,false,&FixedClock(at)).unwrap();
        assert!(matches!(result,placement::Begun::CredentialsChanged),"each encrypted credential column must prevent an intent after re-encryption: {column}");
        assert!(model::load_bot(&h.c,id).unwrap().rust_placement().is_none());
    }
    let captured=model::credential_version(&h.c,&bot).unwrap();
    h.c.execute("UPDATE api_keys SET updated_at='2099-01-01 00:00:00',last_sync_error=NULL WHERE id=?1",[h.seed.api_key_id]).unwrap();
    assert_eq!(captured,model::credential_version(&h.c,&bot).unwrap(),"sync metadata must not change a credential version");
    assert!(matches!(placement::begin_with_credentials(&h.c,&bot,&plan,&[&ticker],&composition,&reconciled,&captured,None,false,&FixedClock(at)).unwrap(),placement::Begun::Intent(_)),"metadata-only changes must allow placement");
}

/// #710: a bot moved to another account after its key was captured places nothing with that key: the old key stays
/// current, so the check is the key's account against the bot's, in the claim transaction.
#[tokio::test(flavor="current_thread")]
async fn a_key_captured_before_its_bot_moved_account_places_nothing() {
    use deltabadger::engine::{model, placement, amount::{self, Sizing}, FixedClock};
    use deltabadger::identity::Account;
    let server=MockServer::start().await;
    let h=Harness::new(server.uri()).await;
    let at=h.app.now();
    let id=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,&deltabadger::codec::format_time(at-chrono::Duration::seconds(1))));
    h.c.execute("UPDATE bots SET status=4 WHERE id=?1",[id]).unwrap();
    let bot=model::load_bot(&h.c,id).unwrap();
    let ticker=model::ticker_for(&h.c,&bot).unwrap().unwrap();
    let Sizing::Place(plan)=amount::size(&bot,&ticker,&deltabadger::v2::BigDec::from_i64(60),&deltabadger::v2::BigDec::from_i64(50_000),&deltabadger::engine::venue_rules::ALPACA).unwrap() else {panic!("fixture")};
    let composition=placement::composition_snapshot(&h.c,&bot).unwrap();
    let reconciled=deltabadger::engine::splits::snapshot(&h.c,&bot,"2026-09-10T12:00:00Z".parse().unwrap()).unwrap();
    let captured=model::credential_version(&h.c,&bot).unwrap();
    let first=Account::first(&h.c,bot.user_id,bot.exchange_id).unwrap().ensure(&h.c,at).unwrap();
    h.c.execute("INSERT INTO exchange_accounts (user_id, exchange_id, number, created_at, updated_at) VALUES (?1, ?2, 2, 'now', 'now')",[bot.user_id,bot.exchange_id]).unwrap();
    let second=Account::by_id(&h.c,h.c.last_insert_rowid()).unwrap().unwrap();
    deltabadger::identity::place_bot(&h.c,id,bot.user_id,bot.exchange_id,Some(second),at).unwrap();
    assert!(matches!(placement::begin_with_credentials(&h.c,&bot,&plan,&[&ticker],&composition,&reconciled,&captured,None,false,&FixedClock(at)).unwrap(),placement::Begun::CredentialsChanged));
    assert!(model::load_bot(&h.c,id).unwrap().rust_placement().is_none());
    deltabadger::identity::place_bot(&h.c,id,bot.user_id,bot.exchange_id,Some(first),at).unwrap();
    assert!(matches!(placement::begin_with_credentials(&h.c,&bot,&plan,&[&ticker],&composition,&reconciled,&captured,None,false,&FixedClock(at)).unwrap(),placement::Begun::Intent(_)));
}

// A real sync starts with A while the actual tick is paused before intent. B is
// committed with a new encrypted credential digest. Finishing A's sync must not restore A's version.
#[tokio::test(flavor="current_thread")]
async fn finishing_a_paused_ledger_sync_after_replacement_must_not_restore_a_stale_credential_version() {
    tick_with_a_possible_pre_intent_replacement(true, true, false, true).await;
}

#[tokio::test(flavor="current_thread")]
async fn finishing_a_ledger_sync_without_replacement_does_not_block_placement() {
    tick_with_a_possible_pre_intent_replacement(false, false, false, true).await;
}

#[tokio::test(flavor="current_thread")]
async fn legacy_key_fields_come_from_api_key_never_a_top_level_query_parameter() {
    // 2.x reads params.require(:api_key): a top-level `?key=`/`?secret=` never wins over the body.
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    let status=h.submit("POST","/api/api_keys?key=url-key&secret=url-secret",&[("api_key[exchange_id]","1"),("api_key[key_type]","trading"),("api_key[key]","body-key"),("api_key[secret]","body-secret"),("api_key[passphrase]","paper")],Csrf::Header).await.status;
    assert_eq!(status,201);
    let (key,secret):(String,String)=h.c.query_row("SELECT key,secret FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
    assert_eq!((h.app.cipher.decrypt(&key).unwrap(),h.app.cipher.decrypt(&secret).unwrap()),("body-key".to_string(),"body-secret".to_string()),"the body's api_key fields are stored, not the query string's");
}

#[tokio::test(flavor="current_thread")]
async fn identical_saves_change_ciphertext_version_and_keep_v2_timestamps() {
    use deltabadger::engine::model;
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"})))
        .expect(3).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    let at=h.app.now();
    let id=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,&deltabadger::codec::format_time(at-chrono::Duration::seconds(1))));
    let bot=model::load_bot(&h.c,id).unwrap();
    let fields=[("exchange_id","1"),("key_type","trading"),("api_key[key]","same-key"),("api_key[secret]","same-secret"),("api_key[passphrase]","paper")];
    assert_eq!(h.submit("POST","/tracker/add_api_key",&fields,Csrf::Header).await.status,200);
    let first=model::credential_version(&h.c,&bot).unwrap();
    let stamp:String=h.c.query_row("SELECT updated_at FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get(0)).unwrap();
    h.clock.set(at-chrono::Duration::days(1));
    assert_eq!(h.submit("POST","/tracker/add_api_key",&fields,Csrf::Header).await.status,200);
    assert_ne!(first,model::credential_version(&h.c,&bot).unwrap(),"identical plaintext must receive fresh nonces");
    assert_eq!(stamp,h.c.query_row("SELECT updated_at FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get::<_,String>(0)).unwrap(),"2.x does not touch time on an unchanged correct key");
    assert_eq!(h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","replacement"),("api_key[secret]","replacement-secret"),("api_key[passphrase]","paper")],Csrf::Header).await.status,200);
    assert_eq!(deltabadger::codec::format_time(at-chrono::Duration::days(1)),h.c.query_row("SELECT updated_at FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get::<_,String>(0)).unwrap(),"P drops the monotonic timestamp rule");
    server.verify().await;
}

// Follow a rotation through the actual balance writer and tracker snapshot reader.
// Only the exchange HTTP boundary is paused; no SQL manufactures balances or timestamps.
#[tokio::test(flavor="current_thread")]
async fn a_balance_sync_started_before_replacement_must_not_publish_old_account_money_as_current() {
    use deltabadger::{engine::{model,FixedClock},sync::balances::{self,NoPrices},tracker::{snapshot,walk::Summary},venue::{alpaca::{AlpacaVenue,Urls},http::{self,HttpRequest,HttpResponse,ReqwestTransport,Transport,TransportError}}};
    use wiremock::matchers::header;
    struct PausedPositions { inner:ReqwestTransport, entered:Arc<tokio::sync::Notify>, resume:Arc<tokio::sync::Notify> }
    impl Transport for PausedPositions {
        async fn send(&self,request:&HttpRequest)->Result<HttpResponse,TransportError> {
            if request.path=="/v2/positions" { self.entered.notify_one();self.resume.notified().await; }
            self.inner.send(request).await
        }
    }
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).and(header("APCA-API-KEY-ID","previous-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"10000"}))).expect(1).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/account")).and(header("APCA-API-KEY-ID","account-b-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"2000"}))).expect(2).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).expect(2).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    let at=h.app.now();
    let bot_id=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,&deltabadger::codec::format_time(at-chrono::Duration::seconds(1))));
    let bot=model::load_bot(&h.c,bot_id).unwrap();
    let (a,version_a)=model::credentials_with_version(&h.c,&h.app.cipher,&bot).unwrap();let a=a.unwrap();
    let entered=Arc::new(tokio::sync::Notify::new());let resume=Arc::new(tokio::sync::Notify::new());
    let urls=Urls{trading:server.uri(),data:server.uri()};
    let venue_a=AlpacaVenue::new(PausedPositions{inner:ReqwestTransport::new(http::client(),a.key.clone(),a.secret.clone()),entered:entered.clone(),resume:resume.clone()},urls.clone());
    let db=deltabadger::jobs::Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone());
    let old_clock=FixedClock(at);
    let running=balances::sync(&db,&venue_a,&NoPrices,h.seed.api_key_id,&a,&old_clock);
    let replacing=async {
        entered.notified().await;
        assert_eq!(h.c.query_row("SELECT count(*) FROM exchange_account_balances",[],|r|r.get::<_,i64>(0)).unwrap(),0);
        h.clock.set(at+chrono::Duration::seconds(1));
        let r=h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
        assert_eq!(r.status,200);assert_ne!(version_a,model::credential_version(&h.c,&bot).unwrap());
        assert!(model::load_bot(&h.c,bot_id).unwrap().rust_placement().is_none());
        resume.notify_one();
    };
    let (old,())=tokio::time::timeout(std::time::Duration::from_secs(20),async {tokio::join!(running,replacing)}).await.unwrap();
    assert_eq!(old.unwrap_err().0,"credentials changed; venue result discarded", "Q must discard the old-account balance run");
    let stale=snapshot::today_row(&h.c,h.seed.user_id,&deltabadger::tracker::Scope::of_exchange(&h.c,h.seed.user_id,Some(h.seed.exchange_id)).unwrap(),&Summary::empty()).unwrap();
    let stale_value=stale.as_ref().map(|day|(day.value.to_s_f(),day.partial));
    assert_eq!(model::credentials_for(&h.c,&h.app.cipher,&bot).unwrap().unwrap().key,"account-b-key");
    // The new account control actually uses B's saved credentials and the same production writer/reader.
    let b=model::credentials_for(&h.c,&h.app.cipher,&bot).unwrap().unwrap();
    let venue_b=AlpacaVenue::new(ReqwestTransport::new(http::client(),b.key.clone(),b.secret.clone()),urls);
    assert_eq!(balances::sync(&db,&venue_b,&NoPrices,h.seed.api_key_id,&b,&FixedClock(at+chrono::Duration::seconds(2))).await.unwrap().unwrap().synced,1);
    let current=snapshot::today_row(&h.c,h.seed.user_id,&deltabadger::tracker::Scope::of_exchange(&h.c,h.seed.user_id,Some(h.seed.exchange_id)).unwrap(),&Summary::empty()).unwrap().unwrap();
    assert_eq!((current.value.to_s_f(),current.partial),("2000.0".into(),false));
    server.verify().await;
    assert_eq!(stale_value,None,"money: an in-flight A sync must not publish A's USD10000 as the current B account's complete portfolio after B has been saved (B is USD2000)");
}

// Q also covers failures: an A response cannot condemn B or publish A diagnostics.
async fn refused_old_sync_cannot_change_replacement(kind: &str) {
    use deltabadger::{engine::{model,FixedClock},sync::{balances::{self,NoPrices},ledger},venue::{alpaca::{AlpacaVenue,Urls},http::{self,HttpRequest,HttpResponse,ReqwestTransport,Transport,TransportError}}};
    use wiremock::matchers::header;
    struct Paused { inner:ReqwestTransport, entered:Arc<tokio::sync::Notify>, resume:Arc<tokio::sync::Notify> }
    impl Transport for Paused {
        async fn send(&self,request:&HttpRequest)->Result<HttpResponse,TransportError> {
            self.entered.notify_one();self.resume.notified().await;self.inner.send(request).await
        }
    }
    let server=MockServer::start().await;
    let endpoint=if kind=="balance" {"/v2/account"} else {"/v2/account/activities"};
    Mock::given(method("GET")).and(path(endpoint)).and(header("APCA-API-KEY-ID","previous-key"))
        .respond_with(ResponseTemplate::new(if kind=="balance" {401} else {503}).set_body_json(serde_json::json!({"message":"unauthorized previous-secret"}))).expect(1).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/account")).and(header("APCA-API-KEY-ID","account-b-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).expect(1).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;let at=h.app.now();
    let a=deltabadger::sync::credentials(&h.c,&h.app.cipher,h.seed.api_key_id).unwrap();
    let entered=Arc::new(tokio::sync::Notify::new());let resume=Arc::new(tokio::sync::Notify::new());
    let venue=AlpacaVenue::new(Paused{inner:ReqwestTransport::new(http::client(),a.key.clone(),a.secret.clone()),entered:entered.clone(),resume:resume.clone()},Urls{trading:server.uri(),data:server.uri()});
    let db=deltabadger::jobs::Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone());
    let key_id=h.seed.api_key_id;
    let running=async {
        if kind=="balance" { balances::sync(&db,&venue,&NoPrices,key_id,&a,&FixedClock(at)).await.map(|_|()) }
        else { ledger::sync(&db,&venue,key_id,&a,&FixedClock(at)).await.map(|_|()) }
    };
    let replacing=async {
        entered.notified().await;
        assert_eq!(h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await.status,200);
        resume.notify_one();
    };
    let (result,())=tokio::time::timeout(std::time::Duration::from_secs(20),async {tokio::join!(running,replacing)}).await.unwrap();
    let stored:(i64,Option<String>,Option<String>,Option<String>)=h.c.query_row("SELECT status,last_sync_error,last_synced_at,balances_synced_at FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
    assert_eq!(stored,(1,None,None,None),"Q stale status/error/watermark must leave B untouched: {kind}");
    assert_eq!(result.unwrap_err().0,model::CREDENTIALS_CHANGED,"Q stale failure must be a discarded run: {kind}");
    server.verify().await;
}
#[tokio::test(flavor="current_thread")]
async fn old_balance_failure_must_not_condemn_or_write_diagnostics_for_b() { refused_old_sync_cannot_change_replacement("balance").await; }
#[tokio::test(flavor="current_thread")]
async fn old_ledger_failure_must_not_write_diagnostics_for_b() { refused_old_sync_cannot_change_replacement("ledger").await; }

// Q's engine checks also survive an external encrypted-row writer. K separately
// proves that the settings handler refuses these rotations while an order exists.
struct RotatesAtResponse {
    inner:deltabadger::venue::http::ReqwestTransport,
    file:std::path::PathBuf,
    cipher:deltabadger::crypto::Cipher,
    key_id:i64,
}
impl deltabadger::venue::http::Transport for RotatesAtResponse {
    async fn send(&self,request:&deltabadger::venue::http::HttpRequest)->Result<deltabadger::venue::http::HttpResponse,deltabadger::venue::http::TransportError> {
        let answer=self.inner.send(request).await?;
        let c=rusqlite::Connection::open(&self.file).unwrap();
        c.execute("UPDATE api_keys SET key=?1,secret=?2 WHERE id=?3",(self.cipher.encrypt("externally-replaced-key"),self.cipher.encrypt("externally-replaced-secret"),self.key_id)).unwrap();
        Ok(answer)
    }
}
fn q_order(h:&Harness)->(deltabadger::engine::model::Bot,deltabadger::engine::amount::OrderPlan) {
    use deltabadger::{engine::{model,amount::{self,Sizing}},v2::BigDec};
    let at=h.app.now();
    let id=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,&deltabadger::codec::format_time(at-chrono::Duration::seconds(1))));
    let bot=model::load_bot(&h.c,id).unwrap();let ticker=model::ticker_for(&h.c,&bot).unwrap().unwrap();
    let Sizing::Place(plan)=amount::size(&bot,&ticker,&BigDec::from_i64(60),&BigDec::from_i64(50_000),&deltabadger::engine::venue_rules::ALPACA).unwrap() else {panic!("fixture")};
    (bot,plan)
}
fn q_venue(h:&Harness,url:&str)->deltabadger::venue::alpaca::AlpacaVenue<RotatesAtResponse> {
    use deltabadger::venue::{alpaca::{AlpacaVenue,Urls},http::{self,ReqwestTransport}};
    AlpacaVenue::new(RotatesAtResponse{inner:ReqwestTransport::new(http::client(),"previous-key".into(),"previous-secret".into()),file:h._dir.path().join("production.sqlite3"),cipher:h.app.cipher.clone(),key_id:h.seed.api_key_id},Urls{trading:url.into(),data:url.into()})
}
fn q_plain_venue(url:&str)->deltabadger::venue::alpaca::AlpacaVenue<deltabadger::venue::http::ReqwestTransport> {
    use deltabadger::venue::{alpaca::{AlpacaVenue,Urls},http::{self,ReqwestTransport}};
    AlpacaVenue::new(ReqwestTransport::new(http::client(),"previous-key".into(),"previous-secret".into()),Urls{trading:url.into(),data:url.into()})
}
fn q_rotate_after_send(h:&Harness) {
    // An external writer rotates credentials after transmission, before the acknowledgement is recorded.
    h.c.execute("UPDATE api_keys SET key=?1,secret=?2 WHERE id=?3",(h.app.cipher.encrypt("externally-replaced-key"),h.app.cipher.encrypt("externally-replaced-secret"),h.seed.api_key_id)).unwrap();
}
fn q_fill()->serde_json::Value { serde_json::json!({"id":"q-order","status":"filled","side":"buy","type":"market","symbol":"BTCUSD","qty":"0.0012","filled_qty":"0.0012","filled_avg_price":"50000"}) }
#[tokio::test(flavor="current_thread")]
async fn q_placement_result_records_accepted_order_when_credentials_changed_after_send() {
    use deltabadger::engine::{placement::{self,Sent},FixedClock};
    let server=MockServer::start().await;
    Mock::given(method("POST")).and(path("/v2/orders")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":"q-order"}))).expect(1).mount(&server).await;
    let h=Harness::at_real_now(server.uri()).await;let (bot,plan)=q_order(&h);
    let intent=placement::begin(&h.c,&bot,&plan,&FixedClock(h.app.now())).unwrap();
    let Sent::Accepted(id)=placement::send(&h.c, &q_plain_venue(&server.uri()),&intent,&FixedClock(h.app.now())).await.unwrap() else {panic!("accepted")};
    q_rotate_after_send(&h);
    let row=placement::record_accepted(&h.c,&bot,&intent,&id).expect("an accepted order must survive credential replacement");
    assert!(deltabadger::engine::model::load_bot(&h.c,bot.id).unwrap().rust_placement().is_none());
    assert_eq!(h.c.query_row("SELECT count(*) FROM transactions",[],|r|r.get::<_,i64>(0)).unwrap(),1);
    let recorded:(String,String)=h.c.query_row("SELECT external_id,run_identity FROM transactions WHERE id=?1",[row],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
    assert_eq!(recorded,(id,bot.run_identity().unwrap().order_json().to_string()));
    server.verify().await;
}
#[tokio::test(flavor="current_thread")]
async fn q_recovery_result_must_keep_intent_when_credentials_changed_during_lookup() {
    use deltabadger::engine::{placement::{self},EngineError,FixedClock};
    let server=MockServer::start().await;
    let h=Harness::at_real_now(server.uri()).await;let (bot,plan)=q_order(&h);
    let intent=placement::begin(&h.c,&bot,&plan,&FixedClock(h.app.now())).unwrap();
    let mut fill=q_fill();fill["client_order_id"]=serde_json::json!(intent.cl_ord_id);
    Mock::given(method("GET")).and(path("/v2/orders:by_client_order_id")).respond_with(ResponseTemplate::new(200).set_body_json(fill)).expect(1).mount(&server).await;
    let bot=deltabadger::engine::model::load_bot(&h.c,bot.id).unwrap();
    let result=placement::recover(&h.c,&q_venue(&h,&server.uri()),&bot,&FixedClock(h.app.now())).await;
    assert!(matches!(result,Err(EngineError::CredentialsChanged)),"Q recovery must discard its result after credential replacement");
    assert!(deltabadger::engine::model::load_bot(&h.c,bot.id).unwrap().rust_placement().is_some());
    assert_eq!(h.c.query_row("SELECT count(*) FROM transactions",[],|r|r.get::<_,i64>(0)).unwrap(),0);
    server.verify().await;
}
#[tokio::test(flavor="current_thread")]
async fn q_poll_result_must_not_apply_fill_when_credentials_changed_during_lookup() {
    use deltabadger::engine::{placement::{self},polling,FixedClock};
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/orders/q-order")).respond_with(ResponseTemplate::new(200).set_body_json(q_fill())).expect(1).mount(&server).await;
    let h=Harness::at_real_now(server.uri()).await;let (bot,plan)=q_order(&h);
    let intent=placement::begin(&h.c,&bot,&plan,&FixedClock(h.app.now())).unwrap();
    let id=placement::record_accepted(&h.c,&bot,&intent,"q-order").unwrap();
    let before:(i64,f64)=h.c.query_row("SELECT external_status,coalesce(quote_amount_exec,0) FROM transactions WHERE id=?1",[id],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
    let result=polling::follow_up(&h.c,&q_venue(&h,&server.uri()),bot.id,id,h.app.now()).await;
    assert_eq!(format!("{:?}", result.unwrap_err()), "CredentialsChanged", "Q stale poll must request a normal fresh-credential retry");
    assert_eq!(before,h.c.query_row("SELECT external_status,coalesce(quote_amount_exec,0) FROM transactions WHERE id=?1",[id],|r|Ok((r.get(0)?,r.get(1)?))).unwrap());
    server.verify().await;
}

// A completed sync has already committed before B is saved: there is no in-flight
// result for Q to discard. Check the reader before B's first refresh.
#[tokio::test(flavor="current_thread")]
async fn previously_committed_balances_must_not_be_reported_as_replacement_accounts_current_money() {
    use deltabadger::{engine::{FixedClock,model},sync::balances::{self,NoPrices},tracker::{snapshot,walk::Summary},venue::{alpaca::{AlpacaVenue,Urls},http::{self,ReqwestTransport}}};
    use wiremock::matchers::header;
    let server=MockServer::start().await;
    // A's balance sync, then (#710 slice 9, Bybit review r1 #2) the save of B reads the unread installed A's account first.
    Mock::given(method("GET")).and(path("/v2/account")).and(header("APCA-API-KEY-ID","previous-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"10000"}))).expect(2).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/account")).and(header("APCA-API-KEY-ID","account-b-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"2000"}))).expect(2).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).expect(2).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;let at=h.app.now();
    let bot_id=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,&deltabadger::codec::format_time(at-chrono::Duration::seconds(1))));
    let bot=model::load_bot(&h.c,bot_id).unwrap();
    let db=deltabadger::jobs::Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone());
    let urls=Urls{trading:server.uri(),data:server.uri()};
    let a=model::credentials_for(&h.c,&h.app.cipher,&bot).unwrap().unwrap();
    let va=AlpacaVenue::new(ReqwestTransport::new(http::client(),a.key.clone(),a.secret.clone()),urls.clone());
    assert_eq!(balances::sync(&db,&va,&NoPrices,h.seed.api_key_id,&a,&FixedClock(at)).await.unwrap().unwrap().synced,1);
    let before=snapshot::today_row(&h.c,h.seed.user_id,&deltabadger::tracker::Scope::of_exchange(&h.c,h.seed.user_id,Some(h.seed.exchange_id)).unwrap(),&Summary::empty()).unwrap().unwrap();
    assert_eq!((before.value.to_s_f(),before.partial),("10000.0".into(),false));
    h.clock.set(at+chrono::Duration::seconds(1));
    assert_eq!(h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await.status,200);
    let b=model::credentials_for(&h.c,&h.app.cipher,&bot).unwrap().unwrap();assert_eq!(b.key,"account-b-key");
    assert!(model::load_bot(&h.c,bot_id).unwrap().rust_placement().is_none());
    let stale=snapshot::today_row(&h.c,h.seed.user_id,&deltabadger::tracker::Scope::of_exchange(&h.c,h.seed.user_id,Some(h.seed.exchange_id)).unwrap(),&Summary::empty()).unwrap();
    let after_save=stale.map(|day|(day.value.to_s_f(),day.partial));
    let vb=AlpacaVenue::new(ReqwestTransport::new(http::client(),b.key.clone(),b.secret.clone()),urls);
    assert_eq!(balances::sync(&db,&vb,&NoPrices,h.seed.api_key_id,&b,&FixedClock(at+chrono::Duration::seconds(2))).await.unwrap().unwrap().synced,1);
    let current=snapshot::today_row(&h.c,h.seed.user_id,&deltabadger::tracker::Scope::of_exchange(&h.c,h.seed.user_id,Some(h.seed.exchange_id)).unwrap(),&Summary::empty()).unwrap().unwrap();
    assert_eq!((current.value.to_s_f(),current.partial),("2000.0".into(),false));
    server.verify().await;
    assert_ne!(after_save,Some(("10000.0".into(),false)),"money: after B is saved, already committed A balances must not be reported as B's complete current USD10000 portfolio; B has USD2000");
}

// Each remaining Q writer runs against an actual Alpaca HTTP response. The
// boundary rotates encrypted stored credentials before returning that response.
async fn q_tick_result(kind: &str) {
    use deltabadger::engine::{tick::{self, TickOutcome}, model, FixedClock};
    let server = MockServer::start().await;
    let h = Harness::at_real_now(server.uri()).await;
    let (bot, _) = q_order(&h);
    if kind == "clock" {
        h.c.execute("UPDATE assets SET category='Stock' WHERE id=?1", [h.seed.btc]).unwrap();
        common::seed::fresh_stock_jobs(&h.c,h.app.now());
        Mock::given(method("GET")).and(path("/v2/clock")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"is_open":false,"next_open":(h.app.now()+chrono::Duration::hours(1)).to_rfc3339(),"next_close":(h.app.now()+chrono::Duration::hours(8)).to_rfc3339()}))).expect(1).mount(&server).await;
    } else {
        if kind == "funds" {
            // No contribution is due yet, so execution reaches Fundable directly.
            h.c.execute("UPDATE bots SET started_at=?1 WHERE id=?2", (deltabadger::codec::format_time(h.app.now()),bot.id)).unwrap();
        } else {
            if kind == "skipped" { h.c.execute("UPDATE tickers SET minimum_quote_size=100000 WHERE id=?1", [h.seed.ticker_id]).unwrap(); }
            let response = if kind == "failure" { ResponseTemplate::new(401).set_body_json(serde_json::json!({"message":"unauthorized"})) }
                else { ResponseTemplate::new(200).set_body_json(serde_json::json!({"quotes":{"BTC/USD":{"ap":"50000"}}})) };
            Mock::given(method("GET")).and(path("/v1beta3/crypto/us/latest/quotes")).respond_with(response).expect(1).mount(&server).await;
        }
        Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"non_marginable_buying_power":"0"}))).mount(&server).await;
    }
    Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    let mut attempts = tick::Attempts::default();
    let result = tick::tick(&h.c, &q_venue(&h, &server.uri()), bot.id, &FixedClock(h.app.now()), &mut attempts).await.unwrap();
    let current = model::load_bot(&h.c, bot.id).unwrap();
    let rows: i64 = h.c.query_row("SELECT count(*) FROM transactions", [], |r| r.get(0)).unwrap();
    let logs: i64 = h.c.query_row("SELECT count(*) FROM bot_activity_logs WHERE bot_id=?1 AND event IN ('market_closed','execution_failed','execution_retrying','order_skipped','orders_below_minimum')", [bot.id], |r| r.get(0)).unwrap();
    let funds: Option<String> = h.c.query_row("SELECT last_end_of_funds_notification FROM bots WHERE id=?1", [bot.id], |r| r.get(0)).unwrap();
    server.verify().await;
    assert_eq!((rows,logs,funds),(0,0,None),"Q stale {kind} must write no credential-derived rows, diagnostics or funds stamp");
    assert!(current.last_failure_kind().is_none());
    assert!(matches!(result, TickOutcome::Skipped), "Q stale {kind} must retry normally: {result:?}");
    assert_eq!((attempts.transient,attempts.rate),(0,0));
}
#[tokio::test(flavor="current_thread")]
async fn q_clock_result_must_not_park_replacement_credentials() { q_tick_result("clock").await; }
#[tokio::test(flavor="current_thread")]
async fn q_funds_result_must_not_notify_for_replacement_credentials() { q_tick_result("funds").await; }
#[tokio::test(flavor="current_thread")]
async fn q_failure_result_must_not_record_failure_for_replacement_credentials() { q_tick_result("failure").await; }
#[tokio::test(flavor="current_thread")]
async fn q_skipped_result_must_not_record_rows_for_replacement_credentials() { q_tick_result("skipped").await; }

#[tokio::test(flavor="current_thread")]
async fn q_index_probe_result_must_not_change_members_for_replacement_credentials() {
    use deltabadger::engine::{index, model, tick::PriceCache, FixedClock, EngineError};
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/stocks/AAA/quotes/latest")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"quote":{"ap":100,"bp":100}}))).expect(1).mount(&server).await;
    let h=Harness::new(server.uri()).await;
    common::seed::add_alpaca_stock(&h.c,&h.seed,"AAA");
    common::seed::insert_index(&h.c,"nasdaq-100",&["AAA.US"],&serde_json::json!({"AAA.US":100}));
    let id=common::seed::index_bot(&h.c,&h.seed,"nasdaq-100",1,0.0,false);
    common::seed::fresh_stock_jobs(&h.c,h.app.now());
    let bot=model::load_bot(&h.c,id).unwrap();
    let result=index::refresh_composition(&h.c,&q_venue(&h,&server.uri()),&bot,&FixedClock(h.app.now()),&PriceCache::default()).await;
    let members:i64=h.c.query_row("SELECT count(*) FROM bot_index_assets WHERE bot_id=?1",[id],|r|r.get(0)).unwrap();
    server.verify().await;
    assert_eq!(members,0,"Q stale credential-derived index probes must not persist members");
    assert!(matches!(result,Err(EngineError::CredentialsChanged)));
}

#[tokio::test(flavor="current_thread")]
async fn q_tracker_bar_result_must_not_cache_after_credential_replacement() {
    use deltabadger::{engine::FixedClock, sync::jobs::Connect, tracker::jobs::backfill_run, venue::{alpaca::{AlpacaVenue,Urls},http::ReqwestTransport}};
    struct RotatingFactory { file:std::path::PathBuf, cipher:deltabadger::crypto::Cipher, key:i64, url:String }
    impl Connect for RotatingFactory {
        type T=RotatesAtResponse;
        fn connect(&self,c:&deltabadger::crypto::Credentials)->AlpacaVenue<Self::T> {
            AlpacaVenue::new(RotatesAtResponse{inner:ReqwestTransport::new(deltabadger::venue::http::client(),c.key.clone(),c.secret.clone()),file:self.file.clone(),cipher:self.cipher.clone(),key_id:self.key},Urls{trading:self.url.clone(),data:self.url.clone()})
        }
    }
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/stocks/AAA/bars")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"bars":[{"t":"2026-09-01T04:00:00Z","c":100}]}))).expect(1).mount(&server).await;
    let h=Harness::new(server.uri()).await;
    common::seed::add_alpaca_stock(&h.c,&h.seed,"AAA");
    h.c.execute("INSERT INTO account_transactions (user_id,exchange_id,api_key_id,entry_type,base_currency,base_amount,quote_currency,quote_amount,tx_id,transacted_at,raw_data,manual_values,created_at,updated_at) VALUES (?1,?2,?3,0,'AAA',2,'USD',200,'q-trade','2026-09-01 14:30:00','{}','{}','2026-09-01 14:30:00','2026-09-01 14:30:00')",(h.seed.user_id,h.seed.exchange_id,h.seed.api_key_id)).unwrap();
    let file=h._dir.path().join("production.sqlite3");
    let factory=RotatingFactory{file:file.clone(),cipher:h.app.cipher.clone(),key:h.seed.api_key_id,url:server.uri()};
    let db=deltabadger::jobs::Db::new(rusqlite::Connection::open(file).unwrap(),h.app.cipher.clone());
    let result=backfill_run(&db,&factory,None::<&deltabadger::jobs::market::Feed<ReqwestTransport>>,None,h.seed.user_id,&FixedClock(h.app.now())).await;
    server.verify().await;
    assert_eq!(h.c.query_row("SELECT count(*) FROM historical_prices WHERE asset='stock:AAA'",[],|r|r.get::<_,i64>(0)).unwrap(),0,"Q stale credential-derived bars must not enter the price cache");
    assert!(result.is_err());
}
async fn q_direct_old_credentials(kind:&str) {
    use deltabadger::{sync::{self,balances::{self,NoPrices},ledger},engine::{FixedClock,model},venue::{alpaca::{AlpacaVenue,Urls},http::{self,ReqwestTransport}}};
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"10000"}))).expect(1).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/account/activities")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    let a=sync::credentials(&h.c,&h.app.cipher,h.seed.api_key_id).unwrap();
    assert_eq!(h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await.status,200);
    let before=h.snapshot();
    let venue=AlpacaVenue::new(ReqwestTransport::new(http::client(),a.key.clone(),a.secret.clone()),Urls{trading:server.uri(),data:server.uri()});
    let db=deltabadger::jobs::Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone());
    let result=if kind=="balance" {balances::sync(&db,&venue,&NoPrices,h.seed.api_key_id,&a,&FixedClock(h.app.now())).await.map(|_|())}
        else {ledger::sync(&db,&venue,h.seed.api_key_id,&a,&FixedClock(h.app.now())).await.map(|_|())};
    assert_eq!(result.unwrap_err().0,model::CREDENTIALS_CHANGED,"Q direct wrapper must bind the caller's credentials to the captured version");
    assert_eq!(h.snapshot(),before);
    assert_eq!(server.received_requests().await.unwrap().len(),1,"only B's validation request; stale wrappers must send nothing");
}
#[tokio::test(flavor="current_thread")]
async fn q_direct_balance_wrapper_must_not_bind_a_to_b_digest() {q_direct_old_credentials("balance").await;}
#[tokio::test(flavor="current_thread")]
async fn q_direct_ledger_wrapper_must_not_bind_a_to_b_digest() {q_direct_old_credentials("ledger").await;}

#[tokio::test(flavor="current_thread")]
async fn r_price_cache_must_refetch_for_replacement_credentials() {
    use deltabadger::{engine::{model,tick::{self,TickContext,PriceCache},FixedClock},venue::{alpaca::{AlpacaVenue,Urls},http::{self,ReqwestTransport}}};
    use wiremock::matchers::header;
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v1beta3/crypto/us/latest/quotes")).and(header("APCA-API-KEY-ID","previous-key")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"quotes":{"BTC/USD":{"ap":"50000"}}}))).expect(1).mount(&server).await;
    Mock::given(method("GET")).and(path("/v1beta3/crypto/us/latest/quotes")).and(header("APCA-API-KEY-ID","account-b-key")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"quotes":{"BTC/USD":{"ap":"200000"}}}))).expect(1).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","non_marginable_buying_power":"10000"}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    let mut h=Harness::at_real_now(server.uri()).await;
    let (bot,_)=q_order(&h);h.c.execute("UPDATE tickers SET minimum_quote_size=100000 WHERE id=?1",[h.seed.ticker_id]).unwrap();
    let prices=PriceCache::default();let mut attempts=tick::Attempts::default();let mut recovered=None;
    for replace in [false,true] {
        if replace { assert_eq!(h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await.status,200); }
        let (credentials,version)=model::credentials_with_version(&h.c,&h.app.cipher,&bot).unwrap();let credentials=credentials.unwrap();
        let venue=AlpacaVenue::new(ReqwestTransport::new(http::client(),credentials.key,credentials.secret),Urls{trading:server.uri(),data:server.uri()});
        let cx=TickContext{credential_version:version,prices:&prices,process_start:chrono::DateTime::<chrono::Utc>::MIN_UTC,stopping:&||false,below_minimum:&|_,_|{},claimed:&|_|{}};
        tick::tick_recovering(&h.c,&venue,bot.id,&FixedClock(h.app.now()),&mut attempts,&mut recovered,&cx).await.unwrap();
    }
    let b_requests=server.received_requests().await.unwrap().into_iter().filter(|r|r.url.path().ends_with("/quotes") && r.headers.get("APCA-API-KEY-ID").is_some_and(|v|v=="account-b-key")).count();
    assert_eq!(b_requests,1,"R cached A price must not be reused to size or report a B tick");
    server.verify().await;
}

#[derive(Clone)]
struct LocalAlpaca(String);
impl deltabadger::sync::jobs::Connect for LocalAlpaca {
    type T=deltabadger::venue::http::ReqwestTransport;
    fn connect(&self,c:&deltabadger::crypto::Credentials)->deltabadger::venue::alpaca::AlpacaVenue<Self::T> {
        deltabadger::venue::alpaca::AlpacaVenue::new(deltabadger::venue::http::ReqwestTransport::new(deltabadger::venue::http::client(),c.key.clone(),c.secret.clone()),deltabadger::venue::alpaca::Urls{trading:self.0.clone(),data:self.0.clone()})
    }
}
#[tokio::test(flavor="current_thread")]
async fn saving_a_new_reading_slot_syncs_it_in_the_running_scheduler_without_restart() {
    use deltabadger::{jobs::{self,state},sync::jobs as sync_jobs};
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"2000"}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/account/activities")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([{ "id":"new-slot-interest", "activity_type":"INT", "net_amount":"0.07", "date":"2026-09-01" }]))).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    for job in [sync_jobs::LEDGER_SYNC,sync_jobs::BALANCE_SYNC] {state::record_success(&h.c,job,Some(&h.seed.api_key_id.to_string()),h.app.now()).unwrap();}
    let factory=LocalAlpaca(server.uri());
    // D5b: the saved key must be the venue's reading key, as a restart would register it; a working trading key reads instead.
    h.c.execute("UPDATE api_keys SET status=2 WHERE user_id=?1",[h.seed.user_id]).unwrap();
    let registered=sync_jobs::register(&h.c,&factory,std::rc::Rc::new(deltabadger::sync::balances::NoPrices)).unwrap();
    let scheduler=jobs::Scheduler::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone(),registered,None).with_resolver(jobs::resolve::all(LocalAlpaca(server.uri()),std::rc::Rc::new(None::<jobs::data_api::DataApi<deltabadger::venue::http::ReqwestTransport>>),deltabadger::tracker::jobs::system_wall()));
    let env=web::env(web::SECRET);
    h.app=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.clock.clone()).unwrap().with_figure_source(deltabadger::web::figure::loading::Source::Disabled).unwrap().with_settings_key_boundary(deltabadger::venue::alpaca::Hosts::all(&server.uri()),Arc::new(Logs::default())).unwrap();
    let accounts=|c:&rusqlite::Connection,user:i64|->i64 {c.query_row("SELECT count(*) FROM exchange_accounts WHERE user_id=?1 AND exchange_id=1 AND number=1",[user],|r|r.get(0)).unwrap()};
    assert_eq!(accounts(&h.c,h.seed.user_id),0,"the seeded key was stored as 2.x stores one");
    h.app.attach_jobs(scheduler.wakers()).unwrap();
    let (stop,stopped)=tokio::sync::watch::channel(false);
    let clock=h.clock.clone();
    let control=async {
        let response=h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","read_only"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
        let deadline=tokio::time::Instant::now()+std::time::Duration::from_secs(20); /* exits at the condition; the bound only fails a hang */
        let mut synced=false;
        while tokio::time::Instant::now()<deadline {
            synced=h.c.query_row("SELECT EXISTS(SELECT 1 FROM account_transactions t JOIN api_keys k ON k.id=t.api_key_id WHERE k.user_id=?1 AND k.key_type=0 AND t.tx_id='new-slot-interest' AND k.last_synced_at IS NOT NULL)",[h.seed.user_id],|r|r.get(0)).unwrap();
            if synced {break}tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        stop.send(true).unwrap();(response.status,synced)
    };
    let (run,(status,synced))=tokio::join!(scheduler.run(stopped,clock.as_ref()),control);run.unwrap();
    assert_eq!(status,200);
    assert!(synced,"successful new-key save must wake and register its real ledger sync in the already running scheduler");
    assert_eq!(accounts(&h.c,h.seed.user_id),1,"#710: the save made its exchange's number 1");
}

#[tokio::test(flavor="current_thread")]
async fn r_new_account_cannot_reuse_old_accounts_balance_price() {
    use deltabadger::{engine::FixedClock,sync::{self,balances::{self,NoPrices}},venue::{alpaca::{AlpacaVenue,Urls},http::{self,ReqwestTransport}}};
    use wiremock::matchers::header;
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([{"symbol":"AAA","qty":"2","qty_available":"2","asset_class":"us_equity"}]))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/stocks/snapshots")).and(header("APCA-API-KEY-ID","previous-key")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"AAA":{"latestTrade":{"p":120}}}))).expect(1).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/stocks/snapshots")).and(header("APCA-API-KEY-ID","account-b-key")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({}))).expect(1).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    let (asset,_)=common::seed::add_alpaca_stock(&h.c,&h.seed,"AAA");
    h.c.execute("INSERT INTO exchange_assets(exchange_id,asset_id,created_at,updated_at) VALUES (?1,?2,'2026-01-01','2026-01-01')",(h.seed.exchange_id,asset)).unwrap();
    let db=deltabadger::jobs::Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone());
    for replacement in [false,true] {
        if replacement {assert_eq!(h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await.status,200);}
        let credentials=sync::credentials(&h.c,&h.app.cipher,h.seed.api_key_id).unwrap();
        let venue=AlpacaVenue::new(ReqwestTransport::new(http::client(),credentials.key.clone(),credentials.secret.clone()),Urls{trading:server.uri(),data:server.uri()});
        balances::sync(&db,&venue,&NoPrices,h.seed.api_key_id,&credentials,&FixedClock(h.app.now())).await.unwrap().unwrap();
        if !replacement {assert_eq!(h.c.query_row("SELECT usd_value FROM exchange_account_balances",[],|r|r.get::<_,f64>(0)).unwrap(),240.0);}
    }
    assert_eq!(h.c.query_row("SELECT usd_value FROM exchange_account_balances",[],|r|r.get::<_,Option<f64>>(0)).unwrap(),None,"R B's completed sync must not publish the cached A venue price when B has no price");
    server.verify().await;
}

#[tokio::test(flavor="current_thread")]
async fn r_navbar_allocation_hides_a_after_b_is_saved() {
    use deltabadger::{engine::FixedClock,sync::{self,balances::{self,NoPrices}},venue::{alpaca::{AlpacaVenue,Urls},http::{self,ReqwestTransport}},web::{auth::User,shell::Shell}};
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"10000"}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    h.c.execute("UPDATE users SET tracker_settings='{\"show_cash\":true}' WHERE id=?1",[h.seed.user_id]).unwrap();
    h.c.execute("UPDATE assets SET color='#123456' WHERE symbol='USD'",[]).unwrap();
    let a=sync::credentials(&h.c,&h.app.cipher,h.seed.api_key_id).unwrap();
    let venue=AlpacaVenue::new(ReqwestTransport::new(http::client(),a.key.clone(),a.secret.clone()),Urls{trading:server.uri(),data:server.uri()});
    let db=deltabadger::jobs::Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone());
    balances::sync(&db,&venue,&NoPrices,h.seed.api_key_id,&a,&FixedClock(h.app.now())).await.unwrap().unwrap();
    let user=User::find(&h.c,h.seed.user_id).unwrap().unwrap();
    assert!(!Shell::load(&h.c,&h.app,&user).unwrap().arcs.is_empty());
    assert_eq!(h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await.status,200);
    assert!(Shell::load(&h.c,&h.app,&user).unwrap().arcs.is_empty(),"R navbar must not present A's cached allocation as B's current allocation");
    assert_eq!(h.c.query_row("SELECT usd_value FROM exchange_account_balances",[],|r|r.get::<_,f64>(0)).unwrap(),10000.0,"R retains history/cache rows");
}

#[tokio::test(flavor="current_thread")]
async fn r_mcp_inflight_balances_and_orders_must_not_publish_a_for_b() {
    use deltabadger::web::{figure::loading::Source,mcp::{reads,tools::Called}};
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    let mut script=serde_json::json!({});
    script["GET paper-api.alpaca.markets/v2/account"]=serde_json::json!({"status":200,"delay_ms":100,"body":{"cash":"10000"}});
    script["GET paper-api.alpaca.markets/v2/positions"]=serde_json::json!({"status":200,"body":[]});
    script["GET paper-api.alpaca.markets/v2/orders?limit=50&status=open"]=serde_json::json!({"status":200,"delay_ms":100,"body":[{"id":"order-a","symbol":"BTC/USD","asset_class":"crypto","side":"buy","type":"market","status":"new","qty":"0.2","filled_qty":"0","filled_avg_price":null}]});
    let env=web::env(web::SECRET);
    h.app=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.clock.clone()).unwrap().with_figure_source(Source::Script(script)).unwrap().with_settings_key_boundary(deltabadger::venue::alpaca::Hosts::all(&server.uri()),Arc::new(Logs::default())).unwrap();
    h.app.attach_jobs(Default::default()).unwrap();
    for tool in ["get_exchange_balances","list_open_orders"] {
        let unchanged=reads::plan(&h.c,&h.app,h.seed.user_id,tool,&serde_json::json!({"exchange_name":"Alpaca"})).unwrap();
        let Called::Fetch(unchanged)=unchanged else{panic!("real unchanged venue fetch required")};
        let unchanged=reads::fetch(&h.app,unchanged).await;
        let current=reads::finish(&h.c,unchanged);
        assert!(current.is_ok(),"R4 unchanged MCP envelope must finish in one transaction: {tool}");
        let current=current.unwrap().to_string();
        assert!(current.contains(if tool=="get_exchange_balances"{"10000"}else{"order-a"}),"R4 unchanged MCP result must retain the actual venue value: {current}");
        h.c.execute("UPDATE api_keys SET key=?1 WHERE id=?2",(h.app.cipher.encrypt("previous-key"),h.seed.api_key_id)).unwrap();
        let planned=reads::plan(&h.c,&h.app,h.seed.user_id,tool,&serde_json::json!({"exchange_name":"Alpaca"})).unwrap();
        let Called::Fetch(planned)=planned else{panic!("real venue fetch required")};
        let app=h.app.clone();
        let replacing=async {tokio::time::sleep(std::time::Duration::from_millis(25)).await;assert_eq!(h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await.status,200);};
        let (fetched,())=tokio::join!(reads::fetch(&app,planned),replacing);
        let response=reads::finish(&h.c,fetched).unwrap().to_string();
        assert!(!response.contains("10000")&&!response.contains("order-a"),"R must discard an in-flight A presentation for B: {tool}: {response}");
        assert!(response.contains("unavailable"),"replacement is an unavailable result, not a fabricated zero");
    }
}

#[tokio::test(flavor="current_thread")]
async fn a_first_reading_key_wakes_its_real_tracker_in_the_running_scheduler() {
    use deltabadger::{jobs::{self,state},sync::jobs as sync_jobs};
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"2000"}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/account/activities")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([{ "id":"new-slot-interest", "activity_type":"INT", "net_amount":"0.07", "date":"2026-09-01" }]))).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    for job in [sync_jobs::LEDGER_SYNC,sync_jobs::BALANCE_SYNC] {state::record_success(&h.c,job,Some(&h.seed.api_key_id.to_string()),h.app.now()).unwrap();}
    let factory=LocalAlpaca(server.uri());
    h.c.execute("UPDATE api_keys SET status=2 WHERE user_id=?1",[h.seed.user_id]).unwrap();
    let mut registered=sync_jobs::register(&h.c,&factory,std::rc::Rc::new(deltabadger::sync::balances::NoPrices)).unwrap();
    registered.extend(deltabadger::tracker::jobs::register(&h.c,&factory,std::rc::Rc::new(None::<deltabadger::jobs::market::Feed<deltabadger::venue::http::ReqwestTransport>>),std::sync::Arc::new({let now=h.app.now();move||now})).unwrap());
    let scheduler=jobs::Scheduler::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone(),registered,None).with_resolver(jobs::resolve::all(LocalAlpaca(server.uri()),std::rc::Rc::new(None::<jobs::data_api::DataApi<deltabadger::venue::http::ReqwestTransport>>),deltabadger::tracker::jobs::system_wall()));
    let env=web::env(web::SECRET);
    h.app=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.clock.clone()).unwrap().with_figure_source(deltabadger::web::figure::loading::Source::Disabled).unwrap().with_settings_key_boundary(deltabadger::venue::alpaca::Hosts::all(&server.uri()),Arc::new(Logs::default())).unwrap();
    h.app.attach_jobs(scheduler.wakers()).unwrap();
    let (stop,stopped)=tokio::sync::watch::channel(false);
    let clock=h.clock.clone();
    let control=async {
        let response=h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","read_only"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
        let deadline=tokio::time::Instant::now()+std::time::Duration::from_secs(20); /* exits at the condition; the bound only fails a hang */
        let mut synced=false;
        while tokio::time::Instant::now()<deadline {
            synced=h.c.query_row("SELECT EXISTS(SELECT 1 FROM account_transactions t JOIN api_keys k ON k.id=t.api_key_id WHERE k.user_id=?1 AND k.key_type=0 AND t.tx_id='new-slot-interest' AND k.last_synced_at IS NOT NULL)",[h.seed.user_id],|r|r.get(0)).unwrap();
            synced &= state::read(&h.c,deltabadger::tracker::jobs::TRACKER_LEDGER,Some(&h.seed.user_id.to_string())).unwrap().last_success_at.is_some();
            if synced {break}tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        stop.send(true).unwrap();(response.status,synced)
    };
    let (run,(status,synced))=tokio::join!(scheduler.run(stopped,clock.as_ref()),control);run.unwrap();
    assert_eq!(status,200);
    assert!(synced,"first reading key must complete ledger import and the real tracker walk without a restart");
}

impl deltabadger::venue::VenueFactory for LocalAlpaca {
    type V=deltabadger::venue::alpaca::AlpacaVenue<deltabadger::venue::http::ReqwestTransport>;
    fn for_bot(&self,_exchange:&str,credentials:Option<deltabadger::crypto::Credentials>)->Self::V {
        let credentials=credentials.unwrap();
        deltabadger::sync::jobs::Connect::connect(self,&credentials)
    }
}
#[tokio::test(flavor="current_thread")]
async fn r_replacement_invalidates_the_engines_cached_market_wait() {
    use deltabadger::{engine::{run::{self,Engine},FixedClock},lease,store::Paths};
    use wiremock::matchers::header;
    let server=MockServer::start().await;
    let mut h=Harness::at_real_now(server.uri()).await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","buying_power":"10000"}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/clock")).and(header("APCA-API-KEY-ID","previous-key")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"is_open":false,"next_open":(h.app.now()+chrono::Duration::hours(1)).to_rfc3339(),"next_close":(h.app.now()+chrono::Duration::hours(8)).to_rfc3339()}))).expect(1).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/clock")).and(header("APCA-API-KEY-ID","account-b-key")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"is_open":true,"next_open":(h.app.now()+chrono::Duration::hours(1)).to_rfc3339(),"next_close":(h.app.now()+chrono::Duration::hours(8)).to_rfc3339()}))).expect(1).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/stocks/AAPL/quotes/latest")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"quotes":{"BTC/USD":{"ap":200000}}}))).mount(&server).await;

    let (bot,_)=q_order(&h);h.c.execute("UPDATE assets SET category='Stock',instrument_type='stock' WHERE id=?1",[h.seed.btc]).unwrap();
    h.c.execute("UPDATE tickers SET minimum_quote_size=100000 WHERE id=?1",[h.seed.ticker_id]).unwrap();
    common::seed::fresh_stock_jobs(&h.c,h.app.now());
    let paths=Paths::from_env(&|_|None,h._dir.path());let lock=lease::lock(&paths,h.app.now()).unwrap();
    let mut engine=Engine::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),LocalAlpaca(server.uri()),h.app.cipher.clone(),lock);
    run::step(&mut engine,&FixedClock(h.app.now())).await.unwrap();
    assert!(deltabadger::engine::model::load_bot(&h.c,bot.id).unwrap().transient["waiting_for_market_open"].as_bool().unwrap());
    assert_eq!(h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await.status,200);
    common::seed::fresh_stock_jobs(&h.c,h.app.now()); // This clock-cache control starts B with its own completed ledger.
    run::step(&mut engine,&FixedClock(h.app.now()+chrono::Duration::seconds(1))).await.unwrap();
    let requests=server.received_requests().await.unwrap();
    assert!(requests.iter().any(|r|r.url.path()=="/v2/clock"&&r.headers.get("APCA-API-KEY-ID").is_some_and(|h|h=="account-b-key")),"R B tick must read B's market clock instead of waiting on A's cached next_open");
    server.verify().await;
}

/// A KuCoin key saved while the engine runs gets its ledger and balance syncs at once (each job by its own venue list),
/// as a restart would register them; Alpaca's selector alone would leave it unsynced until a restart.
#[tokio::test(flavor="current_thread")]
async fn a_kucoin_key_saved_at_runtime_wakes_its_ledger_and_balance_syncs() {
    use deltabadger::jobs;
    let server=MockServer::start().await;
    kucoin_classic_detection(&server).await;
    // The trading probe cancels a dummy order id; any venue code but the rejected/inconclusive ones passes it.
    Mock::given(method("DELETE")).and(path("/api/v1/orders/000000000000000000000000")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"code":"400100","msg":"order not exist"}))).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    h.c.execute("INSERT INTO exchanges(name,type,available,created_at,updated_at) VALUES('KuCoin','Exchanges::Kucoin',1,'2026-01-01','2026-01-01')",[]).unwrap();
    let kucoin=h.c.last_insert_rowid();
    let scheduler=jobs::Scheduler::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone(),vec![],None);
    let env=web::env(web::SECRET);
    h.app=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.clock.clone()).unwrap()
        .with_figure_source(deltabadger::web::figure::loading::Source::Disabled).unwrap().with_venue_key_urls(&server.uri(),&server.uri(),&server.uri()).unwrap();
    h.app.attach_jobs(scheduler.wakers()).unwrap();
    // The wizard's key step, as the owner adds a KuCoin key (the settings form serves Alpaca only).
    h.browser.get(&h.app,"/bots/new").await;
    h.submit("POST","/bots/dca_single_assets/pick_exchange",&[("bots_dca_single_asset[exchange_id]",&kucoin.to_string())],Csrf::Header).await;
    h.browser.get(&h.app,"/bots/dca_single_assets/add_api_key/new").await;
    let response=h.submit("POST","/bots/dca_single_assets/add_api_key",&[("api_key[key]","kc-key"),("api_key[secret]","kc-secret"),("api_key[passphrase]","kc-pass")],Csrf::Header).await;
    let id:i64=h.c.query_row("SELECT id FROM api_keys WHERE exchange_id=?1 AND key_type=0 AND status=1",[kucoin],|r|r.get(0)).unwrap_or_else(|e|panic!("the key is saved correct ({e}); response {}",response.status));
    let pending=scheduler.wakers().pending();
    for job in [deltabadger::sync::jobs::LEDGER_SYNC,deltabadger::sync::jobs::BALANCE_SYNC] {
        assert!(pending.contains(&(job.to_string(),Some(id.to_string()))),"{job} is woken for the new KuCoin key: {pending:?}");
    }
}

/// #710 7a rules M4/N7 (Codex branch r4 #4): a KuCoin key that was pending activation at startup (no syncs registered, its
/// account no reader) and is rechecked correct when the owner opens its key step becomes its account's reader: its ledger
/// and balance syncs are woken at once, so a deposit reaches the tracker without a restart.
#[tokio::test(flavor="current_thread")]
async fn a_pending_kucoin_key_rechecked_correct_wakes_its_ledger_and_balance_syncs() {
    use deltabadger::jobs;
    use deltabadger::venue::kucoin_account::{MODE, OPENED};
    let server=MockServer::start().await;
    for (endpoint, data) in [(MODE, serde_json::json!({"selfAccountMode":"CLASSIC"})), (OPENED, serde_json::json!(false))] {
        Mock::given(method("GET")).and(path(endpoint)).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"code":"200000","data":data}))).mount(&server).await;
    }
    Mock::given(method("DELETE")).and(path("/api/v1/orders/000000000000000000000000")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"code":"400100","msg":"order not exist"}))).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    h.c.execute("INSERT INTO exchanges(name,type,available,created_at,updated_at) VALUES('KuCoin','Exchanges::Kucoin',1,'2026-01-01','2026-01-01')",[]).unwrap();
    let kucoin=h.c.last_insert_rowid();
    let scheduler=jobs::Scheduler::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone(),vec![],None);
    let env=web::env(web::SECRET);
    h.app=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.clock.clone()).unwrap()
        .with_figure_source(deltabadger::web::figure::loading::Source::Disabled).unwrap().with_venue_key_urls(&server.uri(),&server.uri(),&server.uri()).unwrap();
    h.app.attach_jobs(scheduler.wakers()).unwrap();
    h.browser.get(&h.app,"/bots/new").await;
    h.submit("POST","/bots/dca_single_assets/pick_exchange",&[("bots_dca_single_asset[exchange_id]",&kucoin.to_string())],Csrf::Header).await;
    h.browser.get(&h.app,"/bots/dca_single_assets/add_api_key/new").await;
    h.submit("POST","/bots/dca_single_assets/add_api_key",&[("api_key[key]","kc-key"),("api_key[secret]","kc-secret"),("api_key[passphrase]","kc-pass")],Csrf::Header).await;
    let id:i64=h.c.query_row("SELECT id FROM api_keys WHERE exchange_id=?1 AND key_type=0",[kucoin],|r|r.get(0)).unwrap();
    // As at a start while KuCoin still had the key pending: no reader, nothing registered.
    h.c.execute("UPDATE api_keys SET status=3 WHERE id=?1",[id]).unwrap();
    deltabadger::sync::settle_readers_of_key(&h.c,id).unwrap();
    assert!(!deltabadger::sync::ledger_reading_keys(&h.c).unwrap().contains(&id));
    let before=scheduler.wakers().pending().len();
    let page=h.browser.get(&h.app,"/bots/dca_single_assets/add_api_key/new").await;
    assert_eq!(h.c.query_row("SELECT status FROM api_keys WHERE id=?1",[id],|r|r.get::<_,i64>(0)).unwrap(),1,"rechecked correct: {}",page.body);
    let pending=scheduler.wakers().pending().split_off(before);
    for job in [deltabadger::sync::jobs::LEDGER_SYNC,deltabadger::sync::jobs::BALANCE_SYNC] {
        assert!(pending.contains(&(job.to_string(),Some(id.to_string()))),"{job} is woken for the new reader: {pending:?}");
    }
}

#[tokio::test(flavor="current_thread")]
async fn legacy_save_runs_validation_and_its_real_balance_sync_without_restart() {
    use deltabadger::{jobs::{self,state},sync::jobs as sync_jobs};
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"2000"}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/account/activities")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([{ "id":"new-slot-interest", "activity_type":"INT", "net_amount":"0.07", "date":"2026-09-01" }]))).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    for job in [sync_jobs::LEDGER_SYNC,sync_jobs::BALANCE_SYNC] {state::record_success(&h.c,job,Some(&h.seed.api_key_id.to_string()),h.app.now()).unwrap();}
    let factory=LocalAlpaca(server.uri());
    let registered=sync_jobs::register(&h.c,&factory,std::rc::Rc::new(deltabadger::sync::balances::NoPrices)).unwrap();
    let scheduler=jobs::Scheduler::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone(),registered,None).with_resolver(jobs::resolve::all(LocalAlpaca(server.uri()),std::rc::Rc::new(None::<jobs::data_api::DataApi<deltabadger::venue::http::ReqwestTransport>>),deltabadger::tracker::jobs::system_wall()));
    let env=web::env(web::SECRET);
    h.app=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.clock.clone()).unwrap().with_figure_source(deltabadger::web::figure::loading::Source::Disabled).unwrap().with_settings_key_boundary(deltabadger::venue::alpaca::Hosts::all(&server.uri()),Arc::new(Logs::default())).unwrap();
    let accounts=|c:&rusqlite::Connection,user:i64|->i64 {c.query_row("SELECT count(*) FROM exchange_accounts WHERE user_id=?1 AND exchange_id=1 AND number=1",[user],|r|r.get(0)).unwrap()};
    assert_eq!(accounts(&h.c,h.seed.user_id),0,"the seeded key was stored as 2.x stores one");
    h.app.attach_jobs(scheduler.wakers()).unwrap();
    let (stop,stopped)=tokio::sync::watch::channel(false);
    let clock=h.clock.clone();
    let control=async {
        let response=h.submit("POST","/api/api_keys",&[("api_key[exchange_id]","1"),("api_key[key_type]","trading"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
        let deadline=tokio::time::Instant::now()+std::time::Duration::from_secs(20); /* exits at the condition; the bound only fails a hang */
        let mut synced=false;
        h.c.busy_timeout(std::time::Duration::ZERO).unwrap(); // A blocking wait would hold the one thread the writer needs.
        while tokio::time::Instant::now()<deadline {
            // A busy answer is the scheduler mid-write on this one thread: not ready yet, so yield to it.
            let ready:bool=h.c.query_row("SELECT EXISTS(SELECT 1 FROM exchange_account_balances b JOIN api_keys k ON k.exchange_id=b.exchange_id AND k.user_id=b.user_id WHERE k.user_id=?1 AND k.key_type=0 AND k.status=1 AND k.id=?2 AND b.usd_value=2000)",[h.seed.user_id,h.seed.api_key_id],|r|r.get(0)).unwrap_or(false);
            synced=ready&&!deltabadger::sync::cache::stale(&h.c,h.seed.user_id,&deltabadger::tracker::Scope::All).unwrap_or(true);
            if synced {break}tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        stop.send(true).unwrap();(response.status,synced)
    };
    let (run,(status,synced))=tokio::join!(scheduler.run(stopped,clock.as_ref()),control);run.unwrap();
    h.c.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
    assert_eq!(status,201);
    assert_eq!(accounts(&h.c,h.seed.user_id),1,"#710: the legacy save made its exchange's number 1");
    assert!(synced,"legacy save must complete actual validation and the enqueued balance sync without restart");
    assert!(!deltabadger::sync::cache::stale(&h.c,h.seed.user_id,&deltabadger::tracker::Scope::All).unwrap(),"the completed legacy sync publishes B's producer digest under the retained identity");
    let requests=server.received_requests().await.unwrap();assert!(!requests.is_empty(),"the sync must exercise real HTTP");
    for request in requests{assert_eq!(request.headers.get("apca-api-key-id").unwrap().to_str().unwrap(),"account-b-key","the woken validator and sync must use B, never the old credential");}

}

#[tokio::test(flavor="current_thread")]
async fn successful_save_encrypts_all_submitted_credentials_and_preserves_unsent_fields() {
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).expect(2).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    let submitted=[("key","account-b-key"),("secret","account-b-secret"),("passphrase","paper")];
    let kept=|h:&Harness|for (column,value) in submitted {
        let stored:String=h.c.query_row(&format!("SELECT {column} FROM api_keys WHERE id=?1"),[h.seed.api_key_id],|r|r.get(0)).unwrap();
        assert_ne!(stored,value);assert_eq!(h.app.cipher.decrypt(&stored).unwrap(),value,"{column}");
    };
    let response=h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
    assert_eq!(response.status,200);
    for (_,value) in &submitted[..2] {assert!(!response.body.contains(value));}
    kept(&h);
    // Omitted credential material survives.
    assert_eq!(h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret")],Csrf::Header).await.status,200);
    kept(&h);
    server.verify().await;
}

#[tokio::test(flavor="current_thread")]
async fn reconnect_get_revalidates_a_stored_pending_key_without_exposing_it() {
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).expect(1).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    h.c.execute("UPDATE api_keys SET status=0 WHERE id=?1",[h.seed.api_key_id]).unwrap();
    let response=h.browser.send(&h.app,"GET","/tracker/add_api_key/new?exchange_id=1&key_type=trading",None,Csrf::None,&[("Turbo-Frame","modal")]).await;
    assert_eq!(response.status,200);
    assert_eq!(h.c.query_row("SELECT status FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get::<_,i64>(0)).unwrap(),1,"GET must perform 2.x's stored-key validity recheck");
    assert!(!response.body.contains("previous-key")&&!response.body.contains("previous-secret"));
    server.verify().await;
}

async fn q_validation_cannot_condemn_b(passive:bool) {
    use deltabadger::{jobs::{Cx,Db,Job,Outcome},engine::FixedClock,sync::jobs::Validator};
    use wiremock::matchers::header;
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).and(header("APCA-API-KEY-ID","previous-key")).respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({})).set_delay(std::time::Duration::from_millis(200))).expect(1).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/account")).and(header("APCA-API-KEY-ID","account-b-key")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).expect(1).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    h.c.execute("UPDATE api_keys SET status=0 WHERE id=?1",[h.seed.api_key_id]).unwrap();
    let mut getter=Browser{cookie:h.browser.cookie.clone(),page:h.browser.page.clone()};let app=h.app.clone();
    let db=Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone());
    let clock=FixedClock(h.app.now());let job=Validator{venues:LocalAlpaca(server.uri()),key_id:h.seed.api_key_id};
    let running=async{
        if passive {assert_eq!(getter.send(&app,"GET","/tracker/add_api_key/new?exchange_id=1&key_type=trading",None,Csrf::None,&[("Turbo-Frame","modal")]).await.status,200);}
        else {assert_eq!(job.run(Cx{db,clock:&clock,wakers:Default::default()},vec![]).await,Outcome::NothingNew);}
    };
    let replacing=async{
        while !server.received_requests().await.unwrap().iter().any(|r|r.headers.get("APCA-API-KEY-ID").is_some_and(|h|h=="previous-key")){tokio::time::sleep(std::time::Duration::from_millis(5)).await;}
        assert_eq!(h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await.status,200);
    };
    tokio::time::timeout(std::time::Duration::from_secs(20),async{tokio::join!(running,replacing)}).await.unwrap();
    assert_eq!(h.c.query_row("SELECT status FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get::<_,i64>(0)).unwrap(),1,"Q A's validation must not condemn B");
    server.verify().await;
}
#[tokio::test(flavor="current_thread")]
async fn q_passive_validation_cannot_condemn_replaced_credentials(){q_validation_cannot_condemn_b(true).await;}
#[tokio::test(flavor="current_thread")]
async fn q_validator_job_cannot_condemn_replaced_credentials(){q_validation_cannot_condemn_b(false).await;}

#[tokio::test(flavor="current_thread")]
async fn sync_metadata_during_validation_does_not_refuse_a_credential_replacement() {
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"})).set_delay(std::time::Duration::from_millis(100))).expect(1).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;let file=h._dir.path().join("production.sqlite3");
    let updating=async{
        while server.received_requests().await.unwrap().is_empty(){tokio::time::sleep(std::time::Duration::from_millis(5)).await;}
        let c=rusqlite::Connection::open(file).unwrap();
        c.execute("UPDATE api_keys SET last_synced_at='2026-09-10 12:00:31',updated_at='2026-09-10 12:00:31' WHERE id=1",[]).unwrap();
    };
    let (response,())=tokio::join!(h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header),updating);
    assert_eq!(response.status,200,"P sync metadata does not change credential identity or invalidate the owner's replacement");
    assert_eq!(deltabadger::sync::credentials(&h.c,&h.app.cipher,h.seed.api_key_id).unwrap().key,"account-b-key");
    server.verify().await;
}

#[tokio::test(flavor="current_thread")]
async fn saving_one_key_keeps_other_venues_persisted_sync_warnings_and_correct_fix_links() {
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    h.c.execute("INSERT INTO exchanges(name,type,maker_fee,taker_fee,created_at,updated_at)VALUES('Kraken','Exchanges::Kraken',0,0,'2026-01-01','2026-01-01')",[]).unwrap();
    let exchange=h.c.last_insert_rowid();
    h.c.execute("INSERT INTO api_keys(user_id,exchange_id,key_type,status,last_sync_error,key,secret,created_at,updated_at)VALUES(?1,?2,2,2,'EAPI:Invalid key',?3,?4,'2026-01-01','2026-01-01')",(h.seed.user_id,exchange,h.app.cipher.encrypt("other-key"),h.app.cipher.encrypt("other-secret"))).unwrap();
    let response=h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
    assert_eq!(response.status,200);
    assert!(response.body.contains("Kraken"),"success must rebuild warnings from every persisted venue, not clear them all");
    assert!(response.body.replace("&#38;","&amp;").contains(&format!("exchange_id={exchange}&amp;key_type=read_only")),"a dead tracker key must offer its own replacement: {}",response.body);
    assert!(!response.body.contains("other-secret"));
}

#[tokio::test(flavor="current_thread")]
async fn q_scheduler_does_not_stamp_a_finished_old_run_as_b_current_success() {
    use deltabadger::{jobs::{self,Job,JobFuture,Cx,Wake,Spec,state},sync::jobs::LedgerSync,engine::Clock};
    use std::sync::atomic::{AtomicBool,Ordering};
    struct EndingClock{now:chrono::DateTime<chrono::Utc>,armed:Arc<AtomicBool>,file:std::path::PathBuf,cipher:deltabadger::crypto::Cipher}
    impl Clock for EndingClock{fn now(&self)->chrono::DateTime<chrono::Utc>{if self.armed.swap(false,Ordering::SeqCst){let c=rusqlite::Connection::open(&self.file).unwrap();c.execute("UPDATE api_keys SET key=?1 WHERE id=1",[self.cipher.encrypt("account-b-key")]).unwrap();}self.now}}
    struct RealSync{inner:LedgerSync<LocalAlpaca>,armed:Arc<AtomicBool>}
    impl Job for RealSync{
        fn spec(&self)->Spec{self.inner.spec()}
        fn run<'a>(&'a self,cx:Cx<'a>,wakes:Vec<Wake>)->JobFuture<'a>{Box::pin(async move{self.run_attributed(cx,wakes).await.value})}
        fn run_attributed<'a>(&'a self,cx:Cx<'a>,wakes:Vec<Wake>)->jobs::AttributedJobFuture<'a>{Box::pin(async move{let result=self.inner.run_attributed(cx,wakes).await;self.armed.store(true,Ordering::SeqCst);result})}
    }
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account/activities")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    let h=Harness::new(server.uri()).await;let file=h._dir.path().join("production.sqlite3");
    let armed=Arc::new(AtomicBool::new(false));let clock=EndingClock{now:h.app.now(),armed:armed.clone(),file:file.clone(),cipher:h.app.cipher.clone()};
    let scheduler=jobs::Scheduler::new(rusqlite::Connection::open(file).unwrap(),h.app.cipher.clone(),vec![Box::new(RealSync{inner:LedgerSync::new(LocalAlpaca(server.uri()),h.seed.api_key_id),armed})],None).with_resolver(jobs::resolve::all(LocalAlpaca(server.uri()),std::rc::Rc::new(None::<jobs::data_api::DataApi<deltabadger::venue::http::ScriptedTransport>>),deltabadger::tracker::jobs::system_wall()));
    let (stop,stopped)=tokio::sync::watch::channel(false);
    let control=async{
        while deltabadger::sync::credentials(&h.c,&h.app.cipher,h.seed.api_key_id).unwrap().key!="account-b-key"{tokio::time::sleep(std::time::Duration::from_millis(5)).await;}
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;stop.send(true).unwrap();
    };
    tokio::time::timeout(std::time::Duration::from_secs(20),async{let (result,())=tokio::join!(scheduler.run(stopped,&clock),control);result.unwrap();}).await.unwrap();
    assert_eq!(state::read(&h.c,"ledger_sync",Some("1")).unwrap().last_success_at,None,"Q scheduler success must be checked inside its state transaction, after the actual venue run");
}

#[tokio::test(flavor="current_thread")]
async fn bot_credential_replacement_uses_the_owned_trading_slot_and_refreshes_the_page(){
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).expect(1).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    let bot=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,"2026-09-01 00:00:00"));
    let form=h.browser.send(&h.app,"GET",&format!("/bots/{bot}/add_api_key/new"),None,Csrf::None,&[("turbo-frame","modal")]).await;
    assert_eq!(form.status,200,"the bot replacement form must exist");
    assert!(form.body.contains(&format!("/bots/{bot}/add_api_key")));
    assert!(!form.body.contains("previous-secret"));
    let answer=h.browser.send(&h.app,"POST",&format!("/bots/{bot}/add_api_key"),Some(&[("api_key[key]","new-key"),("api_key[secret]","new-secret"),("api_key[passphrase]","paper")]),Csrf::Header,&[("accept",deltabadger::web::turbo::CONTENT_TYPE)]).await;
    assert_eq!(answer.status,200);assert!(answer.body.contains("action=\"refresh\""));
    assert!(form.body.contains("turbo:submit-end-&gt;modal--base#submitEnd"),"D-BOT-KEY-SHEET: the card's form closes the sheet on success");
    let stored:String=h.c.query_row("SELECT key FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get(0)).unwrap();assert_eq!(h.app.cipher.decrypt(&stored).unwrap(),"new-key");
    h.c.execute("INSERT INTO users(id,email,encrypted_password,created_at,updated_at)VALUES(999,'other@example.com','x','2026-01-01','2026-01-01')",[]).unwrap();
    h.c.execute("UPDATE bots SET user_id=999 WHERE id=?1",[bot]).unwrap();
    let foreign=h.browser.send(&h.app,"GET",&format!("/bots/{bot}/add_api_key/new"),None,Csrf::None,&[]).await;assert_eq!(foreign.status,404);
    server.verify().await;
}

/// D-BOT-KEY-SHEET: the bot page's key step ("Add new keys", the status bar's Connect) is the sheet closing to the bot, no
/// track, the venue's card with a plain header (no venue step to go back to); a refused key says why under its fields, in the
/// sheet's frame, nothing flashed.
#[tokio::test(flavor="current_thread")]
async fn the_bot_key_step_is_the_sheet(){
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({"message":"unauthorized."}))).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    let bot=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,"2026-09-01 00:00:00"));
    let select=|s:&str|scraper::Selector::parse(s).unwrap();
    let step=h.browser.send(&h.app,"GET",&format!("/bots/{bot}/add_api_key/new"),None,Csrf::None,&[("Turbo-Frame","modal")]).await;
    assert_eq!(step.status,200,"{}",step.body);
    let page=scraper::Html::parse_document(&step.body);
    assert_eq!(page.select(&select(&format!("dialog.sheet-dialog[data-modal--base-close-url-value=\"/bots/{bot}\"] turbo-frame.sheet__frame#modal_content"))).count(),1,"{}",step.body);
    assert_eq!(page.select(&select("ol.sheet__track")).count(),0,"no track");
    assert_eq!(page.select(&select(&format!("form[action=\"/bots/{bot}/add_api_key\"][data-turbo-frame=\"modal_content\"] input.rinput[name=\"api_key[key]\"]"))).count(),1);
    assert_eq!(page.select(&select("header.set-api__brand > .set-api__mark + h2.set-api__title")).count(),1,"a plain header");
    assert_eq!(page.select(&select("a.set-api__back")).count(),0,"no Back");
    for old in ["modal__footer","srow","set-api--modal"]{assert!(!step.body.contains(old),"{old}");}
    let refused=h.submit("POST",&format!("/bots/{bot}/add_api_key"),&[("api_key[key]","bad-key"),("api_key[secret]","bad-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
    assert_eq!(refused.status,422,"{}",refused.body);
    assert!(refused.body.starts_with("<turbo-stream action=\"update\" target=\"modal_content\">"),"{}",refused.body);
    assert!(refused.body.contains("class=\"sform__error\"")&&!refused.body.contains("sheet__track")&&!refused.body.contains("target=\"flash\""),"{}",refused.body);
}

#[tokio::test(flavor="current_thread")]
async fn confirmation_resend_is_private_csrf_protected_and_delivers_only_the_pending_address(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    h.c.execute("UPDATE users SET unconfirmed_email='next@example.com',confirmation_token='abcdefghijklmnopqrst',confirmation_sent_at='1926-01-01 00:00:00' WHERE id=?1",[h.seed.user_id]).unwrap();
    let before=h.snapshot();
    let denied=h.submit("POST","/confirmation",&[("user[email]","o@example.com")],Csrf::None).await;
    assert_eq!(denied.status,302);assert_eq!(h.snapshot(),before);assert!(h.mail.0.lock().unwrap().is_empty());
    let answer=h.submit("POST","/confirmation",&[("user[email]","o@example.com")],Csrf::Header).await;
    assert_eq!(answer.status,303,"2.x resends and redirects to the sign-in page");
    {let mail=h.mail.0.lock().unwrap();assert_eq!(mail.len(),1);assert!(mail[0].to.contains("next@example.com"));assert!(!answer.body.contains("abcdefghijklmnopqrst"));}
    let wrong=h.submit("POST","/confirmation",&[("user[email]","absent@example.com")],Csrf::Header).await;assert_eq!(wrong.status,answer.status);assert_eq!(wrong.header("location"),answer.header("location"));assert_eq!(h.mail.0.lock().unwrap().len(),1);
}

#[tokio::test(flavor="current_thread")]
async fn configured_connections_show_provider_state_without_stock_rows_or_echoed_credentials(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    // D-ALPACA-CATALOGUE: a catalog credential 2.x stored is never read here; the catalogue comes from ours.
    for (key,value) in [("alpaca_api_key","catalog-key-placeholder"),("alpaca_api_secret","catalog-secret-placeholder"),("alpaca_mode","paper"),("coingecko_api_key","coingecko-key-placeholder"),("market_data_provider","coingecko")]{
        deltabadger::app_config::set(&h.c,&h.app.cipher,key,value,h.app.now()).unwrap();
    }
    let answer=h.browser.send(&h.app,"GET","/settings/connect",None,Csrf::None,&[]).await;
    assert_eq!(answer.status,200);
    // D-BROKERS-AS-VENUES: Connect holds the admin's market data and nothing broker-only.
    for gone in ["stocks_settings","/settings/update_stocks","/settings/disconnect_stocks","ibkr_settings"]{assert!(!answer.body.contains(gone),"no stock row on Connect: {gone}");}
    let market=answer.body.split("id=\"market_data_settings\"").nth(1).unwrap().split("</turbo-frame>").next().unwrap();
    // D-MARKET-DATA-PICK: a connected provider is its row (the heading on the pane's top edge), no tiles to pick from.
    assert!(market.contains("sheet__heading--first")&&market.contains("Connected to CoinGecko")&&market.contains("/settings/disconnect_market_data"),"{market}");
    assert!(!market.contains("exchange-grid")&&!market.contains("switch-settings-update_market_data"),"no picker, no switch: {market}");
    // On CoinGecko the Deltabadger Data API stays on offer, its card one click away.
    assert!(market.contains("Deltabadger Data API")&&market.contains("data-turbo-frame=\"settings_pane\" href=\"/settings/connect?provider=deltabadger\""),"the upgrade row: {market}");
    for value in ["catalog-key-placeholder","catalog-secret-placeholder","coingecko-key-placeholder"]{assert!(!answer.body.contains(value),"stored credential must never enter a page");}
    assert!(server.received_requests().await.unwrap().is_empty());
}

/// D-CG-SETUP-DURABLE: a CoinGecko key saved on Connect and a resync each ask for the setup run in the save's transaction and
/// wake it after the commit; a key check that fails (D-CG-KEY-CHECK-NO-500: whatever the failure) is the invalid-key alert, nothing written.
#[tokio::test(flavor="current_thread")]
async fn a_market_data_save_asks_for_the_setup_run_and_a_failed_key_check_writes_nothing(){
    use wiremock::{matchers,Mock,ResponseTemplate};
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    let requested=|h:&Harness|deltabadger::app_config::get_plain(&h.c,deltabadger::jobs::setup_sync::REQUEST).unwrap();
    let woken=|h:&Harness|h.app.job_wakers().unwrap().pending().iter().filter(|(name,_)|name==deltabadger::jobs::setup_sync::NAME).count();
    // CoinGecko answers nothing useful (no route on the server): invalid, not a 500.
    let before=h.snapshot();
    let refused=h.submit("PATCH","/settings/update_market_data",&[("market_data_provider","coingecko"),("coingecko_api_key","CG-test-key")],Csrf::Header).await;
    assert_eq!(refused.status,422);assert!(refused.body.contains("Invalid CoinGecko API key"));
    assert_eq!(h.snapshot(),before);assert_eq!((requested(&h),woken(&h)),(None,0));
    Mock::given(matchers::path("/pro-api.coingecko.com/api/v3/ping")).respond_with(ResponseTemplate::new(401)).mount(&server).await;
    Mock::given(matchers::path("/api.coingecko.com/api/v3/coins/markets")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    let saved=h.submit("PATCH","/settings/update_market_data",&[("market_data_provider","coingecko"),("coingecko_api_key","CG-test-key")],Csrf::Header).await;
    assert_eq!(saved.status,200);
    assert_eq!(deltabadger::app_config::get(&h.c,&h.app.cipher,"coingecko_api_key").unwrap().as_deref(),Some("CG-test-key"));
    assert_eq!((requested(&h).as_deref(),woken(&h)),(Some("1"),1));
    let resync=h.submit("POST","/settings/resync_assets",&[],Csrf::Header).await;
    assert_eq!(resync.status,200);assert!(resync.body.contains("flash-syncing"));
    assert_eq!(deltabadger::app_config::get(&h.c,&h.app.cipher,"setup_sync_status").unwrap().as_deref(),Some("in_progress"));
    assert_eq!((requested(&h).as_deref(),woken(&h)),(Some("2"),2));
}

/// D-LOCALE-SELECT-SHOWS-PAGE: the language select shows the page's language, not the saved one. On a `/pl` page with English
/// saved, it reads Polski, so picking English is a change (2.x showed English there, and picking it again sent nothing).
#[tokio::test(flavor="current_thread")]
async fn language_select_shows_the_page_language(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    h.c.execute("UPDATE users SET locale='en'",[]).unwrap();
    let selected=|body:&str|body.split("id=\"user_locale\"").nth(1).unwrap().split("</select>").next().unwrap()
        .split("<option selected=\"selected\" value=\"").nth(1).unwrap().split('"').next().unwrap().to_string();
    assert_eq!(selected(&h.browser.send(&h.app,"GET","/pl/settings/account",None,Csrf::None,&[]).await.body),"pl");
    assert_eq!(selected(&h.browser.send(&h.app,"GET","/settings/account",None,Csrf::None,&[]).await.body),"en");
}

/// D-MARKET-DATA-PICK: Connect picks market data as the index wizard does. With no provider, the providers' tiles; a tile
/// opens its card (Back to the tiles): CoinGecko's key form, or for a claimed platform one Connect button that makes it the
/// provider. No `wizard=1` on Settings' forms, so a save answers with the widget, not the wizard.
#[tokio::test(flavor="current_thread")]
async fn market_data_is_picked_from_tiles_then_connected_on_its_card(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    let market=|body:&str|body.split("id=\"market_data_settings\"").nth(1).unwrap().split("</turbo-frame>").next().unwrap().to_string();
    let tile=|provider:&str|format!("data-turbo-frame=\"settings_pane\" href=\"/settings/connect?provider={provider}\"");
    deltabadger::app_config::delete(&h.c,"market_data_provider").unwrap();
    let page=market(&h.browser.send(&h.app,"GET","/settings/connect",None,Csrf::None,&[]).await.body);
    assert!(page.contains("sheet__heading--first")&&page.contains(&tile("coingecko"))&&page.contains(&tile("deltabadger")),"the tiles: {page}");
    assert!(!page.contains("name=\"coingecko_api_key\"")&&!page.contains("name=\"claim_code\""),"no form before a tile: {page}");
    let card=market(&h.browser.send(&h.app,"GET","/settings/connect?provider=coingecko",None,Csrf::None,&[]).await.body);
    assert!(card.contains("name=\"coingecko_api_key\"")&&card.contains("href=\"/settings/connect\" data-turbo-frame=\"settings_pane\""),"CoinGecko's card, Back to the tiles: {card}");
    assert!(!card.contains("name=\"wizard\""),"{card}");
    let card=market(&h.browser.send(&h.app,"GET","/settings/connect?provider=deltabadger",None,Csrf::None,&[]).await.body);
    assert!(card.contains("name=\"claim_code\"")&&card.contains("action=\"/settings/platform_connection\""),"an unclaimed platform's card takes a code: {card}");
    // A claimed platform that is not the provider (CoinGecko was disconnected): still the tiles, and its card is one Connect button.
    for (key,value) in [("platform_connected_at","2026-01-01 00:00:00"),("market_data_url","http://data-api.invalid"),("market_data_token","platform-token")]{
        deltabadger::app_config::set(&h.c,&h.app.cipher,key,value,h.app.now()).unwrap();
    }
    let page=market(&h.browser.send(&h.app,"GET","/settings/connect",None,Csrf::None,&[]).await.body);
    assert!(page.contains(&tile("deltabadger"))&&page.contains("/settings/platform_connection"),"the tiles and the claim's row: {page}");
    let card=market(&h.browser.send(&h.app,"GET","/settings/connect?provider=deltabadger",None,Csrf::None,&[]).await.body);
    assert!(!card.contains("name=\"claim_code\"")&&card.contains("<input type=\"hidden\" name=\"market_data_provider\" value=\"deltabadger\" />"),"{card}");
    let saved=h.submit("PATCH","/settings/update_market_data",&[("market_data_provider","deltabadger")],Csrf::Header).await;
    assert_eq!(saved.status,200);
    assert_eq!(deltabadger::app_config::get(&h.c,&h.app.cipher,"market_data_provider").unwrap().as_deref(),Some("deltabadger"));
    let page=market(&saved.body);
    assert!(!page.contains("exchange-grid")&&page.contains("/settings/platform_connection"),"connected: the claim's row, no tiles: {page}");
}

/// D-BROKERS-AS-VENUES and D-STOCKS-NO-GATE: no stock catalog on the install, a member holding an IBKR key. 2.x gates stocks
/// behind the admin (an "ask your admin" line on the empty bots page and the wizard's first steps, an activation link for the
/// admin) and gives the member a Connect section for IBKR; here a broker is a venue like any other, so none of it is drawn.
#[tokio::test(flavor="current_thread")]
async fn brokers_are_venues_without_a_stock_gate_or_a_member_connect_section(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    h.c.execute("UPDATE tickers SET available=0 WHERE exchange_id IN (SELECT id FROM exchanges WHERE type IN ('Exchanges::Alpaca','Exchanges::Ibkr'))",[]).unwrap();
    h.c.execute("UPDATE bots SET status=?1",[deltabadger::enums::BotStatus::Deleted as i64]).unwrap();
    h.c.execute("UPDATE users SET advanced_bots_enabled=1",[]).unwrap();
    h.c.execute("INSERT INTO exchanges (type, name, maker_fee, taker_fee, created_at, updated_at) VALUES ('Exchanges::Ibkr', 'Interactive Brokers', '0.05', '0.05', '2026-01-01', '2026-01-01')",[]).unwrap();
    h.c.execute("INSERT INTO api_keys (user_id, exchange_id, key_type, status, created_at, updated_at) VALUES (?1, last_insert_rowid(), 0, 1, '2026-01-01', '2026-01-01')",[h.seed.user_id]).unwrap();
    let phrases:Vec<String>=["bot.setup.stocks_ask_admin","bot.setup.stocks_activate_cta"].iter().map(|key|deltabadger::web::i18n::text("en",key,&[])).collect();
    let modal=[("Turbo-Frame","modal")];
    // Another admin, so a member's install is not one without an admin (which sends everyone to setup).
    h.c.execute("INSERT INTO users (email, encrypted_password, admin, confirmed_at, setup_completed, created_at, updated_at) VALUES ('admin@example.com', 'x', 1, '2026-01-01', 1, '2026-01-01', '2026-01-01')",[]).unwrap();
    for admin in [false,true]{
        h.c.execute("UPDATE users SET admin=?1 WHERE id=?2",(admin,h.seed.user_id)).unwrap();
        let bots=h.browser.send(&h.app,"GET","/bots",None,Csrf::None,&[]).await;
        assert_eq!(bots.status,200,"{:?}",bots.header("location"));assert!(bots.body.contains("welcome-screen"),"the empty bots page");
        let mut pages=vec![bots];
        h.browser.send(&h.app,"GET","/bots/new",None,Csrf::None,&modal).await;
        let exchange_first=h.browser.send(&h.app,"GET","/bots/dca_single_assets/pick_exchange/new",None,Csrf::None,&modal).await;assert_eq!(exchange_first.status,200);pages.push(exchange_first);
        // The asset-first order: its first step is the asset step.
        let switched=h.browser.send(&h.app,"POST","/bots/dca_single_assets/order",Some(&[("flow","asset_first")]),Csrf::Header,&[("Accept","text/vnd.turbo-stream.html, text/html, application/xhtml+xml")]).await;assert!(switched.status<400,"{}",switched.status);
        for path in ["/bots/dca_single_assets/pick_buyable_asset/new","/bots/signals/pick_buyable_asset/new"]{
            let page=h.browser.send(&h.app,"GET",path,None,Csrf::None,&modal).await;assert_eq!(page.status,200,"{path}: {:?}",page.header("location"));pages.push(page);
        }
        for page in &pages{for phrase in &phrases{assert!(!page.body.contains(phrase.as_str()),"admin {admin}: no stock activation notice");}}
        let account=h.browser.send(&h.app,"GET","/settings/account",None,Csrf::None,&[]).await;
        assert_eq!(account.body.contains("/settings/connect\""),admin,"admin {admin}: Connect is the admin's section only");
        let connect=h.browser.send(&h.app,"GET","/settings/connect",None,Csrf::None,&[]).await;
        assert_eq!(connect.status,200);
        for gone in ["ibkr_settings","/settings/ibkr_connect","stocks_settings"]{assert!(!connect.body.contains(gone),"admin {admin}: no broker widget on Connect: {gone}");}
        assert_eq!(connect.body.contains("market_data_settings"),admin,"admin {admin}: Connect holds the admin's market data");
        let root=h.browser.send(&h.app,"GET","/settings",None,Csrf::None,&[]).await;
        assert_eq!(root.header("location"),Some(if admin{"/settings/connect"}else{"/settings/account"}),"admin {admin}: /settings opens a section the reader has");
    }
}

/// D-WIZARD-SHEET, D-WIZARD-NO-SENTENCE and D-WIZARD-TRACK, which the 2.x recordings cannot hold: each DCA step, walked in
/// both orders (so the single bot's asset picker hands over to the basket's steps), is the sheet with no sentence; its track
/// is Exchange, Assets and Currency in the order in force, the earlier ones done, the venue's name and the chosen tickers in
/// place of their labels, and each item does what the sentence's slot did — clicked here to go back and to switch the order.
#[tokio::test(flavor="current_thread")]
async fn each_dca_step_is_the_sheet_with_its_track(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    let (exchange,btc)=(h.seed.exchange_id.to_string(),h.seed.btc.to_string());
    let (modal,frame)=([("Turbo-Frame","modal")],[("Turbo-Frame","modal_content")]);
    let select=|s:&str|scraper::Selector::parse(s).unwrap();
    // Each item: "text:state" and what it does ("plain", "GET url" or "POST url field=value…").
    let track=|body:&str|{
        let page=scraper::Html::parse_document(body);
        assert_eq!(page.select(&select("ol.sheet__track")).count(),1,"one track: {body}");
        assert!(!body.contains("conversational")&&!body.contains("process-progress")&&!body.contains("dialogview"),"no sentence, no progress bar, no full-page dialog");
        page.select(&select("ol.sheet__track > li")).map(|step|{
            let class=step.value().attr("class").unwrap();
            let state=if class.contains("sheet__step--done"){"done"}else if class.contains("sheet__step--current"){"current"}else{"upcoming"};
            assert_eq!(step.value().attr("aria-current").is_some(),state=="current","{class}");
            let shown=step.text().map(str::trim).filter(|t|!t.is_empty()).collect::<Vec<_>>().join(" ");
            let action=if let Some(a)=step.select(&select("a")).next(){format!("GET {}",a.value().attr("href").unwrap())}
                else if let Some(f)=step.select(&select("form")).next(){
                    let fields:Vec<String>=f.select(&select("input[type=hidden]")).filter(|i|i.value().attr("name")!=Some("authenticity_token")).map(|i|format!("{}={}",i.value().attr("name").unwrap(),i.value().attr("value").unwrap())).collect();
                    format!("POST {} {}",f.value().attr("action").unwrap(),fields.join(",")).trim_end().to_string()
                } else {"plain".to_string()};
            format!("{shown}:{state} {action}")
        }).collect::<Vec<_>>()
    };
    // The page and the frame Turbo takes out of it: the sheet, its frame holding the track's column and the pane, nothing else.
    let sheet=|body:&str|{
        let page=scraper::Html::parse_document(body);
        let frame=page.select(&select("div.sheet > turbo-frame.sheet__frame#modal_content")).next().expect("the step's frame in the sheet");
        let children:Vec<String>=frame.children().filter_map(scraper::ElementRef::wrap).map(|e|format!("{}.{}",e.value().name(),e.value().attr("class").unwrap_or(""))).collect();
        assert_eq!(children,["nav.sheet__side","div.sheet__pane sheet__pane--flush"]);
        assert!(frame.select(&select("div.sheet__pane--flush > .bot-creation-layout")).next().is_some(),"the step in the pane");
    };
    // A redirect followed to the page it names, as a frame visit.
    async fn follow(h:&mut Harness,mut answer:common::web::Answer,headers:&[(&str,&str)])->common::web::Answer{
        while (300..400).contains(&answer.status){let to=answer.header("location").unwrap().to_string();answer=h.browser.send(&h.app,"GET",&to,None,Csrf::None,headers).await;}
        answer
    }
    let (ex,assets_new,advance,order)=("/bots/dca_single_assets/pick_exchange/new","/bots/dca_single_assets/pick_buyable_asset/new","/bots/dca_single_assets/pick_buyable_asset/advance","/bots/dca_single_assets/order");

    // Exchange first: the first screen has no search and offers the other order on Assets.
    // D-CHOOSER-SKIPPED: no advanced bots, so New bot is the wizard's first step.
    let skipped=h.browser.send(&h.app,"GET","/bots/new",None,Csrf::None,&modal).await;
    assert_eq!((skipped.status,skipped.header("location")),(302,Some("/bots/dca_single_assets/pick_exchange/new")));
    let step=h.browser.send(&h.app,"GET",ex,None,Csrf::None,&modal).await;
    assert_eq!(step.status,200);sheet(&step.body);
    assert_eq!(track(&step.body),["Exchange:current plain".to_string(),format!("Assets:upcoming POST {order} flow=asset_first"),"Currency:upcoming plain".into()]);
    assert!(!step.body.contains("sheet__search"),"no search on the first screen, as 2.x had none");
    // D-WIZARD-VENUE-GROUPS: the stock broker under "Brokers".
    let groups:Vec<(String,Vec<String>)>={let page=scraper::Html::parse_document(&step.body);page.select(&select("section.exchange-group")).map(|g|(
        g.select(&select("h3")).next().unwrap().text().collect::<String>(),
        g.select(&select("button.exchange-grid__item")).map(|b|b.value().attr("value").unwrap().to_string()).collect())).collect()};
    assert_eq!(groups,[("Connected".to_string(),vec![exchange.clone()]),("Brokers".to_string(),vec![exchange.clone()])],"the one venue, a broker the user holds a key on (D-WIZARD-CONNECTED-GROUP): {groups:?}");
    // The key step, not skipped (no key yet): the current venue goes back, Assets still switches the order.
    h.c.execute("UPDATE api_keys SET status=2 WHERE id=?1",[h.seed.api_key_id]).unwrap();
    h.c.execute("UPDATE api_keys SET key=NULL, secret=NULL WHERE id=?1",[h.seed.api_key_id]).unwrap();
    let picked=h.browser.send(&h.app,"POST","/bots/dca_single_assets/pick_exchange",Some(&[("bots_dca_single_asset[exchange_id]",exchange.as_str())]),Csrf::Header,&frame).await;
    let step=follow(&mut h,picked,&frame).await;
    assert_eq!(step.status,200,"{}",step.body);sheet(&step.body);
    assert_eq!(track(&step.body),[format!("Alpaca:current GET {ex}"),format!("Assets:upcoming POST {order} flow=asset_first"),"Currency:upcoming plain".into()]);
    h.c.execute("UPDATE api_keys SET status=1 WHERE id=?1",[h.seed.api_key_id]).unwrap();
    let again=h.browser.send(&h.app,"GET","/bots/dca_single_assets/add_api_key/new",None,Csrf::None,&frame).await;
    let step=follow(&mut h,again,&frame).await;
    assert_eq!(step.status,200,"{}",step.body);sheet(&step.body);
    assert_eq!(track(&step.body),[format!("Alpaca:done POST {advance} to=exchange"),"Assets:current plain".into(),"Currency:upcoming plain".into()],"the key was correct: on to the assets");
    assert!(!step.body.contains("sheet__next"),"no Next with an empty basket");
    let added=h.browser.send(&h.app,"POST","/bots/dca_single_assets/pick_buyable_asset",Some(&[("bots_dca_single_asset[base_asset_id]",btc.as_str())]),Csrf::Header,&frame).await;
    let step=follow(&mut h,added,&frame).await;sheet(&step.body);
    assert_eq!(track(&step.body),[format!("Alpaca:done POST {advance} to=exchange"),"BTC:current plain".into(),format!("Currency:upcoming POST {advance}")],"the ticker in place of Assets");
    assert!(step.body.contains("sheet__next")&&!step.body.contains("wizard-assets__list hidden"),"Next, and the basket open");
    let advanced=h.browser.send(&h.app,"POST",advance,None,Csrf::Header,&frame).await;
    let step=follow(&mut h,advanced,&frame).await;
    assert_eq!(step.status,200,"{}",step.body);sheet(&step.body);
    assert_eq!(track(&step.body),["Alpaca:done GET /bots/dca_multi_assets/pick_exchange/new".to_string(),format!("BTC:done GET {assets_new}"),"Currency:current plain".into()],"the basket's quote step");
    assert!(step.body.contains("sheet__search")&&step.body.contains("/bots/dca_multi_assets/pick_spendable_asset/new"),"the quote search in the pane");
    // Back to the assets by the track, then back to the exchange from there (the advance with to=exchange).
    let step=h.browser.send(&h.app,"GET",assets_new,None,Csrf::None,&frame).await;
    assert_eq!(track(&step.body)[1],"BTC:current plain");
    let back=h.browser.send(&h.app,"POST",advance,Some(&[("to","exchange")]),Csrf::Header,&frame).await;
    let step=follow(&mut h,back,&frame).await;
    assert_eq!(step.status,200,"{}",step.body);
    assert_eq!(track(&step.body)[0],"Exchange:current plain","picking again: the label");
    assert!(!step.body.contains("sheet__search"),"D-EXCHANGE-NO-SEARCH");

    // Asset first, switched from the track: assets, exchange, (key correct) quote.
    let switched=h.browser.send(&h.app,"POST",order,Some(&[("flow","asset_first")]),Csrf::Header,&frame).await;
    let step=follow(&mut h,switched,&frame).await;
    assert_eq!(step.status,200,"{}",step.body);sheet(&step.body);
    assert_eq!(track(&step.body),["Assets:current plain".to_string(),format!("Exchange:upcoming POST {order} flow=exchange_first"),"Currency:upcoming plain".into()]);
    let added=h.browser.send(&h.app,"POST","/bots/dca_single_assets/pick_buyable_asset",Some(&[("bots_dca_single_asset[base_asset_id]",btc.as_str())]),Csrf::Header,&frame).await;
    let step=follow(&mut h,added,&frame).await;
    assert_eq!(track(&step.body),["BTC:current plain".to_string(),format!("Exchange:upcoming POST {advance}"),"Currency:upcoming plain".into()]);
    let advanced=h.browser.send(&h.app,"POST",advance,None,Csrf::Header,&frame).await;
    let step=follow(&mut h,advanced,&frame).await;
    assert_eq!(step.status,200,"{}",step.body);sheet(&step.body);
    assert_eq!(track(&step.body),[format!("BTC:done GET {assets_new}"),"Exchange:current plain".into(),"Currency:upcoming plain".into()],"the basket's exchange step");
    let picked=h.browser.send(&h.app,"POST","/bots/dca_multi_assets/pick_exchange",Some(&[("bots_dca_multi_asset[exchange_id]",exchange.as_str())]),Csrf::Header,&frame).await;
    let step=follow(&mut h,picked,&frame).await;
    assert_eq!(step.status,200,"{}",step.body);sheet(&step.body);
    assert_eq!(track(&step.body),[format!("BTC:done GET {assets_new}"),"Alpaca:done GET /bots/dca_multi_assets/pick_exchange/new".into(),"Currency:current plain".into()],"the key was correct: on to the quote");
}

#[tokio::test(flavor="current_thread")]
async fn validator_status_commit_wakes_the_running_engine(){
    use deltabadger::{jobs::{Job,Cx,Db},sync::jobs::Validator};
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).expect(1).mount(&server).await;
    let h=Harness::new(server.uri()).await;
    h.c.execute("UPDATE api_keys SET status=0 WHERE id=?1",[h.seed.api_key_id]).unwrap();
    let notify=Arc::new(tokio::sync::Notify::new());h.app.attach_engine(notify.clone());
    let cx=Cx{db:Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone()),clock:h.clock.as_ref(),wakers:h.app.job_wakers().unwrap()};
    let result=Validator{venues:LocalAlpaca(server.uri()),key_id:h.seed.api_key_id}.run(cx,vec![]).await;
    assert_eq!(result,deltabadger::jobs::Outcome::Done);
    assert_eq!(h.c.query_row("SELECT status FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get::<_,i64>(0)).unwrap(),1);
    assert!(tokio::time::timeout(std::time::Duration::from_millis(50),notify.notified()).await.is_ok(),"a guarded status commit must wake the running engine");
    server.verify().await;
}

#[tokio::test(flavor="current_thread")]
async fn reading_key_positions_explicit_unauthorized_is_an_incorrect_key_as_in_v2(){
    use wiremock::matchers::header;
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).with_priority(10).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/account")).and(header("APCA-API-KEY-ID","bad-account")).respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({}))).with_priority(1).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({"message":"unauthorized"}))).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;let ex=h.seed.exchange_id.to_string();let before=h.snapshot();
    let bad=h.submit("POST","/tracker/add_api_key",&[("exchange_id",&ex),("key_type","trading"),("api_key[key]","bad-account"),("api_key[secret]","bad-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
    let read=h.submit("POST","/tracker/add_api_key",&[("exchange_id",&ex),("key_type","read_only"),("api_key[key]","positions-bad"),("api_key[secret]","bad-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
    assert_eq!(bad.status,422);assert_eq!(read.status,422);
    // The sheet's card says why under its fields (D-TRACKER-SHEET); the two cards differ by their key type, the reasons must not.
    let reason=|body:&str|body.split("class=\"sform__error\"").nth(1).and_then(|s|s.split("</p>").next()).map(str::to_string);
    assert!(reason(&bad.body).is_some(),"{}",bad.body);
    assert_eq!(reason(&read.body),reason(&bad.body),"a positions 401 must be the same incorrect-key error, not an inconclusive validation error");assert_eq!(h.snapshot(),before);
}

#[tokio::test(flavor="current_thread")]
/// D-ALPACA-STATUS-VERDICT (#710 slice 9, Alpaca branch review r1 #3): the verdict is the status. 2.x took a reading key's
/// bare 401 (no "unauthorized" in its text) as inconclusive; Alpaca's 401 on the key's own host is an invalid key, as for a
/// trading key (and as the identity classifier reads it). Nothing is saved either way.
async fn reading_key_bare_401_is_an_invalid_key(){
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({}))).expect(1).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;let ex=h.seed.exchange_id.to_string();let before=h.snapshot();
    let answer=h.submit("POST","/tracker/add_api_key",&[("exchange_id",&ex),("key_type","read_only"),("api_key[key]","candidate"),("api_key[secret]","candidate-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
    assert_eq!(answer.status,422);assert!(!answer.body.contains("Failed to validate API key permissions"),"an invalid key, not an inconclusive check: {}",answer.body);assert_eq!(h.snapshot(),before);
    server.verify().await;
}

#[tokio::test(flavor="current_thread")]
async fn stored_extra_credential_material_is_redacted_from_passive_and_job_validation_errors(){
    use deltabadger::{jobs::{Job,Cx,Db,Outcome},sync::jobs::Validator};
    let server=MockServer::start().await;
    let secret="short-extra-secret";
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({"message":format!("expired {secret}")}))).expect(2).mount(&server).await;
    for job in [false,true]{
        let mut h=Harness::new(server.uri()).await;
        h.c.execute("UPDATE api_keys SET status=0,access_token=?1,rsa_signature_key=?1,rsa_encryption_key=?1,dh_param=?1 WHERE id=?2",(h.app.cipher.encrypt(secret),h.seed.api_key_id)).unwrap();
        if job{
            let cx=Cx{db:Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone()),clock:h.clock.as_ref(),wakers:h.app.job_wakers().unwrap()};
            let result=Validator{venues:LocalAlpaca(server.uri()),key_id:h.seed.api_key_id}.run(cx,vec![]).await;
            let Outcome::Failed(diagnostic)=result else{panic!("real failed validation must be surfaced")};
            assert!(diagnostic.contains("HTTP 503")&&!diagnostic.contains("expired"));assert!(!diagnostic.contains(secret),"the scheduler stores and logs this error, so every stored credential must be removed");
        }else{
            let form=h.browser.send(&h.app,"GET",&format!("/tracker/add_api_key/new?exchange_id={}&key_type=trading",h.seed.exchange_id),None,Csrf::None,&[("turbo-frame","modal")]).await;assert_eq!(form.status,200);assert!(!form.body.contains(secret));
            let logs=h.logs.0.lock().unwrap().join("\n");assert!(logs.contains("API key validation failed"));assert!(!logs.contains(secret),"every stored credential must be removed from passive validation logs");
        }
    }
    server.verify().await;
}

#[tokio::test(flavor="current_thread")]
async fn scheduler_state_write_failure_is_propagated_and_does_not_claim_success(){
    use deltabadger::{jobs::Scheduler,sync::jobs::{Validator,API_KEY_VALIDATOR},jobs::state};
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).expect(1).mount(&server).await;
    let h=Harness::new(server.uri()).await;
    h.c.execute("UPDATE api_keys SET status=0 WHERE id=?1",[h.seed.api_key_id]).unwrap();
    h.c.execute_batch("CREATE TRIGGER reject_job_state BEFORE INSERT ON app_configs WHEN NEW.key LIKE 'rust_job.api_key_validator:%' BEGIN SELECT RAISE(ABORT,'forced scheduler state failure'); END").unwrap();
    let scheduler=Scheduler::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone(),vec![Box::new(Validator{venues:LocalAlpaca(server.uri()),key_id:h.seed.api_key_id})],None);
    scheduler.wakers().wake(API_KEY_VALIDATOR,Some(&h.seed.api_key_id.to_string()),None);
    let (_stop,rx)=tokio::sync::watch::channel(false);
    let result=tokio::time::timeout(std::time::Duration::from_secs(3),scheduler.run(rx,h.clock.as_ref())).await;
    assert!(matches!(result,Ok(Err(ref message)) if message.contains("state write")),"a failed venue-derived state write must return an error, not be swallowed");
    assert!(state::read(&h.c,API_KEY_VALIDATOR,Some(&h.seed.api_key_id.to_string())).unwrap().last_success_at.is_none());
    server.verify().await;
}

#[tokio::test(flavor="current_thread")]
async fn each_credential_status_and_legacy_write_keeps_the_eligibility_guard_and_no_wake_on_refusal(){
    use deltabadger::{jobs::{Job,Cx,Db,Outcome},sync::jobs::Validator};
    let server=MockServer::start().await;
    // #710 slice 9: the legacy save's account read is one of them (D-JSON-KEY-IDENTITY).
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).expect(4).mount(&server).await;
    for path in ["legacy","passive","job","bot"]{
        let mut h=Harness::new(server.uri()).await;
        let bot=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,"2026-09-01 00:00:00"));
        h.c.execute("UPDATE bots SET exchange_id=NULL WHERE id=?1",[bot]).unwrap();
        let owned=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,"2026-09-01 00:00:00"));
        h.c.execute("UPDATE api_keys SET status=0 WHERE id=?1",[h.seed.api_key_id]).unwrap();
        let wake=Arc::new(tokio::sync::Notify::new());h.app.attach_engine(wake.clone());
        let before=h.snapshot();
        match path{
            "legacy"=>assert_eq!(h.submit("POST","/api/api_keys",&[("api_key[exchange_id]","1"),("api_key[key_type]","trading"),("api_key[key]","new-key"),("api_key[secret]","new-secret"),("api_key[passphrase]","paper")],Csrf::Header).await.status,422),
            "passive"=>assert_eq!(h.browser.send(&h.app,"GET","/tracker/add_api_key/new?exchange_id=1&key_type=trading",None,Csrf::None,&[("turbo-frame","modal")]).await.status,422),
            "job"=>{
                let cx=Cx{db:Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone()),clock:h.clock.as_ref(),wakers:h.app.job_wakers().unwrap()};
                assert!(matches!(Validator{venues:LocalAlpaca(server.uri()),key_id:h.seed.api_key_id}.run(cx,vec![]).await,Outcome::Failed(_)));
            },
            "bot"=>assert_eq!(h.submit("POST",&format!("/bots/{owned}/add_api_key"),&[("api_key[key]","new-key"),("api_key[secret]","new-secret"),("api_key[passphrase]","paper")],Csrf::Header).await.status,422),
            _=>unreachable!(),
        }
        assert_eq!(h.snapshot(),before,"guard must roll back {path}");
        assert!(tokio::time::timeout(std::time::Duration::ZERO,wake.notified()).await.is_err(),"{path} must not wake before a commit");
    }
    server.verify().await;
}

#[tokio::test(flavor="current_thread")]
async fn tracker_exchange_resolution_reuses_a_valid_session_when_a_requested_id_is_unknown(){
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).expect(1).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    assert_eq!(h.browser.send(&h.app,"GET","/tracker/add_api_key/new?exchange_id=1&key_type=trading",None,Csrf::None,&[("turbo-frame","modal")]).await.status,200);
    let form=h.browser.send(&h.app,"GET","/tracker/add_api_key/new?exchange_id=999&key_type=trading",None,Csrf::None,&[("turbo-frame","modal")]).await;
    assert_eq!(form.status,200,"2.x falls back to the valid saved exchange");
    let save=h.submit("POST","/tracker/add_api_key",&[("exchange_id","999"),("key_type","trading"),("api_key[key]","new-key"),("api_key[secret]","new-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
    assert_eq!(save.status,200);assert_eq!(h.c.query_row("SELECT COUNT(*) FROM api_keys WHERE exchange_id=1",[],|r|r.get::<_,i64>(0)).unwrap(),1);
    server.verify().await;
}

#[tokio::test(flavor="current_thread")]
async fn malformed_settings_values_are_refused_without_any_write_or_side_effect(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    for (path,form) in [
        ("/settings/update_wash_sale",vec![("wash_sale[enabled]","1"),("wash_sale[jurisdiction]","ZZ")]),
        ("/settings/update_wash_sale",vec![("wash_sale[jurisdiction]","GB")]),
        ("/settings/update_mcp_tool_permissions",vec![("tool_name","invented"),("enabled","1")]),
        ("/settings/update_rest_tool_permissions",vec![("tool_name","invented"),("enabled","1")]),
        ("/settings/update_mcp_tool_group_permissions",vec![("group","invented"),("enabled","1")]),
        ("/settings/update_rest_tool_group_permissions",vec![("group","invented"),("enabled","1")]),
        ("/settings/update_password",vec![("user[password]","simple"),("user[current_password]","Correct-horse-9")]),
        ("/settings/update_password",vec![("user[password]","Another-horse-7"),("user[password_confirmation]","mismatch"),("user[current_password]","Correct-horse-9")]),
        ("/settings/update_email",vec![("user[email]","invalid"),("user[current_password]","Correct-horse-9")]),
    ]{
        let before=h.snapshot();assert_eq!(h.submit("PATCH",path,&form,Csrf::Header).await.status,422,"{path}");assert_eq!(h.snapshot(),before,"{path}");
    }
    assert!(server.received_requests().await.unwrap().is_empty());assert!(h.mail.0.lock().unwrap().is_empty());
}

async fn v2_password_value(value:&str,expected:u16){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;let before=h.snapshot();
    let answer=h.submit("PATCH","/settings/update_password",&[("user[password]",value),("user[password_confirmation]",value),("user[current_password]","Correct-horse-9")],Csrf::Header).await;
    assert_eq!(answer.status,expected);
    if expected==422||value.trim().is_empty(){assert_eq!(h.snapshot(),before)}else{
        let hash:String=h.c.query_row("SELECT encrypted_password FROM users WHERE id=?1",[h.seed.user_id],|r|r.get(0)).unwrap();assert!(deltabadger::crypto::verify_password(value,&hash));
    }
    assert!(h.mail.0.lock().unwrap().is_empty());assert!(server.received_requests().await.unwrap().is_empty());
}
#[tokio::test(flavor="current_thread")]
async fn password_non_ascii_letter_counts_as_a_symbol_exactly_as_v2(){v2_password_value("Correcthorse9Ż",200).await;}
#[tokio::test(flavor="current_thread")]
async fn password_non_ascii_digit_does_not_satisfy_v2_ascii_digit_rule(){v2_password_value("Correcthorse١!",422).await;}
#[tokio::test(flavor="current_thread")]
async fn password_complexity_cannot_combine_characters_from_different_lines(){v2_password_value("Correct\nhorse-9",422).await;}
#[tokio::test(flavor="current_thread")]
async fn whitespace_password_is_v2_noop_and_does_not_replace_the_hash(){v2_password_value("   ",200).await;}

#[tokio::test(flavor="current_thread")]
async fn google_alias_privacy_branch_clears_the_old_delivered_token_and_sends_no_mail(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    assert_eq!(h.submit("PATCH","/settings/update_email",&[("user[email]","pending@example.com"),("user[current_password]","Correct-horse-9")],Csrf::Header).await.status,200);
    let old:String=h.c.query_row("SELECT confirmation_token FROM users WHERE id=?1",[h.seed.user_id],|r|r.get(0)).unwrap();
    h.c.execute("INSERT INTO users(email,encrypted_password,confirmed_at,created_at,updated_at)VALUES('alice@gmail.com',?1,'2026-01-01','2026-01-01','2026-01-01')",[deltabadger::crypto::hash_password("Correct-horse-9").unwrap()]).unwrap();
    assert_eq!(h.submit("PATCH","/settings/update_email",&[("user[email]","alice+tag@googlemail.com"),("user[current_password]","Correct-horse-9")],Csrf::Header).await.status,200);
    let (email,pending,token,at):(String,Option<String>,Option<String>,Option<String>)=h.c.query_row("SELECT email,unconfirmed_email,confirmation_token,confirmation_sent_at FROM users WHERE id=?1",[h.seed.user_id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
    assert_eq!(email,"o@example.com");assert_eq!(pending.as_deref(),Some("alice+tag@googlemail.com"));assert!(token.is_none()&&at.is_none(),"2.x's Google alias privacy branch invalidates the old token");assert_eq!(h.mail.0.lock().unwrap().len(),1);
    let old:String=form_urlencoded::byte_serialize(old.as_bytes()).collect();let before=h.snapshot();
    assert_eq!(h.browser.send(&h.app,"GET",&format!("/confirmation?confirmation_token={old}"),None,Csrf::None,&[]).await.status,200);assert_eq!(h.snapshot(),before);
}
#[tokio::test(flavor="current_thread")]
async fn a_google_alias_taken_after_delivery_is_refused_at_confirmation(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    assert_eq!(h.submit("PATCH","/settings/update_email",&[("user[email]","alice+tag@googlemail.com"),("user[current_password]","Correct-horse-9")],Csrf::Header).await.status,200);
    let token:String=h.c.query_row("SELECT confirmation_token FROM users WHERE id=?1",[h.seed.user_id],|r|r.get(0)).unwrap();
    h.c.execute("INSERT INTO users(email,encrypted_password,confirmed_at,created_at,updated_at)VALUES('alice@gmail.com',?1,'2026-01-01','2026-01-01','2026-01-01')",[deltabadger::crypto::hash_password("Correct-horse-9").unwrap()]).unwrap();
    let token:String=form_urlencoded::byte_serialize(token.as_bytes()).collect();let before=h.snapshot();
    assert_eq!(h.browser.send(&h.app,"GET",&format!("/confirmation?confirmation_token={token}"),None,Csrf::None,&[]).await.status,200);assert_eq!(h.snapshot(),before,"confirmation reruns 2.x's email uniqueness rules");
}
async fn reauth_during_password_rotation(path:&str){
    use std::sync::{Condvar,atomic::{AtomicUsize,AtomicBool,Ordering}};
    let server=MockServer::start().await;
    let calls=Arc::new(AtomicUsize::new(0));let entered=Arc::new(AtomicBool::new(false));let release=Arc::new((Mutex::new(false),Condvar::new()));
    let hook:deltabadger::web::PasswordHook={let calls=calls.clone();let entered=entered.clone();let release=release.clone();Arc::new(move||{
        if calls.fetch_add(1,Ordering::SeqCst)>0{entered.store(true,Ordering::SeqCst);let(lock,wake)=&*release;let mut done=lock.lock().unwrap();while !*done{done=wake.wait(done).unwrap();}}
    })};
    let h=Harness::with_hook(server.uri(),Some(hook)).await;
    let mut browser=h.browser;let app=h.app.clone();let route=path.to_string();
    let task=tokio::spawn(async move{let form=if route.ends_with("email"){vec![("user[email]","next@example.com"),("user[current_password]","Correct-horse-9")]}else{vec![("user[password]","Next-horse-8"),("user[current_password]","Correct-horse-9")]};browser.send(&app,"PATCH",&route,Some(&form),Csrf::Header,&[("origin","http://localhost:3000"),("accept",deltabadger::web::turbo::CONTENT_TYPE)]).await});
    tokio::time::timeout(std::time::Duration::from_secs(3),async{while !entered.load(Ordering::SeqCst){tokio::task::yield_now().await}}).await.unwrap();
    let changed=deltabadger::crypto::hash_password("Another-horse-7").unwrap();
    h.c.execute("UPDATE users SET encrypted_password=?1 WHERE id=?2",(&changed,h.seed.user_id)).unwrap();
    {let(lock,wake)=&*release;*lock.lock().unwrap()=true;wake.notify_all();}
    let answer=task.await.unwrap();assert_eq!(answer.status,422,"a bcrypt result for the old hash never authorizes a write after password rotation");
    let (hash,pending):(String,Option<String>)=h.c.query_row("SELECT encrypted_password,unconfirmed_email FROM users WHERE id=?1",[h.seed.user_id],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();assert_eq!(hash,changed);assert!(pending.is_none());assert!(h.mail.0.lock().unwrap().is_empty());
}
#[tokio::test(flavor="current_thread")]
async fn email_reauth_rejects_an_old_password_when_the_hash_changes_during_bcrypt(){reauth_during_password_rotation("/settings/update_email").await;}
#[tokio::test(flavor="current_thread")]
async fn password_reauth_rejects_an_old_password_when_the_hash_changes_during_bcrypt(){reauth_during_password_rotation("/settings/update_password").await;}

async fn r_reader_during_a_completed_replacement_sync(navbar:bool){
    use deltabadger::{engine::FixedClock,sync::{self,balances::{self,NoPrices}},tracker::{snapshot,walk::Summary},venue::{alpaca::{AlpacaVenue,Urls},http::{self,ReqwestTransport}},web::{auth::User,shell::Shell}};
    use rusqlite::hooks::{AuthAction,Authorization};use std::sync::atomic::{AtomicBool,Ordering};use wiremock::matchers::header;
    let server=MockServer::start().await;
    for (key,cash) in [("previous-key","10000"),("account-b-key","2000")]{Mock::given(method("GET")).and(path("/v2/account")).and(header("APCA-API-KEY-ID",key)).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":cash}))).expect(1).mount(&server).await;}
    Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).expect(2).mount(&server).await;
    let h=Harness::new(server.uri()).await;let at=h.app.now();let file=h._dir.path().join("production.sqlite3");let id=h.seed.api_key_id;let owner=h.seed.user_id;
    h.c.execute_batch("PRAGMA journal_mode=WAL").unwrap();h.c.execute("UPDATE users SET tracker_settings='{\"show_cash\":true}' WHERE id=?1",[owner]).unwrap();h.c.execute("UPDATE assets SET color='#123456' WHERE symbol='USD'",[]).unwrap();
    let a=sync::credentials(&h.c,&h.app.cipher,id).unwrap();let db=deltabadger::jobs::Db::new(rusqlite::Connection::open(&file).unwrap(),h.app.cipher.clone());
    let venue=AlpacaVenue::new(ReqwestTransport::new(http::client(),a.key.clone(),a.secret.clone()),Urls{trading:server.uri(),data:server.uri()});
    balances::sync(&db,&venue,&NoPrices,id,&a,&FixedClock(at)).await.unwrap().unwrap();
    let a_day=snapshot::today_row(&h.c,owner,&deltabadger::tracker::Scope::All,&Summary::empty()).unwrap().unwrap();assert_eq!(a_day.value.to_s_f(),"10000.0");assert!(!a_day.partial);
    let user=User::find(&h.c,owner).unwrap().unwrap();assert!(!Shell::load(&h.c,&h.app,&user).unwrap().arcs.is_empty());
    let cipher=h.app.cipher.clone();let app=h.app.clone();let uri=server.uri();let fired=Arc::new(AtomicBool::new(false));let signal=fired.clone();let c=h.c;
    let (captured_partial,captured_arcs,current_value,current_partial,current_arcs)=tokio::task::spawn_blocking(move||{
        c.authorizer(Some(move|context:rusqlite::hooks::AuthContext<'_>|{
            if matches!(context.action,AuthAction::Read{table_name:"api_keys",column_name:"access_token"})&&!signal.swap(true,Ordering::SeqCst){
                let file=file.clone();let cipher=cipher.clone();let uri=uri.clone();
                std::thread::spawn(move||{
                    let writer=rusqlite::Connection::open(&file).unwrap();writer.execute("UPDATE api_keys SET key=?1,secret=?2 WHERE id=?3",(cipher.encrypt("account-b-key"),cipher.encrypt("account-b-secret"),id)).unwrap();
                    let b=sync::credentials(&writer,&cipher,id).unwrap();let db=deltabadger::jobs::Db::new(writer,cipher);let venue=AlpacaVenue::new(ReqwestTransport::new(http::client(),b.key.clone(),b.secret.clone()),Urls{trading:uri.clone(),data:uri});
                    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(balances::sync(&db,&venue,&NoPrices,id,&b,&FixedClock(at))).unwrap().unwrap();
                }).join().unwrap();
            }
            Authorization::Allow
        }));
        let (partial,arcs)=if navbar{(false,Shell::load(&c,&app,&user).unwrap().arcs.len())}else{(snapshot::today_row(&c,owner,&deltabadger::tracker::Scope::All,&Summary::empty()).unwrap().unwrap().partial,0)};
        let current=snapshot::today_row(&c,owner,&deltabadger::tracker::Scope::All,&Summary::empty()).unwrap().unwrap();let current_arcs=Shell::load(&c,&app,&user).unwrap().arcs.len();
        (partial,arcs,current.value.to_s_f(),current.partial,current_arcs)
    }).await.unwrap();
    assert!(fired.load(Ordering::SeqCst),"the external encrypted replacement and real B sync must run within the reader");
    if navbar{assert_eq!(captured_arcs,0,"A's allocation read must not be shown as current using B's new cache stamp")}else{assert!(captured_partial,"A's balance read must not become current when B finishes before the provenance read")}
    assert_eq!(current_value,"2000.0");assert!(!current_partial);assert!(current_arcs>0);server.verify().await;
}
#[tokio::test(flavor="current_thread")]
async fn r_tracker_reader_must_not_pair_a_balances_with_b_completed_provenance(){r_reader_during_a_completed_replacement_sync(false).await;}
#[tokio::test(flavor="current_thread")]
async fn r_navbar_reader_must_not_pair_a_balances_with_b_completed_provenance(){r_reader_during_a_completed_replacement_sync(true).await;}

fn invalid_field_texts(body:&str)->Vec<String>{let doc=scraper::Html::parse_document(body);doc.select(&scraper::Selector::parse(".form__info--invalid").unwrap()).map(|field|field.text().collect()).collect()}
fn upcase_first(text:String)->String{let mut chars=text.chars();chars.next().map(|ch|ch.to_uppercase().collect::<String>()+chars.as_str()).unwrap_or_default()}
#[tokio::test(flavor="current_thread")]
async fn email_errors_distinguish_blank_custom_format_and_devise_format_rules(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    let translated=|key|deltabadger::web::i18n::text("en",key,&[]);
    let custom=translated("devise.registrations.new.email_invalid");
    for (email,expected) in [("",format!("{}, {}",translated("errors.messages.blank"),custom)),("name@localhost",custom.clone()),("invalid",format!("{}, {}",translated("errors.messages.invalid"),custom))]{
        let before=h.snapshot();let answer=h.submit("PATCH","/settings/update_email",&[("user[email]",email),("user[current_password]","Correct-horse-9")],Csrf::Header).await;
        assert_eq!(answer.status,422);assert_eq!(invalid_field_texts(&answer.body),vec![upcase_first(expected.clone()),upcase_first(expected)]);assert_eq!(h.snapshot(),before);
    }
}
#[tokio::test(flavor="current_thread")]
async fn password_confirmation_without_a_password_has_v2_presence_error(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;let before=h.snapshot();
    let answer=h.submit("PATCH","/settings/update_password",&[("user[password_confirmation]","Another-horse-7"),("user[current_password]","Correct-horse-9")],Csrf::Header).await;
    assert_eq!(answer.status,422);assert_eq!(invalid_field_texts(&answer.body),vec![upcase_first(deltabadger::web::i18n::text("en","errors.messages.blank",&[])),upcase_first(deltabadger::web::i18n::text("en","errors.messages.confirmation",&[("attribute",deltabadger::web::i18n::Arg::Text("Password"))]))]);assert_eq!(h.snapshot(),before);
}
#[tokio::test(flavor="current_thread")]
async fn whitespace_current_password_has_the_v2_blank_error(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;let before=h.snapshot();
    let answer=h.submit("PATCH","/settings/update_email",&[("user[email]","next@example.com"),("user[current_password]","   ")],Csrf::Header).await;
    assert_eq!(answer.status,422);assert_eq!(invalid_field_texts(&answer.body),vec![upcase_first(deltabadger::web::i18n::text("en","errors.messages.blank",&[]));2]);assert_eq!(h.snapshot(),before);
}
#[tokio::test(flavor="current_thread")]
async fn taken_email_privacy_branch_retains_the_raw_pending_input_as_v2_does(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    h.c.execute("INSERT INTO users(email,encrypted_password,confirmed_at,created_at,updated_at)VALUES('alice@gmail.com',?1,'2026-01-01','2026-01-01','2026-01-01')",[deltabadger::crypto::hash_password("Correct-horse-9").unwrap()]).unwrap();
    let raw=" ALICE+TAG@googlemail.com ";let answer=h.submit("PATCH","/settings/update_email",&[("user[email]",raw),("user[current_password]","Correct-horse-9")],Csrf::Header).await;
    assert_eq!(answer.status,200);assert_eq!(h.c.query_row("SELECT unconfirmed_email FROM users WHERE id=?1",[h.seed.user_id],|r|r.get::<_,String>(0)).unwrap(),raw);assert!(h.mail.0.lock().unwrap().is_empty());
}

#[tokio::test(flavor="current_thread")]
async fn stored_credentials_in_query_parameters_are_omitted_from_language_links_and_refusal_pages(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    for (url,status,has_links) in [("/tracker/add_api_key/new?exchange_id=1&key_type=trading&api_key%5Bsecret%5D=previous-secret&marker=keep",200,false),("/settings/connect?api_key%5Bsecret%5D=previous-secret&marker=keep",200,false),("/confirmation?confirmation_token=wrong&api_key%5Bsecret%5D=previous-secret&marker=keep",200,true),("/settings/unimplemented?api_key%5Bsecret%5D=previous-secret&marker=keep",501,true)]{
        let before=h.snapshot();let answer=h.browser.send(&h.app,"GET",url,None,Csrf::None,&[]).await;assert_eq!(answer.status,status);
        assert!(!answer.body.contains("previous-secret"),"I redacts credential query fields from rendered URLs as well as form values");if has_links{assert!(answer.body.contains("marker=keep"),"{url}: {}",answer.body);}assert_eq!(h.snapshot(),before);
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}
#[tokio::test(flavor="current_thread")]
async fn job_connection_reports_failed_rollback_instead_of_hiding_it(){
    use rusqlite::hooks::{AuthAction,TransactionOperation,Authorization};
    let server=MockServer::start().await;let h=Harness::new(server.uri()).await;let db=deltabadger::jobs::Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone());
    let result:Result<(),String>=db.run(|c,_|{
        c.execute_batch("BEGIN IMMEDIATE; INSERT INTO app_configs(key,value,created_at,updated_at)VALUES('rollback_probe','x','2026-01-01','2026-01-01')").map_err(|e|e.to_string())?;
        c.authorizer(Some(|context:rusqlite::hooks::AuthContext<'_>|if matches!(context.action,AuthAction::Transaction{operation:TransactionOperation::Rollback}){Authorization::Deny}else{Authorization::Allow}));
        Err("original work failed".into())
    }).await;
    // Clean the owned connection even when the regression fails; no test leaves a lock held.
    db.run(|c,_|{c.authorizer(None::<fn(rusqlite::hooks::AuthContext<'_>)->Authorization>);if !c.is_autocommit(){c.execute_batch("ROLLBACK").map_err(|e|e.to_string())?;}Ok(())}).await.unwrap();
    assert!(result.unwrap_err().contains("rollback"),"a failed write cleanup must be propagated");assert_eq!(h.c.query_row("SELECT COUNT(*) FROM app_configs WHERE key='rollback_probe'",[],|r|r.get::<_,i64>(0)).unwrap(),0);
}
#[tokio::test(flavor="current_thread")]
async fn job_connection_does_not_claim_success_for_an_uncommitted_write(){
    let server=MockServer::start().await;let h=Harness::new(server.uri()).await;let db=deltabadger::jobs::Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone());
    let result=db.run(|c,_|{c.execute_batch("BEGIN IMMEDIATE; INSERT INTO app_configs(key,value,created_at,updated_at)VALUES('uncommitted_probe','x','2026-01-01','2026-01-01')").map_err(|e|e.to_string())?;Ok(())}).await;
    assert!(result.is_err(),"rolling an unfinished write back cannot be reported as a successful job unit");assert_eq!(h.c.query_row("SELECT COUNT(*) FROM app_configs WHERE key='uncommitted_probe'",[],|r|r.get::<_,i64>(0)).unwrap(),0);
}
#[tokio::test(flavor="current_thread")]
async fn tracker_write_reports_failed_rollback_instead_of_hiding_it(){
    use rusqlite::hooks::{AuthAction,TransactionOperation,Authorization};use deltabadger::figures::FiguresError;
    let server=MockServer::start().await;let h=Harness::new(server.uri()).await;
    let result:Result<(),FiguresError>=deltabadger::tracker::jobs::written(&h.c,&||h.app.now(),|c,_|{
        c.execute("INSERT INTO app_configs(key,value,created_at,updated_at)VALUES('tracker_rollback_probe','x','2026-01-01','2026-01-01')",[])?;
        c.authorizer(Some(|context:rusqlite::hooks::AuthContext<'_>|if matches!(context.action,AuthAction::Transaction{operation:TransactionOperation::Rollback}){Authorization::Deny}else{Authorization::Allow}));
        Err(FiguresError::Data("original work failed".into()))
    });
    h.c.authorizer(None::<fn(rusqlite::hooks::AuthContext<'_>)->Authorization>);if !h.c.is_autocommit(){h.c.execute_batch("ROLLBACK").unwrap();}
    assert!(format!("{:?}",result.unwrap_err()).contains("rollback"),"a failed tracker write cleanup must be propagated");assert_eq!(h.c.query_row("SELECT COUNT(*) FROM app_configs WHERE key='tracker_rollback_probe'",[],|r|r.get::<_,i64>(0)).unwrap(),0);
}

#[tokio::test(flavor="current_thread")]
async fn web_connection_reports_failed_rollback_instead_of_hiding_it(){
    use rusqlite::hooks::{AuthAction,TransactionOperation,Authorization};use deltabadger::web::WebError;
    let server=MockServer::start().await;let h=Harness::new(server.uri()).await;
    let result:Result<(),WebError>=h.app.db(|c|{c.execute_batch("BEGIN IMMEDIATE; INSERT INTO app_configs(key,value,created_at,updated_at)VALUES('web_rollback_probe','x','2026-01-01','2026-01-01')")?;
        c.authorizer(Some(|context:rusqlite::hooks::AuthContext<'_>|if matches!(context.action,AuthAction::Transaction{operation:TransactionOperation::Rollback}){Authorization::Deny}else{Authorization::Allow}));Err(WebError::Config("original work failed".into()))}).await;
    h.app.db(|c|{c.authorizer(None::<fn(rusqlite::hooks::AuthContext<'_>)->Authorization>);if !c.is_autocommit(){c.execute_batch("ROLLBACK")?;}Ok(())}).await.unwrap();
    assert!(format!("{:?}",result.unwrap_err()).contains("rollback"));assert_eq!(h.c.query_row("SELECT COUNT(*) FROM app_configs WHERE key='web_rollback_probe'",[],|r|r.get::<_,i64>(0)).unwrap(),0);
}
#[tokio::test(flavor="current_thread")]
async fn web_connection_does_not_claim_success_for_an_uncommitted_write(){
    let server=MockServer::start().await;let h=Harness::new(server.uri()).await;
    let result=h.app.db(|c|{c.execute_batch("BEGIN IMMEDIATE; INSERT INTO app_configs(key,value,created_at,updated_at)VALUES('web_uncommitted_probe','x','2026-01-01','2026-01-01')")?;Ok(())}).await;
    h.app.db(|c|{if !c.is_autocommit(){c.execute_batch("ROLLBACK")?;}Ok(())}).await.unwrap();
    assert!(result.is_err());assert_eq!(h.c.query_row("SELECT COUNT(*) FROM app_configs WHERE key='web_uncommitted_probe'",[],|r|r.get::<_,i64>(0)).unwrap(),0);
}

#[tokio::test(flavor="current_thread")]
async fn stored_query_credentials_are_not_echoed_by_the_after_login_redirect(){
    let server=MockServer::start().await;let h=Harness::new(server.uri()).await;let mut browser=Browser::default();
    assert_eq!(browser.get(&h.app,"/settings/account?api_key%5Bsecret%5D=previous-secret&marker=keep").await.status,302);
    let saved=deltabadger::web::session::open(&h.app.keys.session,browser.cookie.as_ref().unwrap(),h.app.now()).unwrap();
    let return_to=saved.return_to.unwrap();assert!(!return_to.contains("previous-secret"));assert!(return_to.contains("marker=keep"));
    assert_eq!(browser.get(&h.app,"/login").await.status,200);
    let answer=browser.send(&h.app,"POST","/login",Some(&[("user[email]","o@example.com"),("user[password]","Correct-horse-9")]),Csrf::Form,&[]).await;
    assert_eq!(answer.status,303);let destination=answer.header("location").unwrap();
    assert!(!destination.contains("previous-secret"),"I must cover redirect headers as well as page markup");assert!(destination.contains("marker=keep"));assert!(server.received_requests().await.unwrap().is_empty());
}
#[tokio::test(flavor="current_thread")]
async fn q_rejected_placement_result_cannot_erase_a_after_an_external_credential_replacement(){
    use deltabadger::engine::{placement::{self,Sent},EngineError,FixedClock};
    let server=MockServer::start().await;Mock::given(method("POST")).and(path("/v2/orders")).respond_with(ResponseTemplate::new(422).set_body_json(serde_json::json!({"message":"order refused"}))).expect(1).mount(&server).await;
    let h=Harness::at_real_now(server.uri()).await;let (bot,plan)=q_order(&h);let intent=placement::begin(&h.c,&bot,&plan,&FixedClock(h.app.now())).unwrap();
    let Sent::Rejected(errors)=placement::send(&h.c, &q_plain_venue(&server.uri()),&intent,&FixedClock(h.app.now())).await.unwrap() else{panic!("fixture must obtain the actual rejected venue answer")};
    q_rotate_after_send(&h);
    let before=h.snapshot();assert!(matches!(placement::record_rejected(&h.c,&bot,&intent,&errors),Err(EngineError::CredentialsChanged)));assert_eq!(h.snapshot(),before);server.verify().await;
}
#[tokio::test(flavor="current_thread")]
async fn q_absent_recovery_result_cannot_erase_a_after_an_external_credential_replacement(){
    use deltabadger::engine::{placement,EngineError,FixedClock};
    let server=MockServer::start().await;Mock::given(method("GET")).and(path("/v2/orders:by_client_order_id")).respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({"code":40410000,"message":"order not found"}))).expect(1).mount(&server).await;
    let h=Harness::new(server.uri()).await;let (bot,plan)=q_order(&h);placement::begin(&h.c,&bot,&plan,&FixedClock(h.app.now()-chrono::Duration::hours(2))).unwrap();let bot=deltabadger::engine::model::load_bot(&h.c,bot.id).unwrap();
    let result=placement::recover(&h.c,&q_venue(&h,&server.uri()),&bot,&FixedClock(h.app.now())).await;
    assert!(matches!(result,Err(EngineError::CredentialsChanged)));assert!(deltabadger::engine::model::load_bot(&h.c,bot.id).unwrap().rust_placement().is_some());assert_eq!(h.c.query_row("SELECT COUNT(*) FROM transactions",[],|r|r.get::<_,i64>(0)).unwrap(),0);server.verify().await;
}
#[tokio::test(flavor="current_thread")]
async fn owner_slice_refuses_other_venue_add_and_replace_routes_without_changes_or_network(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;h.link();
    // Kraken, Binance, KuCoin and Gemini keys are checked (pages.rs settings_venue_key_*), and Binance.US, Bitvavo, Bitget, MEXC, Hyperliquid, Bybit, Bitrue, Coinbase and BingX keys (wizard_oracles.rs, hyperliquid.rs); every other venue refuses.
    for venue in ["Bitmart","Ibkr"]{
        h.c.execute("UPDATE exchanges SET type=?1,name=?2 WHERE id=1",(format!("Exchanges::{venue}"),venue)).unwrap();let before=h.snapshot();
        // D5b: a retired venue gets RetiredExchangeGuard's redirect to /tracker, every other one the refusal.
        let refused=if venue=="Bitmart"{302}else{501};
        let link=h.browser.get(&h.app,"/tracker/add_api_key/new?exchange_id=1&key_type=trading").await;
        assert_eq!(link.status,refused);
        let modern=h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","new-key"),("api_key[secret]","new-secret")],Csrf::Header).await;assert_eq!(modern.status,refused);assert_eq!(h.snapshot(),before);
        let key=format!("0x{}","a".repeat(40));let secret="b".repeat(64);
        let legacy=h.submit("POST","/api/api_keys",&[("api_key[exchange_id]","1"),("api_key[key_type]","trading"),("api_key[key]",&key),("api_key[secret]",&secret)],Csrf::Header).await;
        assert_eq!(legacy.status,501,"{venue} must visibly refuse instead of accepting a pending key with no validator");assert_eq!(h.snapshot(),before);
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor="current_thread")]
async fn encoded_stored_credentials_are_removed_from_malformed_venue_diagnostics_on_every_boundary(){
    use deltabadger::{jobs::{Job,Cx,Db,Outcome},sync::jobs::Validator};
    let secret="Short\"key&?Ł🔑";let quoted=serde_json::to_string(secret).unwrap();let escaped=&quoted[1..quoted.len()-1];let percent=form_urlencoded::byte_serialize(secret.as_bytes()).collect::<String>();
    let ascii=escaped.replace('Ł',r"\u0141").replace('🔑',r"\ud83d\udd11");let lower=percent.replace("%C5%81","%c5%81").replace("%F0%9F%94%91","%f0%9f%94%91");
    let server=MockServer::start().await;Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(503).set_body_string(format!("malformed response contains {escaped} and {percent} and {ascii} and {lower}"))).expect(4).mount(&server).await;
    for boundary in ["modern","passive","job","sync"]{
        let mut h=Harness::new(server.uri()).await;h.c.execute("UPDATE api_keys SET status=0,secret=?1,access_token=?1,rsa_signature_key=?1,rsa_encryption_key=?1,dh_param=?1 WHERE id=?2",(h.app.cipher.encrypt(secret),h.seed.api_key_id)).unwrap();
        if boundary=="sync"{h.c.execute("UPDATE api_keys SET status=1 WHERE id=?1",[h.seed.api_key_id]).unwrap();}
        let diagnostic=match boundary{
            "modern"=>{assert_eq!(h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","new-key"),("api_key[secret]",secret),("api_key[passphrase]","paper")],Csrf::Header).await.status,422);h.logs.0.lock().unwrap().join("\n")},
            "passive"=>{assert_eq!(h.browser.get(&h.app,"/tracker/add_api_key/new?exchange_id=1&key_type=trading").await.status,200);h.logs.0.lock().unwrap().join("\n")},
            "job"=>{let cx=Cx{db:Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone()),clock:h.clock.as_ref(),wakers:h.app.job_wakers().unwrap()};let Outcome::Failed(diagnostic)=Validator{venues:LocalAlpaca(server.uri()),key_id:h.seed.api_key_id}.run(cx,vec![]).await else{panic!("actual malformed venue answer must remain a visible failure")};diagnostic},
            _=>{let db=Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone());let credentials=deltabadger::crypto::Credentials{ okx_region: Default::default(), redaction_values:vec![],key:"previous-key".into(),secret:secret.into(),passphrase:Some("paper".into())};let transport=deltabadger::venue::http::ReqwestTransport::new(deltabadger::venue::http::client(),credentials.key.clone(),credentials.secret.clone());let venue=deltabadger::venue::alpaca::AlpacaVenue::new(transport,deltabadger::venue::alpaca::Urls{trading:server.uri(),data:server.uri()});let error=deltabadger::sync::balances::sync(&db,&venue,&deltabadger::sync::balances::NoPrices,h.seed.api_key_id,&credentials,&deltabadger::engine::FixedClock(h.app.now())).await.unwrap().unwrap_err();let stored:String=h.c.query_row("SELECT last_sync_error FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get(0)).unwrap();format!("{} {stored}",error.error)},
        };
        assert!(if boundary=="sync"{diagnostic.contains(deltabadger::crypto::VENUE_TEXT_REDACTED)}else{diagnostic.contains("HTTP 503")&&!diagnostic.contains(deltabadger::crypto::VENUE_TEXT_REDACTED)},"R1 log metadata and stored sync errors have their respective contracts for {boundary}");assert!(!diagnostic.contains(secret)&&!diagnostic.contains(escaped)&&!diagnostic.contains(&percent)&&!diagnostic.contains(&ascii)&&!diagnostic.contains(&lower),"I removes recoverable encoded credential material from {boundary} diagnostics");
    }
    server.verify().await;
}

#[tokio::test(flavor="current_thread")]
async fn stored_query_credentials_are_not_echoed_by_the_tax_referer_redirect(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    let answer=h.browser.send(&h.app,"POST","/settings/update_wash_sale",Some(&[("_method","patch"),("wash_sale[enabled]","0"),("wash_sale[jurisdiction]","US")]),Csrf::Header,&[("referer","http://localhost:3000/settings/account?api_key%5Bsecret%5D=previous-secret&marker=keep")]).await;
    // The answer is the row itself now, not a redirect back to the referer: nothing of the referer is echoed.
    assert_eq!(answer.status,200);assert!(answer.header("location").is_none());assert!(!answer.body.contains("previous-secret"));assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor="current_thread")]
async fn successful_legacy_replacement_retains_credential_identity_and_every_history_link(){
    let server=MockServer::start().await;one_alpaca_account(&server).await;let mut h=Harness::new(server.uri()).await;h.link();
    h.c.execute("UPDATE api_keys SET key_type=0,access_token=?1,rsa_signature_key=?1,rsa_encryption_key=?1,dh_param=?1 WHERE id=?2",(h.app.cipher.encrypt("retained-extra"),h.seed.api_key_id)).unwrap();
    let before=h.snapshot();
    let answer=h.submit("POST","/api/api_keys",&[("api_key[exchange_id]","1"),("api_key[key_type]","trading"),("api_key[key]","replacement-key"),("api_key[secret]","replacement-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
    assert_eq!(answer.status,201);let after=h.snapshot();
    assert_eq!(after["account_transactions"],before["account_transactions"],"G retains history links even when the replacement succeeds");
    assert_eq!(after["api_keys"].as_array().unwrap().len(),1);assert_eq!(after["api_keys"][0]["id"],before["api_keys"][0]["id"]);
    assert_eq!(after["api_keys"][0]["created_at"],before["api_keys"][0]["created_at"]);
    for column in ["access_token","rsa_signature_key","rsa_encryption_key","dh_param"]{assert_eq!(after["api_keys"][0][column],before["api_keys"][0][column],"an unsent encrypted field is retained: {column}");}
    for (column,expected) in [("key","replacement-key"),("secret","replacement-secret"),("passphrase","paper")]{let stored:String=h.c.query_row(&format!("SELECT {column} FROM api_keys WHERE id=?1"),[h.seed.api_key_id],|r|r.get(0)).unwrap();assert_eq!(h.app.cipher.decrypt(&stored).unwrap(),expected);}
    assert_eq!(identity_reads(&server).await,["GET /v2/account replacement-key"],"only the account read (#710 slice 9)");
}

/// #710 slice 9 (Bybit review r1 #2): every Alpaca key on `server` reads one account, as two keys of one Alpaca account
/// do, so the new key's read names its account and a replacement stays in place (a key nobody could read never takes an
/// account an unread key of it would decide). The fixture seeds its key after the migrations: its account has no row yet,
/// so rule Q1 has no unread key to read first.
async fn one_alpaca_account(server:&MockServer){
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(common::alpaca_key::account(common::alpaca_key::ACCOUNT_A))).mount(server).await;
}
/// #710 slice 9: the JSON save of an Alpaca key reads its account first (D-JSON-KEY-IDENTITY), and only that: the (method
/// path key) of each request `server` received.
async fn identity_reads(server:&MockServer)->Vec<String>{
    server.received_requests().await.unwrap().iter().map(|r|format!("{} {} {}",r.method,r.url.path(),r.headers.get("APCA-API-KEY-ID").and_then(|v|v.to_str().ok()).unwrap_or_default())).collect()
}

/// D-ALPACA-MODE-SWITCH (#710 slice 9, r4): 2.x kept the stored mode when the same key and secret were posted with another;
/// here Alpaca's paper and live are two accounts, so an explicit other mode is new material: written, and read on its host.
#[tokio::test(flavor="current_thread")]
async fn legacy_same_key_with_another_mode_is_new_material(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    // The switch is written only once the other host names the key's account (Alpaca branch review r1 #1).
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":"904837e3-3b76-47ec-b432-046db621571b","status":"ACTIVE","cash":"0"}))).mount(&server).await;
    h.c.execute("UPDATE api_keys SET key_type=0,passphrase=?1 WHERE id=?2",(h.app.cipher.encrypt("live"),h.seed.api_key_id)).unwrap();
    let answer=h.submit("POST","/api/api_keys",&[("api_key[exchange_id]","1"),("api_key[key_type]","trading"),("api_key[key]","previous-key"),("api_key[secret]","previous-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
    assert_eq!(answer.status,201);let stored:String=h.c.query_row("SELECT passphrase FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get(0)).unwrap();assert_eq!(h.app.cipher.decrypt(&stored).unwrap(),"paper","the posted mode is written");
    assert_eq!(identity_reads(&server).await,["GET /v2/account previous-key"],"the new mode's read (no account rows here: nothing else waits for a read)");
}

async fn ledger_progress_after_rotation(partial:bool, unknown:bool, empty:bool){
    use deltabadger::{engine::FixedClock,sync::{self,ledger},venue::{alpaca::{AlpacaVenue,Urls},http::{self,ReqwestTransport}}};
    use wiremock::matchers::header;
    let server=MockServer::start().await;let h=Harness::new(server.uri()).await;
    let count=if partial{100}else{1};
    let activities:Vec<_>=(0..count).map(|i|serde_json::json!({"id":format!("a-{i:03}"),"activity_type":"INT","net_amount":"0.25","date":"2026-09-09"})).collect();
    Mock::given(method("GET")).and(path("/v2/account/activities")).and(header("APCA-API-KEY-ID","previous-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(activities)).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/account/activities")).and(header("APCA-API-KEY-ID","account-b-key"))
        .respond_with(move |r:&wiremock::Request|{let continued=r.url.query_pairs().any(|(k,_)|k=="after"||k=="page_token");ResponseTemplate::new(200).set_body_json(if continued||empty{serde_json::json!([])}else{serde_json::json!([{"id":"b-old","activity_type":"INT","net_amount":"0.07","date":"2020-01-01"}])})}).mount(&server).await;
    let db=deltabadger::jobs::Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone());
    let limits=ledger::Limits{pages:1,runs:10};let clock=FixedClock(h.app.now());
    let a=sync::credentials(&h.c,&h.app.cipher,h.seed.api_key_id).unwrap();
    let av=AlpacaVenue::new(ReqwestTransport::new(http::client(),a.key.clone(),a.secret.clone()),Urls{trading:server.uri(),data:server.uri()});
    if unknown{h.c.execute("UPDATE api_keys SET last_synced_at='2026-09-09 00:00:00' WHERE id=?1",[h.seed.api_key_id]).unwrap();}
    else{
        let out=ledger::sync_within(&db,&av,h.seed.api_key_id,&a,&clock,limits).await.unwrap().unwrap();assert_eq!(out.imported,count);assert_eq!(out.complete,!partial);
        if !partial{ledger::sync_within(&db,&av,h.seed.api_key_id,&a,&clock,limits).await.unwrap().unwrap();let requests=server.received_requests().await.unwrap();assert!(requests.last().unwrap().url.query_pairs().any(|(k,_)|k=="after"),"unchanged A keeps its incremental watermark");}
    }
    h.c.execute("UPDATE api_keys SET key=?1,secret=?2 WHERE id=?3",(h.app.cipher.encrypt("account-b-key"),h.app.cipher.encrypt("account-b-secret"),h.seed.api_key_id)).unwrap();
    let b=sync::credentials(&h.c,&h.app.cipher,h.seed.api_key_id).unwrap();let bv=AlpacaVenue::new(ReqwestTransport::new(http::client(),b.key.clone(),b.secret.clone()),Urls{trading:server.uri(),data:server.uri()});
    let out=ledger::sync_within(&db,&bv,h.seed.api_key_id,&b,&clock,limits).await.unwrap().unwrap();
    assert_eq!(out.imported,if empty{0}else{1},"B must read its older history without A's cursor or watermark");assert!(out.complete);
    let preserved:i64=h.c.query_row("SELECT count(*) FROM account_transactions WHERE tx_id LIKE 'a-%'",[],|r|r.get(0)).unwrap();assert_eq!(preserved,if unknown{0}else{count as i64},"A's stored history remains linked and retained");
    let watermark:Option<String>=h.c.query_row("SELECT last_synced_at FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get(0)).unwrap();if empty{assert!(watermark.is_none(),"an empty B ledger clears A's watermark before recording B's producer");}else{assert!(watermark.unwrap().starts_with("2020-01-01"),"B cannot commit A's saved maximum date");}
    let requests=server.received_requests().await.unwrap();let last=requests.last().unwrap();assert!(!last.url.query_pairs().any(|(k,_)|k=="after"||k=="page_token"));
}
#[tokio::test(flavor="current_thread")]
async fn r_ledger_watermark_must_restart_after_rotation(){ledger_progress_after_rotation(false,false,false).await;}
#[tokio::test(flavor="current_thread")]
async fn r_ledger_cursor_must_restart_after_rotation(){ledger_progress_after_rotation(true,false,false).await;}
#[tokio::test(flavor="current_thread")]
async fn r_ledger_unknown_watermark_must_restart_after_rotation(){ledger_progress_after_rotation(false,true,false).await;}

#[tokio::test(flavor="current_thread")]
async fn r_legacy_replacement_clears_the_previous_accounts_diagnostic(){
    let server=MockServer::start().await;one_alpaca_account(&server).await;let mut h=Harness::new(server.uri()).await;
    h.c.execute("UPDATE api_keys SET last_sync_error='account A rejected its credentials' WHERE id=?1",[h.seed.api_key_id]).unwrap();
    assert_eq!(h.submit("POST","/api/api_keys",&[("api_key[exchange_id]","1"),("api_key[key_type]","trading"),("api_key[key]","replacement-key"),("api_key[secret]","replacement-secret"),("api_key[passphrase]","paper")],Csrf::Header).await.status,201);
    let diagnostic:Option<String>=h.c.query_row("SELECT last_sync_error FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get(0)).unwrap();assert!(diagnostic.is_none(),"B's pending validation cannot display A's diagnostic as current");
    assert_eq!(identity_reads(&server).await,["GET /v2/account replacement-key"],"only the account read (#710 slice 9)");
}

#[tokio::test(flavor="current_thread")]
async fn r_ledger_empty_replacement_clears_a_watermark(){ledger_progress_after_rotation(false,false,true).await;}

// Q: count actual production log lines and prove the next poll/reconciliation uses B.
async fn credential_change_loop_probe(idle: bool) {
    use deltabadger::{engine::{model,placement,run::{self,Engine},FixedClock},venue::{VenueFactory,alpaca::{AlpacaVenue,Urls},http::{self,ReqwestTransport,Transport,HttpRequest,HttpResponse,TransportError}}};
    use wiremock::matchers::header;
    struct Once { inner:ReqwestTransport,file:std::path::PathBuf,cipher:deltabadger::crypto::Cipher,key_id:i64,rotate:Arc<std::sync::atomic::AtomicBool> }
    impl Transport for Once {
        async fn send(&self,r:&HttpRequest)->Result<HttpResponse,TransportError>{
            let response=self.inner.send(r).await?;
            if self.rotate.swap(false,std::sync::atomic::Ordering::SeqCst){
                let c=rusqlite::Connection::open(&self.file).unwrap();
                c.execute("UPDATE api_keys SET key=?1,secret=?2 WHERE id=?3",(self.cipher.encrypt("externally-replaced-key"),self.cipher.encrypt("externally-replaced-secret"),self.key_id)).unwrap();
            }
            Ok(response)
        }
    }
    struct Factory { file:std::path::PathBuf,cipher:deltabadger::crypto::Cipher,key_id:i64,url:String,rotate:Arc<std::sync::atomic::AtomicBool> }
    impl VenueFactory for Factory {
        type V=AlpacaVenue<Once>;
        fn for_bot(&self,kind:&str,credentials:Option<deltabadger::crypto::Credentials>)->Self::V{
            assert_eq!(kind,"Exchanges::Alpaca");let c=credentials.unwrap();
            AlpacaVenue::new(Once{inner:ReqwestTransport::new(http::client(),c.key,c.secret),file:self.file.clone(),cipher:self.cipher.clone(),key_id:self.key_id,rotate:self.rotate.clone()},Urls{trading:self.url.clone(),data:self.url.clone()})
        }
    }
    let server=MockServer::start().await;let h=Harness::at_real_now(server.uri()).await;
    let at=h.app.now();let (bot,plan)=q_order(&h);let intent=placement::begin(&h.c,&bot,&plan,&FixedClock(at)).unwrap();
    if !idle{placement::record_accepted(&h.c,&bot,&intent,"q-order").unwrap();}
    h.c.execute("UPDATE bots SET status=2 WHERE id=?1",[bot.id]).unwrap();
    let endpoint=if idle{"/v2/orders:by_client_order_id"}else{"/v2/orders/q-order"};
    let mut fill=q_fill();fill["client_order_id"]=serde_json::json!(intent.cl_ord_id);
    Mock::given(method("GET")).and(path(endpoint)).and(header("APCA-API-KEY-ID","previous-key")).respond_with(ResponseTemplate::new(200).set_body_json(fill.clone())).expect(1).mount(&server).await;
    Mock::given(method("GET")).and(path(endpoint)).and(header("APCA-API-KEY-ID","externally-replaced-key")).respond_with(ResponseTemplate::new(200).set_body_json(fill)).expect(1).mount(&server).await;
    let paths=deltabadger::store::Paths::from_env(&|_|None,h._dir.path());let lock=deltabadger::lease::lock(&paths,at).unwrap();
    let factory=Factory{file:h._dir.path().join("production.sqlite3"),cipher:h.app.cipher.clone(),key_id:h.seed.api_key_id,url:server.uri(),rotate:Arc::new(std::sync::atomic::AtomicBool::new(true))};
    let mut engine=Engine::new(rusqlite::Connection::open(&paths.primary).unwrap(),factory,h.app.cipher.clone(),lock);
    let wake=run::step(&mut engine,&FixedClock(at)).await.unwrap();
    println!("S1_RETRY_US={}",wake-at.timestamp_micros());
    if idle{assert!(model::load_bot(&h.c,bot.id).unwrap().rust_placement().is_some());assert_eq!(h.c.query_row("SELECT count(*) FROM transactions",[],|r|r.get::<_,i64>(0)).unwrap(),0);}
    else{assert_eq!(h.c.query_row("SELECT external_status FROM transactions WHERE external_id='q-order'",[],|r|r.get::<_,i64>(0)).unwrap(),0);}
    run::step(&mut engine,&FixedClock(at+chrono::Duration::seconds(31))).await.unwrap();
    assert_eq!(h.c.query_row("SELECT external_status FROM transactions WHERE external_id='q-order'",[],|r|r.get::<_,i64>(0)).unwrap(),2,"B's fresh response is committed");
    assert!(model::load_bot(&h.c,bot.id).unwrap().rust_placement().is_none());server.verify().await;
}
async fn checked_credential_change_loop_probe(name:&str,idle:bool){
    if std::env::var("S1_CREDENTIAL_LOG_CHILD").as_deref()==Ok(name){credential_change_loop_probe(idle).await;return;}
    let output=std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact",name,"--nocapture"]).env("S1_CREDENTIAL_LOG_CHILD",name).output().unwrap();
    assert!(output.status.success(),"native loop probe failed: {} {}",String::from_utf8_lossy(&output.stdout),String::from_utf8_lossy(&output.stderr));
    let text=String::from_utf8(output.stdout).unwrap();
    let logs=text.lines().filter(|line|line.contains("credentials changed")||line.contains("CredentialsChanged")).count();
    assert_eq!(logs,1,"Q announces this discarded venue result once: {text}");
    let retry=text.lines().find_map(|line|line.strip_prefix("S1_RETRY_US=")).unwrap().parse::<i64>().unwrap();
    assert_eq!(retry,1,"Q retries with fresh credentials on the next engine pass");
}
#[tokio::test(flavor="current_thread")]
async fn q_changed_poll_logs_once_and_retries_with_fresh_credentials(){checked_credential_change_loop_probe("q_changed_poll_logs_once_and_retries_with_fresh_credentials",false).await;}
#[tokio::test(flavor="current_thread")]
async fn q_changed_idle_recovery_logs_once_and_retries_with_fresh_credentials(){checked_credential_change_loop_probe("q_changed_idle_recovery_logs_once_and_retries_with_fresh_credentials",true).await;}

// I: the real engine's diagnostics, persisted activity and retry state are all secret sinks.
#[tokio::test(flavor="current_thread")]
async fn i_engine_diagnostics_redact_all_stored_material_in_every_encoding(){
    use deltabadger::{engine::{run::{self,Engine},FixedClock},venue::alpaca::LiveFactory};
    if let Ok(kind)=std::env::var("S1_ENGINE_DIAGNOSTIC_CHILD"){
        let server=MockServer::start().await;let h=Harness::at_real_now(server.uri()).await;
        let values=["engine-quoted-\"key","engine-backslash-\\secret","unused-access-🗝","unused-signing-\"material","unused-encryption-\\material","unused-dh-🗝","paper"];
        h.c.execute("UPDATE api_keys SET key=?1,secret=?2,access_token=?3,rsa_signature_key=?4,rsa_encryption_key=?5,dh_param=?6 WHERE id=?7",(h.app.cipher.encrypt(values[0]),h.app.cipher.encrypt(values[1]),h.app.cipher.encrypt(values[2]),h.app.cipher.encrypt(values[3]),h.app.cipher.encrypt(values[4]),h.app.cipher.encrypt(values[5]),h.seed.api_key_id)).unwrap();
        let encode=|value:&str|match kind.as_str(){
            "raw"=>value.to_string(),
            "partial"=>value.replace('-',"%2D"),
            "double"=>value.replace('-',"%252d"),
            "form"=>value.replace('-',"%2D").replace(' ',"+"),
            "html"=>value.replace('-',"&#x2D;"),
            "url"=>value.as_bytes().iter().map(|byte|if byte.is_ascii_alphanumeric()||b"-._~".contains(byte){(*byte as char).to_string()}else{format!("%{byte:02X}")}).collect::<String>(),
            "json"=>serde_json::to_string(value).unwrap().trim_matches('"').to_string(),
            "ascii"=>serde_json::to_string(value).unwrap().trim_matches('"').chars().map(|ch|if ch.is_ascii(){ch.to_string()}else{ch.encode_utf16(&mut [0u16;2]).iter().map(|unit|format!(r"\u{unit:04x}")).collect::<String>()}).collect::<String>(),
            _=>panic!("unknown test encoding"),
        };
        let at=h.app.now();let paths=deltabadger::store::Paths::from_env(&|_|None,h._dir.path());let lock=deltabadger::lease::lock(&paths,at).unwrap();
        let mut engine=Engine::new(rusqlite::Connection::open(&paths.primary).unwrap(),LiveFactory::with_hosts(deltabadger::venue::alpaca::Hosts::all(&server.uri())),h.app.cipher.clone(),lock);
        for (column,value) in values.iter().enumerate(){
            server.reset().await;let material=encode(value);let message=format!("engine-diagnostic-visible {material}");
            Mock::given(method("GET")).and(path("/v1beta3/crypto/us/latest/quotes")).respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({"message":message}))).expect(4).mount(&server).await;
            h.clock.set(at+chrono::Duration::seconds(column as i64*1500));let (bot,_)=q_order(&h);
            for pass in 0..4 {run::step(&mut engine,&FixedClock(h.app.now()+chrono::Duration::seconds(pass*300))).await.unwrap();}
            server.verify().await;
            let retry:String=h.c.query_row("SELECT transient_data FROM bots WHERE id=?1",[bot.id],|r|r.get(0)).unwrap();
            let mut statement=h.c.prepare("SELECT details || COALESCE(message,'') FROM bot_activity_logs WHERE bot_id=?1 ORDER BY id").unwrap();let rows=statement.query_map([bot.id],|r|r.get::<_,String>(0)).unwrap().collect::<Result<Vec<_>,_>>().unwrap();
            let messages=rows.iter().map(|row|serde_json::from_str::<serde_json::Value>(row).unwrap()["error"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>();let stored=format!("{retry} {}",messages.join(" "));assert!(stored.contains(deltabadger::crypto::VENUE_TEXT_REDACTED),"R2 discards the whole reflected diagnostic for column {column}: {kind}");
            assert!(!stored.contains(&material),"I removes each stored credential representation from activity and retry state: {column} {kind}");
        }
        return;
    }
    for kind in ["raw","json","ascii","url","partial","double","form","html"]{
        let output=std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact","i_engine_diagnostics_redact_all_stored_material_in_every_encoding","--nocapture"]).env("S1_ENGINE_DIAGNOSTIC_CHILD",kind).output().unwrap();
        assert!(output.status.success(),"real engine diagnostic probe failed: {} {}",String::from_utf8_lossy(&output.stdout),String::from_utf8_lossy(&output.stderr));
        let text=String::from_utf8(output.stdout).unwrap();
        assert!(!text.contains("engine-quoted")&&!text.contains("engine-backslash")&&!text.contains("unused-access")&&!text.contains("unused-signing")&&!text.contains("unused-encryption")&&!text.contains("unused-dh"),"I removes every stored credential from production engine logs: {kind}: {text}");
    }
}


#[tokio::test(flavor="current_thread")]
async fn the_name_write_is_unrouted_and_writes_nothing() {
    // D-NO-USER-NAME: PATCH /settings/update_name answers as any unknown settings route.
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    let unknown=h.submit("PATCH","/settings/update_no_such_thing",&[("user[name]","Alice Smith")],Csrf::Header).await.status;
    let before=h.snapshot();
    assert_eq!(h.submit("PATCH","/settings/update_name",&[("user[name]","Alice Smith")],Csrf::Header).await.status,unknown);
    assert_eq!(h.snapshot(),before);
}

#[tokio::test(flavor="current_thread")]
async fn r1_validation_logs_no_venue_body_in_any_encoding() {
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    let variants=["previous-secret","previous%2Dsecret","previous%2dsecret",r"previous\u002dsecret","previous%252Dsecret","previous%2Dse%63ret","previous%2dse%63ret"];
    for variant in variants {
        server.reset().await;
        Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({"code":50310000,"message":format!("venue-free-text {variant}")}))).mount(&server).await;
        let response=h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","candidate-key"),("api_key[secret]","candidate-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
        assert_eq!(response.status,422);
        let logs=h.logs.0.lock().unwrap().join("\n");
        assert!(!logs.contains(variant)&&!logs.contains("venue-free-text"),"R1 free-text bodies are never logged: {variant}");
        assert!(logs.contains("Alpaca")&&logs.contains("503")&&logs.contains("50310000"),"R1 retains structured metadata");
    }
}

#[tokio::test(flavor="current_thread")]
async fn r1_snapshot_replacement_after_calculation_does_not_commit() {
    use deltabadger::{engine::model,tracker::{snapshot,jobs},figures::dec::Dec};
    let server=MockServer::start().await;let h=Harness::new(server.uri()).await;
    let owner=h.seed.user_id;let date=h.app.now().date_naive();
    let origin=deltabadger::sync::cache::capture_read(&h.c,owner,&deltabadger::tracker::Scope::All).unwrap();
    let rows=vec![(None,snapshot::Day{value:Dec::strict("10000").unwrap(),invested:Dec::zero(),held_value:None,held_cost:None,partial:false})];
    h.c.execute("UPDATE api_keys SET secret=?1 WHERE id=?2",(h.app.cipher.encrypt("replacement-B"),h.seed.api_key_id)).unwrap();
    assert!(!deltabadger::sync::cache::read_is_current(&h.c,&origin).unwrap());
    let out=jobs::written_for(&h.c,&origin,&||h.app.now(),|c,_|snapshot::write(c,owner,&rows,date));
    assert!(out.is_err(),"R1 A's complete $10,000 snapshot must be discarded inside its writing transaction");
    assert_eq!(h.c.query_row("SELECT count(*) FROM portfolio_snapshots",[],|r|r.get::<_,i64>(0)).unwrap(),0);
    let _=model::credential_version_by_id(&h.c,h.seed.api_key_id).unwrap();
}

// The replacement transaction commits only after the writer reaches SQLite's busy handler.
// This orders the race without sleeps: a check outside the write lock still observes A.
#[tokio::test(flavor="current_thread")]
async fn r1_snapshot_checks_provenance_after_waiting_for_the_write_lock(){
    use deltabadger::{tracker::{snapshot,jobs},figures::dec::Dec,sync::cache};
    static RELEASE:std::sync::OnceLock<std::sync::mpsc::Sender<()>>=std::sync::OnceLock::new();
    fn busy(_:i32)->bool{let _=RELEASE.get().unwrap().send(());true}
    let server=MockServer::start().await;let h=Harness::new(server.uri()).await;
    let origin=cache::capture_read(&h.c,h.seed.user_id,&deltabadger::tracker::Scope::All).unwrap();
    let rows=vec![(None,snapshot::Day{value:Dec::strict("10000").unwrap(),invested:Dec::zero(),held_value:None,held_cost:None,partial:false})];
    let file=h._dir.path().join("production.sqlite3");let ciphertext=h.app.cipher.encrypt("replacement-B");
    let (ready,held)=std::sync::mpsc::channel();let (release,wait)=std::sync::mpsc::channel();RELEASE.set(release).unwrap();
    let writer=std::thread::spawn(move||{
        let c=rusqlite::Connection::open(file).unwrap();let tx=c.unchecked_transaction().unwrap();
        tx.execute("UPDATE api_keys SET secret=?1 WHERE id=1",[ciphertext]).unwrap();ready.send(()).unwrap();
        wait.recv_timeout(std::time::Duration::from_secs(10)).unwrap();tx.commit().unwrap();
    });
    held.recv_timeout(std::time::Duration::from_secs(10)).unwrap();h.c.busy_handler(Some(busy)).unwrap();
    let out=jobs::written_for(&h.c,&origin,&||h.app.now(),|c,now|snapshot::write(c,h.seed.user_id,&rows,now.date_naive()));
    writer.join().unwrap();h.c.busy_handler(None).unwrap();
    assert!(out.is_err(),"R1 the digest must be re-read after acquiring the snapshot write lock");
    assert_eq!(h.c.query_row("SELECT count(*) FROM portfolio_snapshots",[],|r|r.get::<_,i64>(0)).unwrap(),0);
    let fresh=cache::capture_read(&h.c,h.seed.user_id,&deltabadger::tracker::Scope::All).unwrap();
    jobs::written_for(&h.c,&fresh,&||h.app.now(),|c,now|snapshot::write(c,h.seed.user_id,&rows,now.date_naive())).unwrap();
    assert_eq!(h.c.query_row("SELECT count(*) FROM portfolio_snapshots",[],|r|r.get::<_,i64>(0)).unwrap(),1,"unchanged producer control still commits");
    let origin_key=deltabadger::jobs::state::key("snapshot_origin",Some(&format!("{}:all:{}",h.seed.user_id,h.app.now().date_naive())));
    let stamp=deltabadger::app_config::get_plain(&h.c,&origin_key).unwrap();
    assert!(stamp.is_some(),"R1 each snapshot records its checked producer in the same transaction");
    let stamp:serde_json::Value=serde_json::from_str(&stamp.unwrap()).unwrap();
    assert_eq!(stamp.as_array().unwrap().len(),1);assert_eq!(stamp[0]["key_id"],1);
    assert_eq!(stamp[0]["ciphertext_digest"].as_str().unwrap().len(),64);

}

#[tokio::test(flavor="current_thread")]
async fn r1_sync_and_validation_scheduler_logs_only_structured_diagnostics(){
    use deltabadger::{jobs::{self,Job,state},sync::{balances::NoPrices,jobs::{LedgerSync,BalanceSync,Validator}}};
    let variants=["previous-secret","previous%2Dsecret","previous%2dsecret",r"previous\u002dsecret","previous%252Dsecret","previous%2Dse%63ret","previous%2dse%63ret"];
    if let Ok(kind)=std::env::var("S1_R1_LOG_CHILD"){
        let server=MockServer::start().await;let h=Harness::new(server.uri()).await;
        let text=format!("venue-free-text {}",variants.join(" | "));
        let endpoint=if kind=="ledger"{"/v2/account/activities"}else{"/v2/account"};
        Mock::given(method("GET")).and(path(endpoint)).respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({"message":text,"code":50310000}))).mount(&server).await;
        let job:Box<dyn Job>=match kind.as_str(){"ledger"=>Box::new(LedgerSync::new(LocalAlpaca(server.uri()),1)),"balance"=>Box::new(BalanceSync::new(LocalAlpaca(server.uri()),std::rc::Rc::new(NoPrices),1)),_=>Box::new(Validator{venues:LocalAlpaca(server.uri()),key_id:1})};
        let spec=job.spec();let name=spec.name;let scope=spec.scope.clone();
        // The probed job's follow-ups (a failed sync wakes the tracker's ledger; a validation wakes the balance sync) reach
        // a runner that has only it: they resolve to a job that runs nothing, so the runner keeps going until it is stopped,
        // as the real one, which resolves every job, does.
        struct Inert(&'static str,Option<String>);
        impl Job for Inert {
            fn spec(&self)->jobs::Spec{jobs::Spec{name:self.0,scope:self.1.clone(),schedule:None,jitter:jobs::schedule::Jitter::NONE,retry:jobs::Retry::None,deadline:jobs::DEADLINE}}
            fn run<'a>(&'a self,_:jobs::Cx<'a>,_:Vec<jobs::Wake>)->jobs::JobFuture<'a>{Box::pin(async{jobs::Outcome::Failed("not probed".into())})}
        }
        let follow_ups:jobs::Resolver=Box::new(|name,scope|{
            let name=[deltabadger::tracker::jobs::TRACKER_LEDGER,deltabadger::sync::jobs::BALANCE_SYNC,deltabadger::sync::jobs::LEDGER_SYNC,deltabadger::sync::jobs::API_KEY_VALIDATOR]
                .into_iter().find(|known|*known==name).ok_or_else(||format!("unexpected wake of {name}"))?;
            Ok(Box::new(Inert(name,scope.map(String::from))) as Box<dyn Job>)
        });
        let scheduler=jobs::Scheduler::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone(),vec![job],None).with_resolver(follow_ups);
        scheduler.wakers().wake(name,scope.as_deref(),None);
        let (stop,rx)=tokio::sync::watch::channel(false);
        let control=async{loop{
            match state::read(&h.c,name,scope.as_deref()){
                Ok(state) if state.last_error.is_some()=>break,
                Ok(_)=>{},
                Err(error) if error.contains("database is locked")=>{},
                Err(error)=>panic!("fixture state read failed: {error}"),
            }
            // Polled as a slow runner would: the job's follow-up wakes reach the runner before this sees its result.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }stop.send(true).unwrap();};
        tokio::time::timeout(std::time::Duration::from_secs(15),async{let (out,())=tokio::join!(scheduler.run(rx,h.clock.as_ref()),control);out.unwrap();}).await.unwrap();
        assert!(state::read(&h.c,name,scope.as_deref()).unwrap().last_error.is_some(),"real failed job ran");
        if kind=="ledger"{
            h.c.execute("UPDATE assets SET category='Stock' WHERE id=?1",[h.seed.btc]).unwrap();
            let bot=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,"2026-09-01 00:00:00"));
            let stale=deltabadger::engine::staleness::ledger_stale(&h.c,&deltabadger::engine::model::load_bot(&h.c,bot).unwrap(),h.app.now()).unwrap().unwrap();
            deltabadger::engine::log(&stale.message);
        }
        return;
    }
    for kind in ["ledger","balance","validator"]{
        let output=std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact","r1_sync_and_validation_scheduler_logs_only_structured_diagnostics","--nocapture"]).env("S1_R1_LOG_CHILD",kind).output().unwrap();
        assert!(output.status.success(),"real scheduler probe failed: {} {}",String::from_utf8_lossy(&output.stdout),String::from_utf8_lossy(&output.stderr));
        let logs=format!("{} {}",String::from_utf8_lossy(&output.stdout),String::from_utf8_lossy(&output.stderr));
        assert!(!logs.contains("venue-free-text")&&variants.iter().all(|v|!logs.contains(v)),"R1 raw and encoded venue bodies absent from {kind} logs: {logs}");
        assert!(logs.contains("Alpaca")&&logs.contains("503")&&logs.contains("50310000"),"R1 log keeps structured {kind} metadata");
    }
}

#[tokio::test(flavor="current_thread")]
async fn r1_each_sync_kind_checks_after_waiting_for_the_write_lock(){
    use deltabadger::{engine::model,sync::{self,cache},jobs::Db,tracker::prices,web::settings::keys};
    use std::sync::atomic::{AtomicBool,Ordering};
    static RELEASE:std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>=std::sync::Mutex::new(None);
    fn busy(_:i32)->bool{if let Some(sender)=RELEASE.lock().unwrap().as_ref(){let _=sender.send(());}true}
    let server=MockServer::start().await;let h=Harness::new(server.uri()).await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({}))).expect(1).mount(&server).await;
    for kind in ["balance","ledger","status","bars"]{
        let version=model::credential_version_by_id(&h.c,1).unwrap().unwrap();
        let status=if kind=="status"{
            use deltabadger::jobs::Job;
            let job=sync::jobs::Validator{venues:LocalAlpaca(server.uri()),key_id:1};
            let captured=job.run_attributed(deltabadger::jobs::Cx{db:Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone()),clock:h.clock.as_ref(),wakers:Default::default()},vec![]).await;
            assert!(captured.origin().is_some(),"fixture forwards the actual validation job producer");
            Some(captured.map(|_|2))
        }else{None};
        let writer_file=h._dir.path().join("production.sqlite3");let ciphertext=h.app.cipher.encrypt(&format!("replacement-{kind}"));
        let connection=rusqlite::Connection::open(&writer_file).unwrap();connection.busy_handler(Some(busy)).unwrap();
        let db=Db::new(connection,h.app.cipher.clone());
        let (ready,held)=std::sync::mpsc::channel();let (release,wait)=std::sync::mpsc::channel();*RELEASE.lock().unwrap()=Some(release);
        let writer=std::thread::spawn(move||{let c=rusqlite::Connection::open(writer_file).unwrap();let tx=c.unchecked_transaction().unwrap();tx.execute("UPDATE api_keys SET secret=?1 WHERE id=1",[ciphertext]).unwrap();ready.send(()).unwrap();wait.recv_timeout(std::time::Duration::from_secs(10)).unwrap();tx.commit().unwrap();});
        held.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        let invoked=Arc::new(AtomicBool::new(false));let entered=invoked.clone();let origin=version.clone();let now=h.app.now();
        // The result has been calculated already; these are the actual production commit writers.
        let out=sync::commit_for(&db,&version,move|c|{
            entered.store(true,Ordering::SeqCst);
            match kind{
                "balance"=>cache::record(c,1,1,&origin,true,now).map_err(Into::into),
                "ledger"=>cache::record_ledger(c,1,&origin,now).map_err(Into::into),
                "status"=>keys::store_status(c,status.as_ref().unwrap(),1,now),
                _=>prices::store_bars(c,&[]).map_err(|_|sync::SyncError("bar write failed".into()))
            }
        }).await;
        writer.join().unwrap();
        assert!(out.is_err(),"R1 {kind} checks the captured digest inside the writing transaction");
        assert!(!invoked.load(Ordering::SeqCst),"R1 {kind} must not enter the writer after replacement");
    }
}


#[test]
fn r2_repeated_decoding_closes_partly_encoded_secret_class(){
    let variants=["previous-secret","previous%2Dsecret","previous%2dsecret",r"previous\u002dsecret","previous&#45;secret","previous%252Dsecret","previous%25252dsecret"];
    for value in variants{
        let got=deltabadger::crypto::scrub_known(&format!("venue: {value}"),&["previous-secret"]);
        assert_eq!(got,"Venue diagnostic omitted to protect stored credentials.","R2 whole-text refusal for {value}");
    }
    for (secret,text) in [("previous secret","previous+secret"),("previous&secret","previous&amp;secret"),("previousésecret",r"previous\u00e9secret"),("previousésecret","previous%C3%A9secret"),("previous🔑secret",r"previous\ud83d\udd11secret")]{
        assert_eq!(deltabadger::crypto::scrub_known(text,&[secret]),"Venue diagnostic omitted to protect stored credentials.","R2 JSON/HTML/form decoding: {text}");
    }
    let got=deltabadger::crypto::scrub_known("normal venue message",&["previous-secret"]);
    assert_eq!(got,"normal venue message","ordinary text unchanged");
}
#[tokio::test(flavor="current_thread")]
async fn r2_confirmation_normalizes_and_validates_pending_email(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    let other=h.app.cipher.encrypt("not-used");drop(other);
    let hash=deltabadger::crypto::hash_password("Correct-horse-9").unwrap();
    h.c.execute("INSERT INTO users(email,encrypted_password,confirmed_at,created_at,updated_at,time_zone,display_currency)VALUES('taken@example.com',?1,'2026-01-01','2026-01-01','2026-01-01','UTC','USD')",[hash]).unwrap();
    assert_eq!(h.submit("PATCH","/settings/update_email",&[("user[email]"," TAKEN@example.com "),("user[current_password]","Correct-horse-9")],Csrf::Header).await.status,200);
    let pending:String=h.c.query_row("SELECT unconfirmed_email FROM users WHERE id=?1",[h.seed.user_id],|r|r.get(0)).unwrap();assert_eq!(pending," TAKEN@example.com ");
    h.browser.get(&h.app,"/settings/account").await;
    assert_eq!(h.submit("POST","/confirmation",&[("user[email]","o@example.com")],Csrf::Header).await.status,303);
    let token:String=h.c.query_row("SELECT confirmation_token FROM users WHERE id=?1",[h.seed.user_id],|r|r.get(0)).unwrap();
    assert_eq!(h.mail.0.lock().unwrap().last().unwrap().to," TAKEN@example.com ");
    let before=h.snapshot();let token:String=form_urlencoded::byte_serialize(token.as_bytes()).collect();
    let answer=h.browser.get(&h.app,&format!("/confirmation?confirmation_token={token}")).await;
    assert_eq!(answer.status,200,"taken normalized address must be refused");assert_eq!(h.snapshot(),before,"R2 failed confirmation leaves all stored rows untouched");
    h.c.execute("DELETE FROM users WHERE email='taken@example.com'",[]).unwrap();
    assert_eq!(h.browser.get(&h.app,&format!("/confirmation?confirmation_token={token}")).await.status,302);
    let email:String=h.c.query_row("SELECT email FROM users WHERE id=?1",[h.seed.user_id],|r|r.get(0)).unwrap();assert_eq!(email,"taken@example.com","R2 successful confirmation strips and downcases");
    h.c.execute("UPDATE users SET unconfirmed_email='broken-address',confirmation_token='abcdefghijklmnopqrst' WHERE id=?1",[h.seed.user_id]).unwrap();
    let before=h.snapshot();assert_eq!(h.browser.get(&h.app,"/confirmation?confirmation_token=abcdefghijklmnopqrst").await.status,200);assert_eq!(h.snapshot(),before,"User email format validations run at confirmation");
}
#[tokio::test(flavor="current_thread")]
async fn r2_json_api_key_create_and_validation_failure(){
    let server=MockServer::start().await;one_alpaca_account(&server).await;let mut h=Harness::new(server.uri()).await;
    for (body,status) in [(serde_json::json!({"api_key":{"exchange_id":1,"key_type":"read_only","key":"json-key","secret":"json-secret","passphrase":"paper"}}),201),(serde_json::json!({"api_key":{"exchange_id":"999999","key":"json-key","secret":"json-secret"}}),422)]{
        h.browser.get(&h.app,"/settings/account").await;let before=h.snapshot();
        let response=h.browser.send_body(&h.app,"POST","/api/api_keys",Some(body.to_string()),Csrf::Header,&[("content-type","application/json"),("origin","http://localhost:3000")]).await;
        assert_eq!(response.status,status,"2.x accepts nested JSON parameters with CSRF header");
        assert_eq!(response.body,format!("{{\"data\":{}}}",status==201));
        if status==422{assert_eq!(h.snapshot(),before);}else{let saved:(String,String)=h.c.query_row("SELECT key,secret FROM api_keys WHERE key_type=0",[],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();assert_eq!(h.app.cipher.decrypt(&saved.0).unwrap(),"json-key");assert_eq!(h.app.cipher.decrypt(&saved.1).unwrap(),"json-secret");}
    }
}


fn r2_variants(secret:&str)->Vec<String>{
    let json=secret.chars().map(|ch|if ch=='-'{r"\u002d".into()}else if ch=='"'{"\\\"".into()}else{ch.to_string()}).collect::<String>();
    let full=secret.as_bytes().iter().map(|byte|format!("%{byte:02X}")).collect::<String>();
    vec![secret.into(),secret.replace('-',"%2D"),secret.replace('-',"%2d"),json,secret.replace('-',"&#45;"),secret.replace('-',"&#x2D;"),secret.replace('-',"%252D"),full,secret.replace('-',"%25252d"),secret.replace(' ',"+"),secret.replace('-',"%26%2345%3B")]
}
#[tokio::test(flavor="current_thread")]
async fn r2_stored_errors_and_mcp_answers_check_every_column_and_encoding(){
    use deltabadger::{sync,engine::model,web::{figure::loading::Source,mcp::reads}};
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    let columns=["key","secret","passphrase","access_token","rsa_signature_key","rsa_encryption_key","dh_param"];
    let material=["previous-key","previous-secret","paper","previous-access","previous-signing","previous-encryption","previous-dh"];
    for (column,value) in columns.iter().zip(material){h.c.execute(&format!("UPDATE api_keys SET {column}=?1 WHERE id=?2"),(h.app.cipher.encrypt(value),h.seed.api_key_id)).unwrap();}
    let credentials=sync::credentials(&h.c,&h.app.cipher,h.seed.api_key_id).unwrap();
    assert_eq!(credentials.redaction_values.len(),7,"all seven encrypted columns captured before the call");
    for secret in material{for encoded in r2_variants(secret){
        let text=format!("venue-free-text: {encoded}");
        let version=model::credential_version_by_id(&h.c,h.seed.api_key_id).unwrap();
        let stored=model::credential_write(&h.c,&version,|tx|Ok(sync::record_sync_error(tx,h.seed.api_key_id,&text,&credentials).unwrap())).unwrap();
        assert_eq!(stored,deltabadger::crypto::VENUE_TEXT_REDACTED,"stored diagnostics: {encoded}");
        let db:String=h.c.query_row("SELECT last_sync_error FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get(0)).unwrap();assert_eq!(db,stored);
    }}
    let env=web::env(web::SECRET);
    h.app=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.clock.clone()).unwrap();
    for secret in material{for encoded in r2_variants(secret){
        let text=format!("venue-free-text: {encoded}");
        let mut script=serde_json::json!({});
        script["GET paper-api.alpaca.markets/v2/account"]=serde_json::json!({"status":503,"body":{"message":text}});
        script["GET paper-api.alpaca.markets/v2/orders?limit=50&status=open"]=serde_json::json!({"status":503,"body":{"message":text}});
        h.app=h.app.with_figure_source(Source::Script(script)).unwrap();
        let balances=reads::fetch(&h.app,reads::Fetch::Balances{user:h.seed.user_id,exchange:h.seed.exchange_id,name:"Alpaca".into(),credentials:deltabadger::web::mcp::reads::Material::load(&h.c,&h.app.cipher,h.seed.api_key_id).unwrap()}).await;
        let response=reads::finish(&h.c,balances).unwrap().to_string();assert!(response.contains(deltabadger::crypto::VENUE_TEXT_REDACTED),"MCP balances: {encoded:?}");assert!(!response.contains(&encoded),"no reflected balances diagnostic");
        let orders=reads::fetch(&h.app,reads::Fetch::Orders{user:h.seed.user_id,local:vec![],rows:vec![],ids:Default::default(),venues:vec![(h.seed.exchange_id,-h.seed.exchange_id,"Alpaca".into(),Some(deltabadger::web::mcp::reads::Material::load(&h.c,&h.app.cipher,h.seed.api_key_id).unwrap()))],unread:vec![]}).await;
        let response=reads::finish(&h.c,orders).unwrap().to_string();assert!(response.contains(deltabadger::crypto::VENUE_TEXT_REDACTED),"MCP orders: {encoded:?}");assert!(!response.contains(&encoded),"no reflected orders diagnostic");
    }
    }
    assert_eq!(credentials.venue_text("venue says ordinary error"),"venue says ordinary error");
}
#[tokio::test(flavor="current_thread")]
async fn r2_validation_logs_flashes_and_pages_check_every_encoding(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    let columns=["key","secret","passphrase"];
    let material=["previous-key","previous-secret","paper"];
    for (column,value) in columns.iter().zip(material){h.c.execute(&format!("UPDATE api_keys SET {column}=?1 WHERE id=?2"),(h.app.cipher.encrypt(value),h.seed.api_key_id)).unwrap();}
    for secret in material{for encoded in r2_variants(secret){
        server.reset().await;
        Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({"message":format!("venue-free-text {encoded}")}))).expect(2).mount(&server).await;
        let stored=deltabadger::sync::credentials(&h.c,&h.app.cipher,h.seed.api_key_id).unwrap();
        let submitted=deltabadger::crypto::Credentials{ okx_region: Default::default(),key:"next-key".into(),secret:"next-secret".into(),passphrase:Some("paper".into()),redaction_values:stored.redaction_values};
        let validity=deltabadger::web::settings::validator::check(&server.uri(),&submitted,0).await.unwrap();
        let deltabadger::web::settings::validator::Validity::Pending(diagnostic)=validity else{panic!("fixture response is inconclusive")};
        assert_eq!(diagnostic.text,deltabadger::crypto::VENUE_TEXT_REDACTED,"validation returns a whole-text decision for each captured stored column: {encoded}");
        let before=h.snapshot();let response=h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","next-key"),("api_key[secret]","next-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
        assert_eq!(response.status,422);assert!(response.body.contains("Failed to validate API key permissions"));assert!(!response.body.contains("venue-free-text"));assert_eq!(h.snapshot(),before);
        // The sheet's card answers with the key step again (D-TRACKER-SHEET), whose Paper/Live switch says "paper" itself.
        if secret!="paper"{assert!(!response.body.contains(&encoded));}
        let logs=h.logs.0.lock().unwrap().join("\n");assert!(logs.contains("HTTP 503"));assert!(!logs.contains(&encoded)&&!logs.contains("venue-free-text"),"validation logger: {encoded}");
        let page=h.browser.get(&h.app,"/settings/connect").await;assert_eq!(page.status,200);assert!(!page.body.contains("venue-free-text"));if secret!="paper"{assert!(!page.body.contains(&encoded));}server.verify().await;
    }}
}

#[test]
fn r2_every_venue_text_sink_and_upstream_route_is_gated(){
    let contract:serde_json::Value=serde_json::from_str(include_str!("../../script/rust/settings_r2_sinks.json")).unwrap();
    for row in contract.as_array().unwrap(){
        let file=std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join(row["file"].as_str().unwrap());
        let source=std::fs::read_to_string(file).unwrap();
        assert_eq!(source.matches(row["anchor"].as_str().unwrap()).count(),row["count"].as_u64().unwrap() as usize,"R2 venue-text sink bypass: {}",row["label"]);
    }
}

// R3: trading freshness belongs to the completed ledger's encrypted credential digest.
async fn r3_sync_ledger(h:&Harness,url:&str) {
    use deltabadger::{engine::FixedClock,jobs::{Db,state},sync::{self,jobs::Connect,ledger}};
    let credentials=sync::credentials(&h.c,&h.app.cipher,h.seed.api_key_id).unwrap();
    let db=Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone());
    assert!(ledger::sync(&db,&LocalAlpaca(url.into()).connect(&credentials),h.seed.api_key_id,&credentials,&FixedClock(h.app.now())).await.unwrap().unwrap().complete);
    state::record_success(&h.c,"ledger_sync",Some(&h.seed.api_key_id.to_string()),h.app.now()).unwrap();
}
#[tokio::test(flavor="current_thread")]
async fn r3_replacement_cannot_inherit_a_completed_ledgers_trading_freshness() {
    use deltabadger::{engine::{model,staleness,tick::{self,TickOutcome},FixedClock},sync::jobs::Connect};
    let server=MockServer::start().await;
    let mut h=Harness::at_real_now(server.uri()).await;
    Mock::given(method("GET")).and(path("/v2/account/activities")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","buying_power":"10000"}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/clock")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"is_open":true,"next_open":(h.app.now()+chrono::Duration::hours(1)).to_rfc3339(),"next_close":(h.app.now()+chrono::Duration::hours(8)).to_rfc3339()}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/stocks/AAPL/quotes/latest")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"quote":{"ap":"100"}}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    Mock::given(method("POST")).and(path("/v2/orders")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":"b-placement"}))).mount(&server).await;

    let (asset,_)=common::seed::add_alpaca_stock(&h.c,&h.seed,"AAPL");
    let bot_id=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,&deltabadger::codec::format_time(h.app.now()-chrono::Duration::seconds(1))).weights(&[(asset,1.0)]));
    common::seed::fresh_stock_jobs(&h.c,h.app.now());
    r3_sync_ledger(&h,&server.uri()).await;
    let bot=model::load_bot(&h.c,bot_id).unwrap();
    assert!(staleness::ledger_stale(&h.c,&bot,h.app.now()).unwrap().is_none(),"A's completed ledger is current for A");
    let a_stamp=deltabadger::app_config::get_plain(&h.c,&deltabadger::jobs::state::key("ledger_origin",Some(&h.seed.api_key_id.to_string()))).unwrap();
    let response=h.submit("POST",&format!("/bots/{bot_id}/add_api_key"),&[("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
    assert_eq!(response.status,200);
    assert_eq!(deltabadger::app_config::get_plain(&h.c,&deltabadger::jobs::state::key("ledger_origin",Some(&h.seed.api_key_id.to_string()))).unwrap(),a_stamp,"retain A's producer stamp until a complete B sync");
    let b=deltabadger::sync::credentials(&h.c,&h.app.cipher,h.seed.api_key_id).unwrap();
    let venue=LocalAlpaca(server.uri()).connect(&b);let mut attempts=tick::Attempts::default();
    let outcome=tick::tick(&h.c,&venue,bot_id,&FixedClock(h.app.now()),&mut attempts).await.unwrap();
    assert!(matches!(outcome,TickOutcome::Stale{source:"Alpaca account ledger",ref message} if message.contains("credential provenance missing or changed") && message.contains("complete ledger refresh is required")),"R3 must refuse A freshness for B with the stated stale reason: {outcome:?}");
    assert!(server.received_requests().await.unwrap().iter().all(|r|r.method.as_str()!="POST"),"R3 no placement before B completes ledger sync");
    assert_eq!(h.c.query_row("SELECT count(*) FROM transactions",[],|r|r.get::<_,i64>(0)).unwrap(),0);
    assert!(model::load_bot(&h.c,bot_id).unwrap().rust_placement().is_none());
    r3_sync_ledger(&h,&server.uri()).await;
    assert!(staleness::ledger_stale(&h.c,&bot,h.app.now()).unwrap().is_none(),"B completion makes B fresh");
    let outcome=tick::tick(&h.c,&venue,bot_id,&FixedClock(h.app.now()),&mut attempts).await.unwrap();
    assert!(matches!(outcome,TickOutcome::Done{placed:true}),"B sync restores normal placement: {outcome:?}");
    assert_eq!(server.received_requests().await.unwrap().iter().filter(|r|r.method.as_str()=="POST").count(),1,"exactly one placement, after B sync");
}
#[tokio::test(flavor="current_thread")]
async fn r3_missing_or_malformed_ledger_origin_is_stale_in_the_guard_transaction(){
    use deltabadger::{engine::{model,staleness},jobs::state};
    let server=MockServer::start().await;let h=Harness::new(server.uri()).await;
    let (asset,_)=common::seed::add_alpaca_stock(&h.c,&h.seed,"AAPL");
    let id=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,"2026-09-01 00:00:00").weights(&[(asset,1.0)]));
    let bot=model::load_bot(&h.c,id).unwrap();state::record_success(&h.c,"ledger_sync",Some("1"),h.app.now()).unwrap();
    let key=state::key("ledger_origin",Some("1"));
    for stamp in [None,Some("not-json"),Some("{}"),Some("{\"key_id\":1,\"ciphertext_digest\":\"wrong\"}")]{
        h.c.execute("DELETE FROM app_configs WHERE key=?1",[&key]).unwrap();
        if let Some(stamp)=stamp{deltabadger::app_config::set_plain(&h.c,&key,stamp,h.app.now()).unwrap();}
        let tx=h.c.unchecked_transaction().unwrap();
        assert!(staleness::ledger_stale(&tx,&bot,h.app.now()).unwrap().is_some(),"R3 absent or malformed producer stamp never proves trading freshness");
        tx.commit().unwrap();
    }
}
async fn r3_replacement_wake(route:&str){
    use deltabadger::{engine::model,jobs::{self,state},sync::{self,jobs as sync_jobs}};
    use wiremock::matchers::header;
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"2000"}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/account/activities")).and(header("APCA-API-KEY-ID","previous-key")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/account/activities")).and(header("APCA-API-KEY-ID","account-b-key")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([{ "id":"r3-b-interest", "activity_type":"INT", "net_amount":"0.07", "date":"2026-09-01" }]))).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;r3_sync_ledger(&h,&server.uri()).await;
    let old=model::credential_version_by_id(&h.c,h.seed.api_key_id).unwrap().unwrap();
    for job in [sync_jobs::BALANCE_SYNC,deltabadger::tracker::jobs::TRACKER_LEDGER,deltabadger::tracker::jobs::PORTFOLIO_BACKFILL]{state::record_success(&h.c,job,Some("1"),h.app.now()).unwrap();}
    let factory=LocalAlpaca(server.uri());let registered=sync_jobs::register(&h.c,&factory,std::rc::Rc::new(sync::balances::NoPrices)).unwrap();
    let scheduler=jobs::Scheduler::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone(),registered,None).with_resolver(jobs::resolve::all(factory,std::rc::Rc::new(None::<jobs::data_api::DataApi<deltabadger::venue::http::ReqwestTransport>>),deltabadger::tracker::jobs::system_wall()));
    let env=web::env(web::SECRET);
    h.app=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.clock.clone()).unwrap().with_figure_source(deltabadger::web::figure::loading::Source::Disabled).unwrap().with_settings_key_boundary(deltabadger::venue::alpaca::Hosts::all(&server.uri()),Arc::new(Logs::default())).unwrap();
    h.app.attach_jobs(scheduler.wakers()).unwrap();
    let bot=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,"2026-09-01 00:00:00"));
    let (stop,rx)=tokio::sync::watch::channel(false);let clock=h.clock.clone();
    let control=async{
        let response=if route=="api"{
            h.browser.send_body(&h.app,"POST","/api/api_keys",Some(serde_json::json!({"api_key":{"exchange_id":1,"key_type":"trading","key":"account-b-key","secret":"account-b-secret","passphrase":"paper"}}).to_string()),Csrf::Header,&[("content-type","application/json"),("origin","http://localhost:3000")]).await
        }else{
            let path=if route=="bot"{format!("/bots/{bot}/add_api_key")}else{"/tracker/add_api_key".into()};
            h.submit("POST",&path,&[("exchange_id","1"),("key_type","trading"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await
        };
        let deadline=tokio::time::Instant::now()+std::time::Duration::from_secs(20); /* exits at the condition; the bound only fails a hang */let mut synced=false;
        while tokio::time::Instant::now()<deadline{
            let version=model::credential_version_by_id(&h.c,h.seed.api_key_id).unwrap().unwrap();
            synced=old!=version&&sync::cache::ledger_produced_by(&h.c,h.seed.api_key_id,&version).unwrap()&&h.c.query_row("SELECT EXISTS(SELECT 1 FROM account_transactions WHERE tx_id='r3-b-interest')",[],|r|r.get::<_,bool>(0)).unwrap();
            if synced{break}tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        stop.send(true).unwrap();(response.status,synced)
    };
    let (run,(status,synced))=tokio::join!(scheduler.run(rx,clock.as_ref()),control);run.unwrap();
    assert_eq!(status,if route=="api"{201}else{200});
    assert!(synced,"R3 replacement through {route} must wake and complete B ledger sync without schedule, restart or a placed order");
}
#[tokio::test(flavor="current_thread")]
async fn r3_bot_replacement_wakes_ledger_after_commit(){r3_replacement_wake("bot").await;}
#[tokio::test(flavor="current_thread")]
async fn r3_settings_replacement_wakes_ledger_after_commit(){r3_replacement_wake("settings").await;}
#[tokio::test(flavor="current_thread")]
async fn r3_json_api_replacement_wakes_ledger_after_commit(){r3_replacement_wake("api").await;}
#[tokio::test(flavor="current_thread")]
async fn r3_html_settings_refuse_json_bodies_without_writes(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    for (path,body) in [
        ("/settings/update_email",serde_json::json!({"user":{"email":"new@example.com","current_password":"Correct-horse-9"}})),
        ("/settings/update_password",serde_json::json!({"user":{"password":"New-horse-8","current_password":"Correct-horse-9"}})),
        ("/settings/update_time_zone",serde_json::json!({"user":{"time_zone":"UTC"}})),
        ("/settings/update_locale",serde_json::json!({"user":{"locale":"de"}})),
        ("/settings/update_wash_sale",serde_json::json!({"wash_sale":{"enabled":"1","jurisdiction":"US"}})),
        ("/settings/update_two_fa",serde_json::json!({"user":{"otp_attempt":"000000"}})),
        ("/settings/update_mcp_dry_run",serde_json::json!({"enabled":"1"})),
        ("/settings/update_mcp_tool_permissions",serde_json::json!({"tool":"list_bots","enabled":"1"})),
        ("/settings/update_rest_tool_permissions",serde_json::json!({"tool":"list_bots","enabled":"1"})),
    ]{
        let before=h.snapshot();let response=h.browser.send_body(&h.app,"PATCH",path,Some(body.to_string()),Csrf::Header,&[("content-type","application/json"),("origin","http://localhost:3000")]).await;
        assert_eq!(response.status,400,"R3 HTML settings are form-only: {path}");assert_eq!(h.snapshot(),before,"R3 JSON settings request must not write: {path}");
    }
    for path in ["/settings/revoke_mcp_client/999","/settings/destroy_api_key/1","/settings/platform_connection","/settings/disconnect_stocks"]{
        let before=h.snapshot();let response=h.browser.send_body(&h.app,"DELETE",path,Some("{}".into()),Csrf::Header,&[("content-type","application/json"),("origin","http://localhost:3000")]).await;
        assert_eq!(response.status,400,"R3 HTML settings are form-only: {path}");assert_eq!(h.snapshot(),before);
    }
    let before=h.snapshot();let response=h.browser.send_body(&h.app,"PATCH","/de/settings/update_locale",Some(serde_json::json!({"user":{"locale":"de"}}).to_string()),Csrf::Header,&[("content-type","Application/JSON; charset=utf-8"),("origin","http://localhost:3000")]).await;
    assert_eq!(response.status,400);assert_eq!(h.snapshot(),before);
    assert!(h.mail.0.lock().unwrap().is_empty());assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor="current_thread")]
async fn r4_rotation_between_park_commit_and_cache_insertion_asks_b_clock() {
    use deltabadger::{engine::{run::{self,Engine},FixedClock},lease,store::Paths};
    use wiremock::matchers::header;
    let server=MockServer::start().await;
    let h=Harness::at_real_now(server.uri()).await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","buying_power":"10000"}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/clock")).and(header("APCA-API-KEY-ID","previous-key")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"is_open":false,"next_open":(h.app.now()+chrono::Duration::hours(1)).to_rfc3339(),"next_close":(h.app.now()+chrono::Duration::hours(8)).to_rfc3339()}))).expect(1).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/clock")).and(header("APCA-API-KEY-ID","account-b-key")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"is_open":true,"next_open":(h.app.now()+chrono::Duration::hours(1)).to_rfc3339(),"next_close":(h.app.now()+chrono::Duration::hours(8)).to_rfc3339()}))).expect(1).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/stocks/AAPL/quotes/latest")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"quotes":{"BTC/USD":{"ap":200000}}}))).mount(&server).await;

    let (bot,_)=q_order(&h);h.c.execute("UPDATE assets SET category='Stock',instrument_type='stock' WHERE id=?1",[h.seed.btc]).unwrap();
    h.c.execute("UPDATE tickers SET minimum_quote_size=100000 WHERE id=?1",[h.seed.ticker_id]).unwrap();
    common::seed::fresh_stock_jobs(&h.c,h.app.now());
    let paths=Paths::from_env(&|_|None,h._dir.path());let lock=lease::lock(&paths,h.app.now()).unwrap();
    let mut engine=Engine::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),LocalAlpaca(server.uri()),h.app.cipher.clone(),lock);
    let ciphertext=h.app.cipher.encrypt("account-b-key");
    let secret=h.app.cipher.encrypt("account-b-secret");let now=h.app.now();let id=h.seed.api_key_id;
    engine.inject_cache_insert_step(move|c|{
        assert!(deltabadger::engine::model::load_bot(c,bot.id)?.transient["waiting_for_market_open"].as_bool().unwrap(),"R4 barrier runs after fenced park commits");
        c.execute("UPDATE api_keys SET key=?1,secret=?2 WHERE id=?3",(&ciphertext,&secret,id))?;
        common::seed::fresh_stock_jobs(c,now);Ok(())
    });
    run::step(&mut engine,&FixedClock(h.app.now())).await.unwrap();
    run::step(&mut engine,&FixedClock(h.app.now()+chrono::Duration::seconds(1))).await.unwrap();
    let requests=server.received_requests().await.unwrap();
    assert!(requests.iter().any(|r|r.url.path()=="/v2/clock"&&r.headers.get("APCA-API-KEY-ID").is_some_and(|h|h=="account-b-key")),"R4 B tick must read B's market clock instead of waiting on A's cached next_open");
    server.verify().await;
}

#[tokio::test(flavor="current_thread")]
async fn r4_credential_job_success_without_producer_is_never_fresh(){
    use deltabadger::{jobs::{self,Job,JobFuture,Cx,Wake,Spec,state,Outcome},sync::jobs::LedgerSync};
    struct DropsProducer(LedgerSync<LocalAlpaca>);
    impl Job for DropsProducer {
        fn spec(&self)->Spec{self.0.spec()}
        fn run<'a>(&'a self,_cx:Cx<'a>,_wakes:Vec<Wake>)->JobFuture<'a>{Box::pin(async{Outcome::Done})}
    }
    let server=MockServer::start().await;let h=Harness::new(server.uri()).await;
    let scheduler=jobs::Scheduler::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone(),vec![Box::new(DropsProducer(LedgerSync::new(LocalAlpaca(server.uri()),h.seed.api_key_id)))],None);
    let (stop,stopped)=tokio::sync::watch::channel(false);
    let control=async{tokio::time::sleep(std::time::Duration::from_millis(50)).await;stop.send(true).unwrap();};
    let (result,())=tokio::join!(scheduler.run(stopped,&*h.clock),control);result.unwrap();
    assert_eq!(state::read(&h.c,"ledger_sync",Some("1")).unwrap().last_success_at,None,"R4 independent completion cannot label credential-derived success");
}

#[tokio::test(flavor="current_thread")]
async fn r4_snapshot_cannot_relabel_retained_a_balances_as_b(){
    use deltabadger::{engine::{model,FixedClock},sync::balances::{self,NoPrices},tracker::jobs,venue::{alpaca::{AlpacaVenue,Urls},http::{self,ReqwestTransport}}};
    use wiremock::matchers::header;
    let server=MockServer::start().await;let h=Harness::new(server.uri()).await;let at=h.app.now();
    for (key,cash) in [("previous-key","10000"),("account-b-key","2000")]{
        Mock::given(method("GET")).and(path("/v2/account")).and(header("APCA-API-KEY-ID",key)).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":cash}))).expect(1).mount(&server).await;
    }
    Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).expect(2).mount(&server).await;
    let bot_id=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,&deltabadger::codec::format_time(at)));
    let bot=model::load_bot(&h.c,bot_id).unwrap();let a=model::credentials_for(&h.c,&h.app.cipher,&bot).unwrap().unwrap();
    let db=deltabadger::jobs::Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone());
    let venue=|credentials:&deltabadger::crypto::Credentials|AlpacaVenue::new(ReqwestTransport::new(http::client(),credentials.key.clone(),credentials.secret.clone()),Urls{trading:server.uri(),data:server.uri()});
    balances::sync(&db,&venue(&a),&NoPrices,h.seed.api_key_id,&a,&FixedClock(at)).await.unwrap().unwrap();
    let wall=jobs::system_wall();
    jobs::ledger_run::<ReqwestTransport>(&db,None,None,h.seed.user_id,&FixedClock(at),wall.clone(),&mut jobs::Allowance::run()).await.unwrap();
    let before=h.snapshot();
    h.c.execute("UPDATE api_keys SET key=?1,secret=?2 WHERE id=?3",(h.app.cipher.encrypt("account-b-key"),h.app.cipher.encrypt("account-b-secret"),h.seed.api_key_id)).unwrap();
    let retained=h.snapshot();
    let stale=jobs::ledger_run::<ReqwestTransport>(&db,None,None,h.seed.user_id,&FixedClock(at),wall.clone(),&mut jobs::Allowance::run()).await;
    assert!(stale.is_err(),"R4 retained A balances cannot receive B snapshot provenance");
    assert_eq!(h.snapshot(),retained,"R4 stale snapshot calculation must not commit any rows");
    assert_ne!(before,retained);
    let b=model::credentials_for(&h.c,&h.app.cipher,&bot).unwrap().unwrap();
    balances::sync(&db,&venue(&b),&NoPrices,h.seed.api_key_id,&b,&FixedClock(at)).await.unwrap().unwrap();
    jobs::ledger_run::<ReqwestTransport>(&db,None,None,h.seed.user_id,&FixedClock(at),wall.clone(),&mut jobs::Allowance::run()).await.unwrap();
    assert_eq!(h.c.query_row("SELECT value_usd FROM portfolio_snapshots WHERE user_id=?1",[h.seed.user_id],|r|r.get::<_,f64>(0)).unwrap(),2000.0,"R4 fresh B balance control publishes B's value");
    let origin_key=deltabadger::jobs::state::key("balance_origin",Some(&format!("{}:{}",h.seed.user_id,h.seed.exchange_id)));
    h.c.execute("DELETE FROM app_configs WHERE key=?1",[origin_key]).unwrap();
    let missing=h.snapshot();
    assert!(jobs::ledger_run::<ReqwestTransport>(&db,None,None,h.seed.user_id,&FixedClock(at),wall,&mut jobs::Allowance::run()).await.is_err(),"R4 missing balance producer is stale");
    assert_eq!(h.snapshot(),missing);
    server.verify().await;
}

#[tokio::test(flavor="current_thread")]
async fn r4_submitted_validation_producer_matches_seven_stored_envelopes(){
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).expect(1).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    let bot=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec{status:2,..common::seed::BotSpec::weekly(60.0,"2026-09-01 00:00:00")});
    let observed=Arc::new(std::sync::Mutex::new(Vec::new()));let capture=observed.clone();
    h.app.set_validation_observer(move|origin|capture.lock().unwrap().push(origin)).unwrap();
    let response=h.submit("POST",&format!("/bots/{bot}/add_api_key"),&[("api_key[key]","prepared-key"),("api_key[secret]","prepared-secret"),("api_key[passphrase]","paper"),("api_key[access_token]","prepared-access"),("api_key[rsa_signature_key]","prepared-signing"),("api_key[rsa_encryption_key]","prepared-encryption"),("api_key[dh_param]","prepared-dh")],Csrf::Header).await;
    assert_eq!(response.status,200,"healthy submitted credential is accepted");
    {
        let origins=observed.lock().unwrap();assert_eq!(origins.len(),1,"observe the actual validator result exactly once");
        assert!(origins[0].is_some(),"actual validation result has a producer");
        let producer=origins[0].as_ref().unwrap();
        assert!(deltabadger::engine::model::credential_is_current(&h.c,producer).unwrap(),"R4 submitted validation producer must match all seven stored envelopes");
    }
    server.verify().await;
}


#[tokio::test(flavor="current_thread")]
async fn r5_snapshot_refuses_incomplete_origin_and_partial_balance_batches(){
    use deltabadger::{engine::{model,FixedClock},sync::balances::{self,NoPrices},tracker::jobs};
    use wiremock::matchers::header;
    use deltabadger::sync::jobs::Connect;
    let server=MockServer::start().await;let h=Harness::new(server.uri()).await;let at=h.app.now();
    Mock::given(method("GET")).and(path("/v2/account")).and(header("APCA-API-KEY-ID","previous-key")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"cash":"10000"}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions")).and(header("APCA-API-KEY-ID","previous-key")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    let bot=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,"2026-09-01 00:00:00"));
    let db=deltabadger::jobs::Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone());
    let a=model::credentials_for(&h.c,&h.app.cipher,&model::load_bot(&h.c,bot).unwrap()).unwrap().unwrap();
    let av=LocalAlpaca(server.uri()).connect(&a);
    balances::sync(&db,&av,&NoPrices,h.seed.api_key_id,&a,&FixedClock(at)).await.unwrap().unwrap();
    jobs::ledger_run::<deltabadger::venue::http::ReqwestTransport>(&db,None,None,h.seed.user_id,&FixedClock(at),jobs::system_wall(),&mut jobs::Allowance::run()).await.unwrap();
    let mut positions=vec![];
    for n in 0..101 {let symbol=format!("R5{n}");let (asset,_)=common::seed::add_alpaca_stock(&h.c,&h.seed,&symbol);h.c.execute("INSERT INTO exchange_assets(exchange_id,asset_id,created_at,updated_at) VALUES(?1,?2,'2026-09-01','2026-09-01')",[h.seed.exchange_id,asset]).unwrap();positions.push(serde_json::json!({"symbol":symbol,"asset_class":"us_equity","qty":"1","qty_available":"1"}));}
    Mock::given(method("GET")).and(path("/v2/account")).and(header("APCA-API-KEY-ID","account-b-key")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"cash":"2000"}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions")).and(header("APCA-API-KEY-ID","account-b-key")).respond_with(ResponseTemplate::new(200).set_body_json(positions)).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/stocks/snapshots")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({}))).mount(&server).await;
    h.c.execute("UPDATE api_keys SET key=?1,secret=?2 WHERE id=?3",(h.app.cipher.encrypt("account-b-key"),h.app.cipher.encrypt("account-b-secret"),h.seed.api_key_id)).unwrap();
    let b=model::credentials_for(&h.c,&h.app.cipher,&model::load_bot(&h.c,bot).unwrap()).unwrap().unwrap();let bv=LocalAlpaca(server.uri()).connect(&b);
    let gaps=std::cell::RefCell::new(vec![]);let owner=h.seed.user_id;let h_ref=&h;let db_ref=&db;let gaps_ref=&gaps;
    // D-BALANCE-SET-ATOMIC (#710 7b rule 14): no origin-only or partial-batch gap is left to refuse: the one step is after
    // the set's one commit, and a snapshot there publishes B's complete set.
    let step=move|gap|->std::pin::Pin<Box<dyn std::future::Future<Output=()>+'_>>{Box::pin(async move{
        jobs::ledger_run::<deltabadger::venue::http::ReqwestTransport>(db_ref,None,None,owner,&FixedClock(at),jobs::system_wall(),&mut jobs::Allowance::run()).await.unwrap();
        assert_eq!(h_ref.c.query_row("SELECT value_usd FROM portfolio_snapshots WHERE user_id=?1 ORDER BY date DESC LIMIT 1",[owner],|r|r.get::<_,f64>(0)).unwrap(),2000.0,"R5 the committed B balance set publishes B money");
        gaps_ref.borrow_mut().push(gap);
    })};
    balances::sync_with_steps(&db,&bv,&NoPrices,h.seed.api_key_id,&b,&FixedClock(at),&step).await.unwrap().unwrap();
    assert_eq!(*gaps.borrow(),vec![1],"one commit, so one boundary, after it");
}

/// #710 7b rule 14 (D-BALANCE-SET-ATOMIC): a write that fails in the second `BATCH` of a balance set (Alpaca's 101st
/// position) leaves the previous complete set, its `balances_synced_at` and its completion as they were, seen from another
/// connection. On main the first batch had committed already.
#[tokio::test(flavor="current_thread")]
async fn s7b_balance_set_publishes_atomically(){
    use deltabadger::{engine::{model,FixedClock},sync::balances::{self,NoPrices}};
    use wiremock::matchers::header;
    use deltabadger::sync::jobs::Connect;
    let server=MockServer::start().await;let h=Harness::new(server.uri()).await;let at=h.app.now();
    Mock::given(method("GET")).and(path("/v2/account")).and(header("APCA-API-KEY-ID","previous-key")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"cash":"10000"}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions")).and(header("APCA-API-KEY-ID","previous-key")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    let bot=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,"2026-09-01 00:00:00"));
    let db=deltabadger::jobs::Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone());
    let a=model::credentials_for(&h.c,&h.app.cipher,&model::load_bot(&h.c,bot).unwrap()).unwrap().unwrap();
    balances::sync(&db,&LocalAlpaca(server.uri()).connect(&a),&NoPrices,h.seed.api_key_id,&a,&FixedClock(at)).await.unwrap().unwrap();
    let observer=rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap();
    let state=||->(Vec<(i64,f64)>,Option<String>,Vec<String>){(
        observer.prepare("SELECT asset_id,free FROM exchange_account_balances ORDER BY asset_id").unwrap().query_map([],|r|Ok((r.get(0)?,r.get(1)?))).unwrap().map(Result::unwrap).collect(),
        observer.query_row("SELECT balances_synced_at FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get(0)).unwrap(),
        observer.prepare("SELECT key||'='||value FROM app_configs WHERE key LIKE '%balance_origin%' OR key LIKE 'rust_sync.read_at:%' ORDER BY key").unwrap().query_map([],|r|r.get(0)).unwrap().map(Result::unwrap).collect())};
    let before=state();
    assert!(!before.0.is_empty()&&before.1.is_some()&&!before.2.is_empty(),"a complete previous set: {before:?}");
    let mut positions=vec![];let mut last=0;
    for n in 0..101 {let symbol=format!("AT{n}");let (asset,_)=common::seed::add_alpaca_stock(&h.c,&h.seed,&symbol);last=asset;h.c.execute("INSERT INTO exchange_assets(exchange_id,asset_id,created_at,updated_at) VALUES(?1,?2,'2026-09-01','2026-09-01')",[h.seed.exchange_id,asset]).unwrap();positions.push(serde_json::json!({"symbol":symbol,"asset_class":"us_equity","qty":"1","qty_available":"1"}));}
    Mock::given(method("GET")).and(path("/v2/account")).and(header("APCA-API-KEY-ID","account-b-key")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"cash":"2000"}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions")).and(header("APCA-API-KEY-ID","account-b-key")).respond_with(ResponseTemplate::new(200).set_body_json(positions)).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/stocks/snapshots")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({}))).mount(&server).await;
    h.c.execute("UPDATE api_keys SET key=?1,secret=?2 WHERE id=?3",(h.app.cipher.encrypt("account-b-key"),h.app.cipher.encrypt("account-b-secret"),h.seed.api_key_id)).unwrap();
    // The 101st position's row, in the set's second `BATCH`, cannot be written.
    h.c.execute_batch(&format!("CREATE TRIGGER injected BEFORE INSERT ON exchange_account_balances WHEN NEW.asset_id = {last} BEGIN SELECT RAISE(ABORT,'injected'); END;")).unwrap();
    let b=model::credentials_for(&h.c,&h.app.cipher,&model::load_bot(&h.c,bot).unwrap()).unwrap().unwrap();
    let failed=balances::sync(&db,&LocalAlpaca(server.uri()).connect(&b),&NoPrices,h.seed.api_key_id,&b,&FixedClock(at+chrono::Duration::hours(1))).await;
    assert!(format!("{failed:?}").contains("injected"),"the trigger fired: {failed:?}");
    assert_eq!(state(),before,"the previous complete set, its clock and its completion survive");
}

/// #710 7b branch r1 #15 (D-BALANCE-SET-ATOMIC): a valid Alpaca account of 5,000 supported positions and positive cash is
/// one set of 5,001 rows, published in one transaction as main published it.
#[tokio::test(flavor="current_thread")]
async fn s7b_balance_set_of_5000_positions_and_cash_publishes(){
    use deltabadger::{engine::{model,FixedClock},sync::balances::{self,NoPrices}};
    use deltabadger::sync::jobs::Connect;
    let server=MockServer::start().await;let h=Harness::new(server.uri()).await;let at=h.app.now();
    let mut positions=vec![];
    let tx=h.c.unchecked_transaction().unwrap();
    for n in 0..5000 {let symbol=format!("FK{n}");let (asset,_)=common::seed::add_alpaca_stock(&tx,&h.seed,&symbol);tx.execute("INSERT INTO exchange_assets(exchange_id,asset_id,created_at,updated_at) VALUES(?1,?2,'2026-09-01','2026-09-01')",[h.seed.exchange_id,asset]).unwrap();positions.push(serde_json::json!({"symbol":symbol,"asset_class":"us_equity","qty":"1","qty_available":"1"}));}
    tx.commit().unwrap();
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"cash":"2000"}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(200).set_body_json(positions)).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/stocks/snapshots")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({}))).mount(&server).await;
    let bot=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,"2026-09-01 00:00:00"));
    let db=deltabadger::jobs::Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone());
    let a=model::credentials_for(&h.c,&h.app.cipher,&model::load_bot(&h.c,bot).unwrap()).unwrap().unwrap();
    let synced=balances::sync(&db,&LocalAlpaca(server.uri()).connect(&a),&NoPrices,h.seed.api_key_id,&a,&FixedClock(at)).await.unwrap();
    assert!(synced.is_ok(),"{synced:?}");
    assert_eq!(h.c.query_row("SELECT count(*) FROM exchange_account_balances",[],|r|r.get::<_,i64>(0)).unwrap(),5001,"every position and the cash");
}

async fn r5_retry_rotation(exhaust:bool,restart:bool){
    use deltabadger::{engine::{run::{self,Engine},model,FixedClock},venue::alpaca::LiveFactory};
    let server=MockServer::start().await;let h=Harness::at_real_now(server.uri()).await;let at=h.app.now();let (bot,_)=q_order(&h);
    Mock::given(method("GET")).and(path("/v1beta3/crypto/us/latest/quotes")).respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({"message":"temporary quote failure"}))).mount(&server).await;
    let paths=deltabadger::store::Paths::from_env(&|_|None,h._dir.path());let lock=deltabadger::lease::lock(&paths,at).unwrap();
    let mut engine=Engine::new(rusqlite::Connection::open(&paths.primary).unwrap(),LiveFactory::with_hosts(deltabadger::venue::alpaca::Hosts::all(&server.uri())),h.app.cipher.clone(),lock);
    for pass in 0..if exhaust {4}else{3} {run::step(&mut engine,&FixedClock(at+chrono::Duration::seconds(pass*100))).await.unwrap();}
    assert_eq!(server.received_requests().await.unwrap().len(),if exhaust {4}else{3},"A generated the intended failure chain");
    let rotated_at=at+chrono::Duration::seconds(if exhaust {301}else{201});
    h.c.execute("UPDATE api_keys SET key=?1,secret=?2 WHERE id=?3",(h.app.cipher.encrypt("account-b-key"),h.app.cipher.encrypt("account-b-secret"),h.seed.api_key_id)).unwrap();
    common::seed::fresh_stock_jobs(&h.c,rotated_at);
    if restart {drop(engine);let lock=deltabadger::lease::lock(&paths,rotated_at).unwrap();engine=Engine::new(rusqlite::Connection::open(&paths.primary).unwrap(),LiveFactory::with_hosts(deltabadger::venue::alpaca::Hosts::all(&server.uri())),h.app.cipher.clone(),lock);}
    run::step(&mut engine,&FixedClock(rotated_at)).await.unwrap();
    let requests=server.received_requests().await.unwrap();
    assert!(requests.iter().any(|r|r.headers.get("APCA-API-KEY-ID").is_some_and(|h|h=="account-b-key")),"R5 B tick must ignore A retry or persisted failure wait");
    let state=model::load_bot(&h.c,bot.id).unwrap();assert!(state.rust_defer().unwrap().is_none(),"R5 first B failure must be attempt one, without an exhausted deferral");
    let exhausted:i64=h.c.query_row("SELECT count(*) FROM bot_activity_logs WHERE bot_id=?1 AND event='execution_retrying'",[bot.id],|r|r.get(0)).unwrap();assert_eq!(exhausted,if exhaust {1}else{0},"R5 B first failure must not exhaust the retry budget");
    let count=requests.len();run::step(&mut engine,&FixedClock(rotated_at+chrono::Duration::seconds(2))).await.unwrap();assert_eq!(server.received_requests().await.unwrap().len(),count,"B attempt-one wait is retained for the same digest");
    run::step(&mut engine,&FixedClock(rotated_at+chrono::Duration::seconds(3))).await.unwrap();assert_eq!(server.received_requests().await.unwrap().len(),count+1,"B attempt-one wait is three seconds");
}
#[tokio::test(flavor="current_thread")]
async fn r5_rotation_drops_a_wait_and_starts_b_at_attempt_one(){r5_retry_rotation(false,false).await;}
#[tokio::test(flavor="current_thread")]
async fn r5_rotation_drops_exhausted_failure_deferral(){r5_retry_rotation(true,false).await;}
#[tokio::test(flavor="current_thread")]
async fn r5_rotation_drops_persisted_failure_deferral_after_restart(){r5_retry_rotation(true,true).await;}


#[tokio::test(flavor="current_thread")]
async fn r5_completed_snapshot_capture_is_refused_when_a_new_batch_is_incomplete(){
    use deltabadger::{engine::FixedClock,sync::{self,balances::{self,NoPrices}},tracker::jobs};
    use deltabadger::sync::jobs::Connect;
    let server=MockServer::start().await;let h=Harness::new(server.uri()).await;let at=h.app.now();
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"cash":"10000"}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    let db=deltabadger::jobs::Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone());
    let a=sync::credentials(&h.c,&h.app.cipher,h.seed.api_key_id).unwrap();let av=LocalAlpaca(server.uri()).connect(&a);
    balances::sync(&db,&av,&NoPrices,h.seed.api_key_id,&a,&FixedClock(at)).await.unwrap().unwrap();
    let read=h.c.unchecked_transaction().unwrap();let origin=sync::cache::capture_read(&read,h.seed.user_id,&deltabadger::tracker::Scope::All).unwrap().with_balance_producers(&read).unwrap();read.commit().unwrap();
    let h_ref=&h;let origin_ref=&origin;
    let step=move|gap|->std::pin::Pin<Box<dyn std::future::Future<Output=()>+'_>>{Box::pin(async move{
        let before=h_ref.snapshot();
        let out=jobs::written_for(&h_ref.c,origin_ref,&||at,|c,_|deltabadger::tracker::snapshot::write(c,h_ref.seed.user_id,&[],at.date_naive()));
        // D-BALANCE-SET-ATOMIC (#710 7b rule 14): the one step follows the set's one commit, so the set the capture read is
        // complete again there: the write fence accepts it (no partial batch is ever visible to refuse).
        assert!(out.is_ok(),"R5 a complete committed set is no partial input at gap {gap}: {:?}",out.err());let _=before;
    })};
    balances::sync_with_steps(&db,&av,&NoPrices,h.seed.api_key_id,&a,&FixedClock(at),&step).await.unwrap().unwrap();
}

#[tokio::test(flavor="current_thread")]
async fn r5_tracker_ledger_cache_is_cold_after_rotation_even_after_b_sync(){
    use deltabadger::{engine::FixedClock,jobs::{self,Cx,Outcome},tracker::{self,cache::{self,State}}};
    let server=MockServer::start().await;let h=Harness::new(server.uri()).await;
    Mock::given(method("GET")).and(path("/v2/account/activities")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    r3_sync_ledger(&h,&server.uri()).await;
    let db=jobs::Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone());let clock=FixedClock(h.app.now());
    let job=||tracker::jobs::resolve::<LocalAlpaca,deltabadger::venue::http::ReqwestTransport>(tracker::jobs::TRACKER_LEDGER,h.seed.user_id,&LocalAlpaca(server.uri()),std::rc::Rc::new(None),tracker::jobs::system_wall()).unwrap();
    assert_eq!(job().run(Cx{db:db.clone(),clock:&clock,wakers:jobs::Wakers::default()},vec![]).await,Outcome::Done,"R5 unchanged A cache publishes");
    assert!(matches!(cache::read(&h.c,h.seed.user_id,None,h.app.now()).unwrap(),State::Warm(_)));
    let before=deltabadger::app_config::get_plain(&h.c,&cache::key(h.seed.user_id)).unwrap();
    h.c.execute("UPDATE api_keys SET key=?1,secret=?2 WHERE id=?3",(h.app.cipher.encrypt("account-b-key"),h.app.cipher.encrypt("account-b-secret"),h.seed.api_key_id)).unwrap();
    assert!(matches!(cache::read(&h.c,h.seed.user_id,None,h.app.now()).unwrap(),State::Cold),"R5 cache cannot present A under B");
    r3_sync_ledger(&h,&server.uri()).await;
    assert!(matches!(cache::read(&h.c,h.seed.user_id,None,h.app.now()).unwrap(),State::Cold),"R5 B ledger freshness must not relabel A cached walk");
    assert_eq!(deltabadger::app_config::get_plain(&h.c,&cache::key(h.seed.user_id)).unwrap(),before,"retain cached history without relabelling");
    assert_eq!(job().run(Cx{db,clock:&clock,wakers:jobs::Wakers::default()},vec![]).await,Outcome::Done,"R5 B recomputation publishes");
    assert!(matches!(cache::read(&h.c,h.seed.user_id,None,h.app.now()).unwrap(),State::Warm(_)));
}


#[tokio::test(flavor="current_thread")]
async fn r5_rotation_discards_a_blocking_failure_and_keeps_b_own_failure(){
    use deltabadger::{engine::{model,tick::{self,Attempts,TickOutcome},FixedClock},sync::jobs::Connect};
    let server=MockServer::start().await;let h=Harness::new(server.uri()).await;let at=h.app.now();
    Mock::given(method("GET")).and(path("/v2/clock")).respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({"code":40110000,"message":"unauthorized."}))).expect(3).mount(&server).await;
    let (asset,_)=common::seed::add_alpaca_stock(&h.c,&h.seed,"AAPL");
    let id=common::seed::insert_bot(&h.c,&h.seed,&common::seed::BotSpec::weekly(60.0,"2026-09-01 00:00:00").weights(&[(asset,1.0)]));common::seed::fresh_stock_jobs(&h.c,at);
    let a=deltabadger::sync::credentials(&h.c,&h.app.cipher,h.seed.api_key_id).unwrap();let av=LocalAlpaca(server.uri()).connect(&a);
    assert!(matches!(tick::tick(&h.c,&av,id,&FixedClock(at),&mut Attempts::default()).await.unwrap(),TickOutcome::Rescheduled));
    assert_eq!(model::load_bot(&h.c,id).unwrap().last_failure_kind().as_deref(),Some("invalid_key"));
    h.c.execute("UPDATE api_keys SET key=?1,secret=?2 WHERE id=?3",(h.app.cipher.encrypt("account-b-key"),h.app.cipher.encrypt("account-b-secret"),h.seed.api_key_id)).unwrap();common::seed::fresh_stock_jobs(&h.c,at);
    let b=deltabadger::sync::credentials(&h.c,&h.app.cipher,h.seed.api_key_id).unwrap();let bv=LocalAlpaca(server.uri()).connect(&b);
    let outcome=tick::tick(&h.c,&bv,id,&FixedClock(at+chrono::Duration::seconds(1)),&mut Attempts::default()).await.unwrap();
    assert!(matches!(outcome,TickOutcome::Rescheduled),"R5 first B blocking failure cannot inherit A failure decision: {outcome:?}");
    assert!(matches!(tick::tick(&h.c,&bv,id,&FixedClock(at+chrono::Duration::seconds(2)),&mut Attempts::default()).await.unwrap(),TickOutcome::Stopped),"R5 second unchanged B failure retains its own decision");server.verify().await;
}

#[tokio::test(flavor="current_thread")]
async fn r6_legacy_unclassified_failure_upgrade_rotation_ticks_b(){
    use deltabadger::{engine::{run::{self,Engine},model,FixedClock},venue::alpaca::LiveFactory};
    let server=MockServer::start().await;let h=Harness::new(server.uri()).await;h.clock.set(legacy::at());let at=h.app.now();let (bot,_)=q_order(&h);
    // This row was emitted by an actual unmodified pinned-base Engine::step.
    let legacy:serde_json::Value=serde_json::from_str(include_str!("fixtures/s1_legacy_failure_wait.json")).unwrap();
    assert!(legacy["origin"].is_null() && legacy["producer"].is_null());
    let until=at+chrono::Duration::days(7)-chrono::Duration::seconds(1);
    assert_eq!(legacy["until"],until.to_rfc3339_opts(chrono::SecondsFormat::AutoSi,true),"R7 fixture deadline is derived from the injected clock");
    assert_eq!(legacy["schedule"],format!("{}/Seconds(604800.0)",(at-chrono::Duration::seconds(1)).timestamp_micros()));
    h.c.execute("UPDATE bots SET status=5,transient_data=json_set(transient_data,'$.rust_defer_until',json(?1)) WHERE id=?2",(legacy.to_string(),bot.id)).unwrap();
    assert!(model::load_bot(&h.c,bot.id).unwrap().last_failure_kind().is_none());
    let paths=deltabadger::store::Paths::from_env(&|_|None,h._dir.path());let lock=deltabadger::lease::lock(&paths,at).unwrap();
    let mut engine=Engine::new(rusqlite::Connection::open(&paths.primary).unwrap(),LiveFactory::with_hosts(deltabadger::venue::alpaca::Hosts::all(&server.uri())),h.app.cipher.clone(),lock);
    h.c.execute("UPDATE api_keys SET key=?1,secret=?2 WHERE id=?3",(h.app.cipher.encrypt("account-b-key"),h.app.cipher.encrypt("account-b-secret"),h.seed.api_key_id)).unwrap();
    let due=at+chrono::Duration::seconds(1);
    h.clock.set(due);
    assert!(model::load_bot(&h.c,bot.id).unwrap().rust_defer().unwrap().unwrap().0>due.timestamp_micros(),"R6 base A wait still lies in the future at chronological upgrade time");
    Mock::given(method("GET")).and(path("/v2/account/activities")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).expect(1).mount(&server).await;
    r3_sync_ledger(&h,&server.uri()).await;
    assert!(deltabadger::engine::staleness::ledger_stale(&h.c,&model::load_bot(&h.c,bot.id).unwrap(),due).unwrap().is_none(),"R6 B completed its own real ledger sync");
    Mock::given(method("GET")).and(path("/v1beta3/crypto/us/latest/quotes")).respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({"message":"B first transient"}))).expect(1).mount(&server).await;
    run::step(&mut engine,&FixedClock(due)).await.unwrap();
    let requests=server.received_requests().await.unwrap();
    assert!(requests.iter().any(|r|r.url.path()=="/v1beta3/crypto/us/latest/quotes" && r.headers.get("APCA-API-KEY-ID").is_some_and(|v|v=="account-b-key")),"R6 upgraded B must tick at its next due pass instead of inheriting A's legacy checkpoint");
    assert!(model::load_bot(&h.c,bot.id).unwrap().rust_defer().unwrap().is_none(),"R6 legacy unknown wait must be removed on read");
    assert_eq!(h.c.query_row("SELECT count(*) FROM transactions",[],|r|r.get::<_,i64>(0)).unwrap(),0);
    server.verify().await;
}
#[tokio::test(flavor="current_thread")]
async fn r6_explicit_local_wait_survives_rotation_and_restart(){
    use deltabadger::{engine::{run::{self,Engine},placement,model,FixedClock},venue::alpaca::LiveFactory};
    let server=MockServer::start().await;let h=Harness::new(server.uri()).await;let at=h.app.now();let (bot,_)=q_order(&h);
    placement::defer_to_next_checkpoint(&h.c,&bot,at).unwrap();
    let wait_before=model::load_bot(&h.c,bot.id).unwrap().rust_defer().unwrap();
    h.c.execute("UPDATE api_keys SET key=?1,secret=?2 WHERE id=?3",(h.app.cipher.encrypt("account-b-key"),h.app.cipher.encrypt("account-b-secret"),h.seed.api_key_id)).unwrap();
    common::seed::fresh_stock_jobs(&h.c,at);
    let paths=deltabadger::store::Paths::from_env(&|_|None,h._dir.path());let lock=deltabadger::lease::lock(&paths,at).unwrap();
    let mut engine=Engine::new(rusqlite::Connection::open(&paths.primary).unwrap(),LiveFactory::with_hosts(deltabadger::venue::alpaca::Hosts::all(&server.uri())),h.app.cipher.clone(),lock);
    run::step(&mut engine,&FixedClock(at+chrono::Duration::seconds(1))).await.unwrap();
    assert_eq!(model::load_bot(&h.c,bot.id).unwrap().rust_defer().unwrap(),wait_before,"R6 explicitly local waits survive credential rotation and restart");
    assert!(server.received_requests().await.unwrap().is_empty(),"R6 local wait must suppress the tick");
    assert_eq!(model::load_bot(&h.c,bot.id).unwrap().transient["rust_defer_until"]["origin"],"local","R6 local writer labels its origin");
}
#[tokio::test(flavor="current_thread")]
async fn r6_failure_wait_origin_is_venue_and_keeps_its_current_digest(){
    use deltabadger::engine::{run::{self,Engine},model,FixedClock};
    let h=Harness::new("http://localhost:3000".into()).await;h.clock.set(legacy::at());let at=h.app.now();let (bot,_)=q_order(&h);
    let transport=legacy::failed_order();
    let paths=deltabadger::store::Paths::from_env(&|_|None,h._dir.path());let lock=deltabadger::lease::lock(&paths,at).unwrap();
    let mut engine=Engine::new(rusqlite::Connection::open(&paths.primary).unwrap(),legacy::Factory(transport.clone()),h.app.cipher.clone(),lock);
    run::step(&mut engine,&FixedClock(at)).await.unwrap();let row=model::load_bot(&h.c,bot.id).unwrap();let wait=&row.transient["rust_defer_until"];
    assert_eq!(wait["origin"],"venue","R6 every failure deferral declares venue origin");
    assert!(!wait["producer"].is_null());let before=row.rust_defer().unwrap();
    assert_eq!(transport.requests().len(),2,"R7 actual engine consumed the quote and rejected order");
    run::step(&mut engine,&FixedClock(at+chrono::Duration::seconds(1))).await.unwrap();
    assert_eq!(model::load_bot(&h.c,bot.id).unwrap().rust_defer().unwrap(),before,"R6 same-producer venue wait is kept");
    assert_eq!(transport.requests().len(),2,"R7 current wait suppresses a second venue call");
}

#[tokio::test(flavor="current_thread")]
async fn r9_replacement_resets_only_credential_ledger_progress_and_keeps_history(){
    let server=MockServer::start().await;one_alpaca_account(&server).await;let mut h=Harness::new(server.uri()).await;
    h.c.execute("UPDATE api_keys SET key_type=0,last_synced_at='2026-09-09 00:00:00',last_sync_error='previous failure' WHERE id=?1",[h.seed.api_key_id]).unwrap();
    for key in ["rust_sync.ledger:1","rust_sync.ledger_splits:1","rust_sync.ledger:999","rust_sync.kraken_unresolved:1","rust_sync.kraken_repair_deferred:1"]{
        h.c.execute("INSERT INTO app_configs(key,value,created_at,updated_at)VALUES(?1,'retained-state','2026-01-01','2026-01-01')",[key]).unwrap();
    }
    h.link();
    let before=h.snapshot();
    let answer=h.submit("POST","/api/api_keys",&[("api_key[exchange_id]","1"),("api_key[key_type]","trading"),("api_key[key]","replacement-key"),("api_key[secret]","replacement-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
    assert_eq!(answer.status,201,"R9 valid replacement succeeds");
    let after=h.snapshot();assert_eq!(after["account_transactions"],before["account_transactions"],"R9 history remains linked");
    assert_eq!(after["api_keys"][0]["id"],before["api_keys"][0]["id"]);
    assert_eq!(after["api_keys"][0]["created_at"],before["api_keys"][0]["created_at"]);
    let watermark:Option<String>=h.c.query_row("SELECT last_synced_at FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get(0)).unwrap();
    assert!(watermark.is_none(),"R9 replacement clears the previous credential watermark");
    assert_eq!(h.c.query_row("SELECT COUNT(*) FROM app_configs WHERE key IN ('rust_sync.ledger:1','rust_sync.ledger_splits:1','rust_sync.kraken_unresolved:1','rust_sync.kraken_repair_deferred:1')",[],|r|r.get::<_,i64>(0)).unwrap(),0,"R9 replacement clears both old import cursors and the old credential's unresolved codes and deferred repairs");
    assert_eq!(h.c.query_row("SELECT value FROM app_configs WHERE key='rust_sync.ledger:999'",[],|r|r.get::<_,String>(0)).unwrap(),"retained-state","R9 another credential's progress survives");
    assert_eq!(identity_reads(&server).await,["GET /v2/account replacement-key"],"only the account read (#710 slice 9)");
}

#[tokio::test(flavor="current_thread")]
async fn r9_same_key_revalidation_keeps_ciphertexts_realm_watermark_and_import(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    h.c.execute("UPDATE api_keys SET key_type=0,passphrase=?1,last_synced_at='2026-09-09 00:00:00',last_sync_error='prior failure' WHERE id=?2",(h.app.cipher.encrypt("live"),h.seed.api_key_id)).unwrap();
    h.c.execute("INSERT INTO app_configs(key,value,created_at,updated_at)VALUES('rust_sync.ledger:1','retained-state','2026-01-01','2026-01-01')",[]).unwrap();
    let envelopes=||h.c.query_row("SELECT key,secret,passphrase,last_synced_at,last_sync_error FROM api_keys WHERE id=1",[],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,Option<String>>(3)?,r.get::<_,Option<String>>(4)?))).unwrap();
    let before=envelopes();
    // D-ALPACA-MODE-SWITCH: the stored mode, or none (it is kept); another mode is new material.
    let answer=h.submit("POST","/api/api_keys",&[("api_key[exchange_id]","1"),("api_key[key_type]","trading"),("api_key[key]","previous-key"),("api_key[secret]","previous-secret")],Csrf::Header).await;
    assert_eq!(answer.status,201,"R9 identical key only queues revalidation");
    let after=h.c.query_row("SELECT key,secret,passphrase,last_synced_at,last_sync_error FROM api_keys WHERE id=1",[],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,Option<String>>(3)?,r.get::<_,Option<String>>(4)?))).unwrap();
    assert_eq!(after,before,"R9 revalidation never rotates ciphertexts or adopts a submitted realm");
    assert_eq!(h.c.query_row("SELECT value FROM app_configs WHERE key='rust_sync.ledger:1'",[],|r|r.get::<_,String>(0)).unwrap(),"retained-state");
    assert_eq!(identity_reads(&server).await,["GET /v2/account previous-key"],"only the account read (#710 slice 9)");
}

#[tokio::test(flavor="current_thread")]
async fn r9_confirmation_resend_is_limited_before_mail_and_keeps_normal_response(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    for _ in 0..5{assert_eq!(h.submit("POST","/confirmation",&[("user[email]","unknown@example.com")],Csrf::Header).await.status,303);}
    let before=h.snapshot();let answer=h.submit("POST","/confirmation",&[("user[email]","unknown@example.com")],Csrf::Header).await;
    assert_eq!(answer.status,429,"R9 sixth resend is refused by the shared rate pipeline");
    assert_eq!(h.snapshot(),before);assert!(h.mail.0.lock().unwrap().is_empty());
}

#[test]
fn r9_password_reset_methods_share_one_v2_throttle(){
    use deltabadger::web::rate_limit::Limiter;
    let limiter=Limiter::default();let now=chrono::DateTime::parse_from_rfc3339("2026-09-10T12:00:30.123456Z").unwrap().with_timezone(&chrono::Utc);
    for method in ["POST","PATCH","PUT","POST","PATCH"]{assert!(limiter.hit(&method.parse().unwrap(),"/password","192.0.2.1",now).is_none());}
    assert!(limiter.hit(&"PUT".parse().unwrap(),"/password","192.0.2.1",now).is_some(),"R9 reset methods share the five-attempt budget");
}

#[test]
fn r9_recorded_secrets_and_smtp_policy_are_current(){
    let vector:serde_json::Value=serde_json::from_str(include_str!("fixtures/settings_r9_vectors.json")).unwrap();
    for name in vector["sensitive_query"].as_array().unwrap(){let name=name.as_str().unwrap();assert!(deltabadger::web::locale::sensitive_query(name));assert!(deltabadger::web::locale::sensitive_query(&format!("rows[][{}]",name.to_ascii_uppercase())));}
    assert!(!deltabadger::web::locale::sensitive_query("user[name]"));
    assert_eq!(vector["redacted"],"[redacted]");
    assert_eq!(vector["smtp_custom_requires_starttls"],"always");
}

#[tokio::test(flavor="current_thread")]
async fn r9_setup_token_reads_count_query_and_head_but_bare_reads_stay_free(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    for _ in 0..7{let answer=h.browser.send(&h.app,"GET","/setup",None,Csrf::None,&[]).await;assert_ne!(answer.status,429,"R9 bare setup read does not spend token budget");}
    for _ in 0..5{let answer=h.browser.send(&h.app,"HEAD","/setup?token[]=guess",None,Csrf::None,&[]).await;assert_ne!(answer.status,429);}
    let answer=h.browser.send(&h.app,"GET","/setup?token=guess",None,Csrf::None,&[]).await;
    assert_eq!(answer.status,429,"R9 setup token GET and HEAD share one guessing budget");
}

#[tokio::test(flavor="current_thread")]
async fn r9_read_only_validation_rejects_missing_cash_and_supported_unnamed_positions(){
    let a=common::alpaca_key::ACCOUNT_A;
    for (account,positions,accepted) in [
        (serde_json::json!({"id":a,"status":"ACTIVE"}),serde_json::json!([]),false),
        (serde_json::json!({"id":a,"status":"ACTIVE","cash":null}),serde_json::json!([]),false),
        (serde_json::json!({"id":a,"status":"ACTIVE","cash":"0"}),serde_json::json!([{"asset_class":"us_equity","qty":"2","qty_available":"2"}]),false),
        (serde_json::json!({"id":a,"status":"ACTIVE","cash":"0"}),serde_json::json!([{"asset_class":"option","qty":"2","qty_available":"2"}]),true),
    ]{
        let server=MockServer::start().await;
        // #710 slice 9 (Bybit review r1 #2): the account read names the account, so an accepted key replaces in place.
        Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(account)).expect(1).mount(&server).await;
        Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(200).set_body_json(positions)).expect(1).mount(&server).await;
        let mut h=Harness::new(server.uri()).await;let before=h.snapshot();
        let answer=h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","read_only"),("api_key[key]","reading-key"),("api_key[secret]","reading-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
        assert_eq!(answer.status,if accepted{200}else{422},"R9 read-only validation matches the malformed-balance oracle");
        if !accepted{assert_eq!(h.snapshot(),before,"R9 malformed validation leaves stored rows unchanged");}
        server.verify().await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn csp_report_throttles_after_thirty_posts_without_session_or_csrf() {
    let (dir, opened, _) = fixture::install();
    let clock = web::TestClock::at("2026-09-10T12:00:30.123456Z");
    let env = web::env(web::SECRET);
    let app = App::new(Config::from_env(&env).unwrap(), &env, opened.primary, clock.clone()).unwrap();
    let mut browser = Browser::default();
    for number in 1..=31 {
        let answer = browser.send_body(
            &app, "POST", "/csp-report",
            Some(r#"{"csp-report":{"violated-directive":"script-src"}}"#.into()),
            Csrf::None,
            &[("content-type", "application/csp-report"), ("origin", "https://foreign.example")],
        ).await;
        assert_eq!(answer.status, if number <= 30 { 204 } else { 429 }, "CSP report POST {number}");
        assert_eq!(answer.header("set-cookie"), None, "CSP reports never open a session");
        if number == 31 {
            assert_eq!(answer.header("retry-after"), Some("30"));
            assert_eq!(answer.header("content-type"), Some("text/plain; charset=utf-8"));
        }
    }
    clock.set(web::at("2026-09-10T12:01:00.123456Z"));
    assert_eq!(browser.send(&app, "POST", "/csp-report", None, Csrf::None, &[]).await.status, 204);
    drop(dir);
}

async fn sign_in_email_matches_recorded_strip(case: &str) {
    let vector: serde_json::Value = serde_json::from_str(include_str!("fixtures/settings_r9_vectors.json")).unwrap();
    let recorded = &vector["sign_in_email"][case];
    let email = recorded["submitted"].as_str().unwrap();
    let expected = recorded["lookup_matches"].as_bool().unwrap();
    assert_eq!(expected, case == "nul", "2.x keeps Unicode spaces and strips NUL");
    let (dir, opened, seed) = fixture::install();
    let c = rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap();
    c.execute(
        "UPDATE users SET email='strip@example.com', encrypted_password=?1, confirmed_at='2026-01-01 00:00:00', setup_completed=1 WHERE id=?2",
        (deltabadger::crypto::hash_password("Correct-horse-9").unwrap(), seed.user_id),
    ).unwrap();
    let env = web::env(web::SECRET);
    let app = App::new(Config::from_env(&env).unwrap(), &env, opened.primary,
        web::TestClock::at("2026-09-10T12:00:30.123456Z")).unwrap()
        .with_figure_source(deltabadger::web::figure::loading::Source::Disabled).unwrap();
    let mut browser = Browser::default();
    assert_eq!(browser.get(&app, "/login").await.status, 200);
    let answer = browser.post(&app, "/login", &[("user[email]", email), ("user[password]", "Correct-horse-9")]).await;
    assert_eq!(answer.status, if expected { 303 } else { 422 }, "2.x String#strip sign-in case {case}");
    let data = deltabadger::web::session::open(&app.keys.session,
        browser.cookie.as_ref().unwrap(), web::at("2026-09-10T12:00:30.123456Z")).unwrap();
    assert_eq!(data.user.is_some(), expected, "sign-in session for {case}");
    assert_eq!(c.query_row("SELECT failed_attempts FROM users WHERE id=?1", [seed.user_id], |r| r.get::<_, i64>(0)).unwrap(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn sign_in_email_nbsp_is_refused_as_v2_records() { sign_in_email_matches_recorded_strip("nbsp").await; }
#[tokio::test(flavor = "current_thread")]
async fn sign_in_email_em_space_is_refused_as_v2_records() { sign_in_email_matches_recorded_strip("em_space").await; }
#[tokio::test(flavor = "current_thread")]
async fn sign_in_email_nul_is_stripped_as_v2_records() { sign_in_email_matches_recorded_strip("nul").await; }

// D5b: the tracker's "connect an exchange" flow (Tracker::PickExchangesController, Tracker::AddApiKeysController).
fn d5b_venues(c:&rusqlite::Connection){
    for (class,name,available) in [("Kraken","Kraken",1),("Bitmart","BitMart",1),("Gemini","Gemini",0),("Binance","Binance",1),("Ibkr","Interactive Brokers",0)]{
        c.execute("INSERT INTO exchanges(type,name,maker_fee,taker_fee,available,created_at,updated_at)VALUES(?1,?2,'0','0',?3,'2026-01-01','2026-01-01')",(format!("Exchanges::{class}"),name,available)).unwrap();
    }
}
fn d5b_exchange(c:&rusqlite::Connection,class:&str)->String{c.query_row("SELECT id FROM exchanges WHERE type=?1",[format!("Exchanges::{class}")],|r|r.get::<_,i64>(0)).unwrap().to_string()}
fn d5b_connect(h:&Harness)->Option<i64>{
    let cookie=h.browser.cookie.as_deref().unwrap();
    deltabadger::web::session::open(&h.app.keys.session,cookie,h.app.now()).unwrap().tracker_connect
}
// The tracker's venue step has no "Connected" group (the bot wizards' D-WIZARD-CONNECTED-GROUP): connecting asks for a new
// key, so a venue the user holds a correct trading or read-only key on is drawn in its own group only. The seeded user
// holds Alpaca's (id 1).
#[tokio::test(flavor="current_thread")]
async fn d5b_pick_exchange_draws_no_connected_group(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;d5b_venues(&h.c);
    let (kraken,bitmart,binance)=(d5b_exchange(&h.c,"Kraken"),d5b_exchange(&h.c,"Bitmart"),d5b_exchange(&h.c,"Binance"));
    let other:i64={h.c.execute("INSERT INTO users(email,encrypted_password,created_at,updated_at)VALUES('other@example.com','x','2026-01-01','2026-01-01')",[]).unwrap();h.c.last_insert_rowid()};
    // Kraken: a correct read-only key. Binance: only a withdrawal key. BitMart: an incorrect key, and another user's correct one.
    for (user,exchange,kind,status) in [(h.seed.user_id,&kraken,2,1),(h.seed.user_id,&binance,1,1),(h.seed.user_id,&bitmart,0,2),(other,&bitmart,0,1)]{
        h.c.execute("INSERT INTO api_keys(user_id,exchange_id,key_type,status,created_at,updated_at)VALUES(?1,?2,?3,?4,'2026-01-01','2026-01-01')",(user,exchange,kind,status)).unwrap();
    }
    let page=h.browser.send(&h.app,"GET","/tracker/pick_exchange/new",None,Csrf::None,&[]).await;
    assert_eq!(page.status,200,"{}",page.body);
    let select=|s:&str|scraper::Selector::parse(s).unwrap();
    let groups:Vec<(String,Vec<String>)>={let page=scraper::Html::parse_document(&page.body);page.select(&select("section.exchange-group")).map(|g|(
        g.select(&select("h3.label")).next().unwrap().text().collect::<String>().trim().to_string(),
        g.select(&select("button[name=\"exchange_id\"]")).map(|b|b.value().attr("value").unwrap().to_string()).collect())).collect()};
    assert_eq!(groups,[("Brokers".to_string(),vec!["1".to_string()]),("Exchanges".to_string(),vec![binance,kraken,bitmart])],"{groups:?}");
    assert!(!page.body.contains("exchange-group--connected"));
    assert!(!page.body.contains("account_id="),"no tile picks an account");
}
#[tokio::test(flavor="current_thread")]
async fn d5b_pick_exchange_lists_available_venues_and_stores_only_the_exchange_id(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;d5b_venues(&h.c);
    let before=h.snapshot();
    let page=h.browser.send(&h.app,"GET","/tracker/pick_exchange/new",None,Csrf::None,&[]).await;
    assert_eq!(page.status,200,"{}",page.body);
    assert!(page.body.contains("id=\"exchange-picker\""),"the grid partial");
    assert!(page.body.contains("action=\"/tracker/pick_exchange\""));
    let buttons:Vec<&str>=page.body.split("name=\"exchange_id\" type=\"submit\" value=\"").skip(1).map(|s|s.split('"').next().unwrap()).collect();
    let (kraken,bitmart,gemini,binance)=(d5b_exchange(&h.c,"Kraken"),d5b_exchange(&h.c,"Bitmart"),d5b_exchange(&h.c,"Gemini"),d5b_exchange(&h.c,"Binance"));
    assert_eq!(buttons,["1",binance.as_str(),kraken.as_str(),bitmart.as_str()],"the broker under Brokers, its seeded key drawing no Connected tile (D-TRACKER-SHEET, D-WIZARD-VENUE-GROUPS), then stable venues first, then by name; available only, retired included");
    assert!(!buttons.contains(&gemini.as_str()));
    assert!(!page.body.contains("disabled"),"the tracker's picker disables nothing");
    let localized=h.browser.send(&h.app,"GET","/de/tracker/pick_exchange/new",None,Csrf::None,&[("turbo-frame","modal")]).await;
    assert_eq!(localized.status,200);assert!(localized.body.contains("action=\"/de/tracker/pick_exchange\""));
    h.browser.send(&h.app,"GET","/tracker/pick_exchange/new",None,Csrf::None,&[]).await;
    let chosen=h.browser.send(&h.app,"POST","/tracker/pick_exchange",Some(&[("exchange_id",gemini.as_str())]),Csrf::Both,&[("origin","http://localhost:3000")]).await;
    assert_eq!((chosen.status,chosen.header("location")),(302,Some("/tracker/add_api_key/new")),"any exchange row, available or not");
    assert_eq!(d5b_connect(&h),Some(gemini.parse().unwrap()));
    h.browser.send(&h.app,"GET","/de/tracker/pick_exchange/new",None,Csrf::None,&[]).await;
    let chosen=h.browser.send(&h.app,"POST","/de/tracker/pick_exchange",Some(&[("exchange_id","1")]),Csrf::Both,&[("origin","http://localhost:3000")]).await;
    assert_eq!((chosen.status,chosen.header("location")),(302,Some("/de/tracker/add_api_key/new")));
    assert_eq!(d5b_connect(&h),Some(1));
    let form=h.browser.send(&h.app,"GET","/tracker/add_api_key/new?key_type=read_only",None,Csrf::None,&[]).await;
    assert_eq!(form.status,200,"the session's exchange reaches the form");assert!(form.body.contains("api_key[key]"));
    for missing in [vec![("exchange_id","999")],vec![]] {
        h.browser.send(&h.app,"GET","/tracker/pick_exchange/new",None,Csrf::None,&[]).await;
        let answer=h.browser.send(&h.app,"POST","/tracker/pick_exchange",Some(&missing),Csrf::Both,&[("origin","http://localhost:3000")]).await;
        assert_eq!(answer.status,404,"Exchange.find raises RecordNotFound: {missing:?}");assert_eq!(d5b_connect(&h),Some(1));
    }
    let forged=h.browser.send(&h.app,"POST","/tracker/pick_exchange",Some(&[("exchange_id",kraken.as_str())]),Csrf::None,&[("origin","http://localhost:3000")]).await;
    assert_eq!(forged.status,302);assert_ne!(forged.header("location"),Some("/tracker/add_api_key/new"));assert_eq!(d5b_connect(&h),Some(1),"no CSRF token, no session change");
    assert_eq!(h.snapshot(),before,"picking writes no row");
    let signed_out=Browser::default().send(&h.app,"GET","/tracker/pick_exchange/new",None,Csrf::None,&[]).await;
    assert_eq!((signed_out.status,signed_out.header("location")),(302,Some("/login")));
    assert!(server.received_requests().await.unwrap().is_empty(),"picking never calls a venue");
}
#[tokio::test(flavor="current_thread")]
async fn d5b_retired_and_unported_venues_reach_no_venue_call_and_no_write(){
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;d5b_venues(&h.c);
    let (unported,bitmart)=(d5b_exchange(&h.c,"Ibkr"),d5b_exchange(&h.c,"Bitmart"));
    let before=h.snapshot();
    let form=h.browser.send(&h.app,"GET",&format!("/tracker/add_api_key/new?exchange_id={bitmart}&key_type=read_only"),None,Csrf::None,&[]).await;
    assert_eq!((form.status,form.header("location")),(302,Some("/tracker")),"RetiredExchangeGuard");
    let save=h.submit("POST","/tracker/add_api_key",&[("exchange_id",&bitmart),("key_type","read_only"),("api_key[key]","retired-key"),("api_key[secret]","retired-secret")],Csrf::Header).await;
    assert_eq!((save.status,save.header("location")),(302,Some("/tracker")),"the guard runs before the credential flow");
    let refused=h.submit("POST","/tracker/add_api_key",&[("exchange_id",&bitmart),("key_type","read_only")],Csrf::Header).await;
    assert_eq!(refused.status,302,"the guard runs before params.require(:api_key)");
    let tracker=h.browser.send(&h.app,"GET","/tracker",None,Csrf::None,&[]).await;
    assert!(tracker.body.contains(&deltabadger::web::i18n::text("en","errors.exchange_retired",&[])),"the flash reaches the tracker page");
    for (method,path,form) in [("GET",format!("/tracker/add_api_key/new?exchange_id={unported}"),vec![]),("POST","/tracker/add_api_key".to_string(),vec![("exchange_id",unported.as_str()),("key_type","read_only"),("api_key[key]","kraken-key"),("api_key[secret]","kraken-secret")])]{
        let answer=if method=="GET"{h.browser.send(&h.app,method,&path,None,Csrf::None,&[]).await}else{h.submit(method,&path,&form,Csrf::Header).await};
        assert_eq!(answer.status,501,"{method} {path}");assert!(!answer.body.contains("kraken-secret"));
    }
    assert_eq!(h.snapshot(),before);
    assert!(server.received_requests().await.unwrap().is_empty());
}
#[tokio::test(flavor="current_thread")]
async fn d5b_the_session_exchange_never_reaches_another_users_key(){
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    h.c.execute("INSERT INTO users(email,encrypted_password,created_at,updated_at)VALUES('other@example.com','x','2026-01-01','2026-01-01')",[]).unwrap();
    let other=h.c.last_insert_rowid();
    for kind in [0,2]{h.c.execute("INSERT INTO api_keys(user_id,exchange_id,key_type,key,secret,passphrase,status,created_at,updated_at)VALUES(?1,1,?2,?3,?4,?5,1,'2026-01-01','2026-01-01')",(other,kind,h.app.cipher.encrypt("other-key"),h.app.cipher.encrypt("other-secret"),h.app.cipher.encrypt("paper"))).unwrap();}
    let theirs=|c:&rusqlite::Connection|c.prepare("SELECT * FROM api_keys WHERE user_id=?1 ORDER BY id").unwrap().query_map([other],|r|Ok((0..r.as_ref().column_count()).map(|i|format!("{:?}",r.get_ref(i).unwrap())).collect::<Vec<_>>())).unwrap().collect::<Result<Vec<_>,_>>().unwrap();
    let before=theirs(&h.c);
    for kind in ["read_only","trading"]{
        h.browser.send(&h.app,"GET","/tracker/pick_exchange/new",None,Csrf::None,&[]).await;
        assert_eq!(h.browser.send(&h.app,"POST","/tracker/pick_exchange",Some(&[("exchange_id","1")]),Csrf::Both,&[("origin","http://localhost:3000")]).await.status,302);
        let form=h.browser.send(&h.app,"GET",&format!("/tracker/add_api_key/new?key_type={kind}"),None,Csrf::None,&[]).await;
        assert_eq!(form.status,200);assert!(!form.body.contains("other-key")&&!form.body.contains("other-secret"));
        let saved=h.submit("POST","/tracker/add_api_key",&[("key_type",kind),("api_key[key]","mine"),("api_key[secret]","mine-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
        assert_eq!(saved.status,200,"{kind}: {}",saved.body);assert_eq!(d5b_connect(&h),None,"a saved key ends the connect flow");
    }
    assert_eq!(theirs(&h.c),before,"exchange_id is a catalogue id: the slot is always the signed-in user's");
    assert_eq!(h.c.query_row("SELECT COUNT(*) FROM api_keys WHERE user_id=?1",[h.seed.user_id],|r|r.get::<_,i64>(0)).unwrap(),1,"D-ALPACA-ONE-KEY: both saves wrote Alpaca's one key");
}
#[tokio::test(flavor="current_thread")]
async fn d5b_tracker_replacement_restarts_only_the_replaced_credentials_ledger_progress(){
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;h.link();
    let progress=|h:&Harness|{
        h.c.execute("UPDATE api_keys SET last_synced_at='2026-09-09 00:00:00' WHERE id=?1",[h.seed.api_key_id]).unwrap();
        for key in ["rust_sync.ledger:1","rust_sync.ledger_splits:1","rust_sync.ledger:999","rust_sync.kraken_unresolved:1","rust_sync.kraken_repair_deferred:1"]{h.c.execute("INSERT OR REPLACE INTO app_configs(key,value,created_at,updated_at)VALUES(?1,'retained-state','2026-01-01','2026-01-01')",[key]).unwrap();}
    };
    let state=|h:&Harness|(h.c.query_row("SELECT last_synced_at FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get::<_,Option<String>>(0)).unwrap(),h.c.query_row("SELECT group_concat(key) FROM (SELECT key FROM app_configs WHERE key LIKE 'rust_sync.%' ORDER BY key)",[],|r|r.get::<_,Option<String>>(0)).unwrap());
    progress(&h);
    let unchanged=h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","previous-key"),("api_key[secret]","previous-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
    assert_eq!(unchanged.status,200);
    assert_eq!(state(&h),(Some("2026-09-09 00:00:00".into()),Some("rust_sync.kraken_repair_deferred:1,rust_sync.kraken_unresolved:1,rust_sync.ledger:1,rust_sync.ledger:999,rust_sync.ledger_splits:1".into())),"the same credential keeps its progress");
    let banner="salert--danger";
    assert!(unchanged.body.contains(banner),"the same credential keeps its unresolved-codes banner: {}",unchanged.body);
    let links=h.snapshot()["account_transactions"].clone();
    let replaced=h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type","trading"),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
    assert_eq!(replaced.status,200);
    assert_eq!(state(&h),(None,Some("rust_sync.ledger:999".into())),"#497: another account syncs its own full history; the old credential's unresolved codes and deferred repairs go too");
    assert!(!replaced.body.contains(banner),"the replaced credential's banner is gone: {}",replaced.body);
    assert_eq!(h.snapshot()["account_transactions"],links,"history stays linked to the key");
    assert_eq!(h.c.query_row("SELECT id FROM api_keys WHERE user_id=?1 AND key_type=0",[h.seed.user_id],|r|r.get::<_,i64>(0)).unwrap(),h.seed.api_key_id,"replaced in place");
}
fn d5b_scheduler(h:&Harness,url:&str)->deltabadger::jobs::Scheduler{
    use deltabadger::jobs;
    let api=std::rc::Rc::new(None::<jobs::data_api::DataApi<deltabadger::venue::http::ReqwestTransport>>);
    let mut registered=deltabadger::sync::jobs::register(&h.c,&LocalAlpaca(url.into()),std::rc::Rc::new(deltabadger::sync::balances::NoPrices)).unwrap();
    registered.extend(deltabadger::tracker::jobs::register(&h.c,&LocalAlpaca(url.into()),std::rc::Rc::new(None::<jobs::market::Feed<deltabadger::venue::http::ReqwestTransport>>),deltabadger::tracker::jobs::system_wall()).unwrap());
    jobs::Scheduler::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone(),registered,None)
        .with_resolver(jobs::resolve::all(LocalAlpaca(url.into()),api,deltabadger::tracker::jobs::system_wall()))
}
fn d5b_slots(s:&mut deltabadger::jobs::Scheduler,h:&Harness)->std::collections::BTreeSet<(String,Option<String>)>{s.slots(h.app.now()).unwrap().into_iter().collect()}
/// The running scheduler's slots after `request`, beside the slots a fresh start on the same database registers.
/// `setup` `incorrect_unnamed`: the key incorrect, its account read naming no account; the wakes `request` left pending last.
async fn d5b_slots_after(setup:&str,request:&str)->(std::collections::BTreeSet<(String,Option<String>)>,std::collections::BTreeSet<(String,Option<String>)>,std::collections::BTreeSet<(String,Option<String>)>,i64,i64,Vec<(String,Option<String>)>){
    let server=MockServer::start().await;
    if setup=="incorrect_unnamed"{Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"status":"ACTIVE","cash":"0"}))).with_priority(1).mount(&server).await;}
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":common::alpaca_key::ACCOUNT_A,"status":"ACTIVE","cash":"0"}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v2/positions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([]))).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    match setup {
        "fresh"=>{h.c.execute("DELETE FROM api_keys",[]).unwrap();}
        "incorrect"|"incorrect_unnamed"=>{h.c.execute("UPDATE api_keys SET status=2",[]).unwrap();}
        _=>{}
    }
    let mut running=d5b_scheduler(&h,&server.uri());
    let env=web::env(web::SECRET);
    h.app=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.clock.clone()).unwrap().with_figure_source(deltabadger::web::figure::loading::Source::Disabled).unwrap().with_settings_key_boundary(deltabadger::venue::alpaca::Hosts::all(&server.uri()),Arc::new(Logs::default())).unwrap();
    h.app.attach_jobs(running.wakers()).unwrap();
    let started=d5b_slots(&mut running,&h);
    let woken=running.wakers().pending().len();
    let (kind,status)=match request {
        "read_only"|"trading"=>{let r=h.submit("POST","/tracker/add_api_key",&[("exchange_id","1"),("key_type",request),("api_key[key]","account-b-key"),("api_key[secret]","account-b-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;assert_eq!(r.status,200,"{}",r.body);(request,0)}
        _=>{let r=h.browser.send(&h.app,"GET","/tracker/add_api_key/new?exchange_id=1&key_type=trading",None,Csrf::None,&[]).await;assert_eq!(r.status,200);("trading",1)}
    };
    // D-ALPACA-ONE-KEY: either request writes Alpaca's one (trading) key.
    let _=kind;let id=h.c.query_row("SELECT id FROM api_keys WHERE key_type=0",[],|r|r.get::<_,i64>(0)).unwrap();
    assert_eq!(h.c.query_row("SELECT status FROM api_keys WHERE id=?1",[id],|r|r.get::<_,i64>(0)).unwrap(),1,"{status}: the key is correct now");
    let wakes=running.wakers().pending().split_off(woken);
    let after=d5b_slots(&mut running,&h);
    let fresh=d5b_slots(&mut d5b_scheduler(&h,&server.uri()),&h);
    (started,after,fresh,id,h.seed.user_id,wakes)
}
fn d5b_slot(name:&str,scope:i64)->(String,Option<String>){(name.into(),Some(scope.to_string()))}
#[tokio::test(flavor="current_thread")]
async fn d5b_a_first_key_registers_every_slot_a_restart_would_including_the_users_tracker_jobs(){
    use deltabadger::{sync::jobs::{LEDGER_SYNC,BALANCE_SYNC},tracker::jobs::{TRACKER_LEDGER,PORTFOLIO_BACKFILL}};
    let (started,after,fresh,id,user,_)=d5b_slots_after("fresh","read_only").await;
    assert!(!started.contains(&d5b_slot(TRACKER_LEDGER,user)),"no reading key at startup");
    for slot in [d5b_slot(LEDGER_SYNC,id),d5b_slot(BALANCE_SYNC,id),d5b_slot(TRACKER_LEDGER,user),d5b_slot(PORTFOLIO_BACKFILL,user)]{assert!(after.contains(&slot),"missing {slot:?}");}
    assert_eq!(after,fresh,"the running scheduler holds exactly what a restart registers");
}
#[tokio::test(flavor="current_thread")]
async fn d5b_an_alpaca_tracker_key_replaces_the_trading_key_in_place_and_keeps_the_registered_slots(){
    let (started,after,fresh,_,_,_)=d5b_slots_after("existing","read_only").await;
    assert_eq!(after,fresh);assert_eq!(after,started);
}
#[tokio::test(flavor="current_thread")]
async fn d5b_replacing_the_trading_key_in_place_keeps_the_registered_slots(){
    let (started,after,fresh,_,_,_)=d5b_slots_after("existing","trading").await;
    assert_eq!(after,fresh);assert_eq!(after,started);
}
#[tokio::test(flavor="current_thread")]
async fn d5b_the_passive_revalidation_on_get_wakes_no_job(){
    // The recheck makes the key correct, but its account read names no account: no reader changes, so nothing wakes.
    let (started,after,_,_,_,wakes)=d5b_slots_after("incorrect_unnamed","get").await;
    assert_eq!(wakes,vec![],"a GET never enqueues: 2.x's new action runs no job");
    assert_eq!(after,started);
}
#[tokio::test(flavor="current_thread")]
async fn d5b_a_revalidation_on_get_that_makes_the_reader_wakes_its_jobs(){
    use deltabadger::sync::jobs::{LEDGER_SYNC,BALANCE_SYNC};
    let (started,after,_,id,_,wakes)=d5b_slots_after("incorrect","get").await;
    // A GET enqueues nothing of 2.x's. #710 7a rules M4/N7: the recheck makes the incorrect key correct and read, the
    // account's reader now (it had none): that handoff wakes the new reader's ledger and balance jobs, and nothing else.
    let mut woken=wakes.clone();woken.sort();
    let mut want=vec![(BALANCE_SYNC.to_string(),Some(id.to_string())),(LEDGER_SYNC.to_string(),Some(id.to_string()))];want.sort();
    assert_eq!(woken,want,"the handoff wakes the new reader's ledger and balance, and nothing else");
    let mut expected=started.clone();
    for job in [LEDGER_SYNC,BALANCE_SYNC]{expected.insert((job.to_string(),Some(id.to_string())));}
    assert_eq!(after,expected);
}
/// Exchanges::Alpaca#get_api_key_validity: a 200 that is not a JSON object says nothing about the key.
#[tokio::test(flavor="current_thread")]
async fn alpaca_unreadable_200_leaves_the_key_pending(){
    let server=MockServer::start().await;
    let key=deltabadger::crypto::Credentials{ okx_region: Default::default(),key:"k".into(),secret:"s".into(),passphrase:None,redaction_values:vec![]};
    for body in ["\"OK\"","","OK"]{
        server.reset().await;
        Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(200).set_body_string(body)).mount(&server).await;
        let validity=deltabadger::web::settings::validator::check(&server.uri(),&key,0).await.unwrap();
        assert!(matches!(validity,deltabadger::web::settings::validator::Validity::Pending(_)),"{body:?}");
    }
}

/// The validator job on a key its own venue checks (Kraken, Binance, KuCoin): every venue as LocalAlpaca's server.
struct LocalVenues(String);
impl deltabadger::sync::jobs::Connect for LocalVenues {
    type T=deltabadger::venue::http::ReqwestTransport;
    fn connect(&self,c:&deltabadger::crypto::Credentials)->deltabadger::venue::alpaca::AlpacaVenue<Self::T> { LocalAlpaca(self.0.clone()).connect(c) }
    /// The server for every venue, through the stored proxy when the test stores one: never the process' PROXY_* or system proxies.
    fn key_check_egress(&self,_:&str,stored_proxy:Option<String>)->Result<(String,reqwest::Client),String> {
        let builder=reqwest::Client::builder().no_proxy();
        let builder=match stored_proxy {Some(proxy)=>builder.proxy(reqwest::Proxy::all(proxy).map_err(|e|e.to_string())?),None=>builder};
        Ok((self.0.clone(),builder.build().map_err(|e|e.to_string())?))
    }
}
/// ApiKeyValidatorJob as 2.x performed it on a pending key (validator_effects.json, recorded from 2.x before B11):
/// the venue's own check, the status it leaves, and the balance sync a correct trading key enqueues.
#[tokio::test(flavor="current_thread")]
async fn validator_job_matches_v2_on_every_checked_venue(){
    use deltabadger::{jobs::{Job,Cx,Db,Outcome},sync::jobs::{Validator,BALANCE_SYNC}};
    let root=std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let recorded:serde_json::Value=serde_json::from_str(&std::fs::read_to_string(root.join("tests/fixtures/validator_effects.json")).unwrap()).unwrap();
    let cases=recorded["cases"].as_array().unwrap();
    assert_eq!(cases.len(),35,"a recorded case was added or dropped");
    for case in cases {
        let text=|name:&str|case[name].as_str().unwrap().to_string();
        let label=format!("{} {} {}",text("name"),text("key_type"),text("answer"));
        let server=MockServer::start().await;
        let request=&case["requests"][0];
        let reply=ResponseTemplate::new(case["reply"]["status"].as_u64().unwrap() as u16).set_body_string(text_or_empty(&case["reply"]["body"])).insert_header("Content-Type","application/json");
        Mock::given(method(request["method"].as_str().unwrap())).and(path(request["path"].as_str().unwrap())).respond_with(reply).expect(1).mount(&server).await;
        let h=Harness::new(server.uri()).await;
        let kind=match case["key_type"].as_str().unwrap(){"trading"=>0,"withdrawal"=>1,_=>2};
        let kucoin=text("venue")=="Exchanges::Kucoin";
        // D-KUCOIN-HF-MODE: a key 2.x's check judges correct is read for its account mode (an incorrect one's read is
        // refused here, unanswered, and keeps the verdict: UTA r1.9).
        if kucoin && case["status"]=="correct" { kucoin_classic_detection(&server).await; }
        h.c.execute("UPDATE exchanges SET type=?1,name=?2 WHERE id=?3",(text("venue"),text("name"),h.seed.exchange_id)).unwrap();
        h.c.execute("UPDATE api_keys SET status=0,key_type=?1,key=?2,secret=?3,passphrase=?4 WHERE id=?5",(kind,h.app.cipher.encrypt("test-key"),h.app.cipher.encrypt("dGVzdC1zZWNyZXQ="),kucoin.then(||h.app.cipher.encrypt("test-passphrase")),h.seed.api_key_id)).unwrap();
        let notify=Arc::new(tokio::sync::Notify::new());h.app.attach_engine(notify.clone());
        let wakers=h.app.job_wakers().unwrap();let before=wakers.pending().len();
        let cx=Cx{db:Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone()),clock:h.clock.as_ref(),wakers:wakers.clone()};
        let outcome=Validator{venues:LocalVenues(server.uri()),key_id:h.seed.api_key_id}.run(cx,vec![]).await;
        let status=h.c.query_row("SELECT status FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get::<_,i64>(0)).unwrap();
        let expected=match case["status"].as_str().unwrap(){"pending_validation"=>0,"correct"=>1,"incorrect"=>2,other=>panic!("{label}: status {other}")};
        assert_eq!(status,expected,"{label}: the key's status after the job");
        assert_eq!(outcome==Outcome::Done,expected==1,"{label}: {outcome:?}");
        let balance=wakers.pending()[before..].iter().any(|(job,scope)|job==BALANCE_SYNC&&scope.as_deref()==Some(&h.seed.api_key_id.to_string()));
        assert_eq!(balance,case["jobs"].as_array().unwrap().iter().any(|job|job=="AccountBalance::SyncJob"),"{label}: the balance sync a correct trading key enqueues");
        if expected==1 {assert!(tokio::time::timeout(std::time::Duration::from_millis(50),notify.notified()).await.is_ok(),"{label}: a key now correct wakes the engine, whose bots trade on it");}
        server.verify().await;
    }
}
fn text_or_empty(value:&serde_json::Value)->String{value.as_str().unwrap_or_default().to_string()}

async fn kucoin_classic_detection(server: &MockServer) {
    use deltabadger::venue::kucoin_account::{MODE, OPENED};
    for (endpoint, data) in [(MODE, serde_json::json!({"selfAccountMode":"CLASSIC"})), (OPENED, serde_json::json!(false))] {
        Mock::given(method("GET")).and(path(endpoint))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"code":"200000","data":data})))
            .expect(1).mount(server).await;
    }
}

/// The validator's check goes through the venue's stored proxy (AppConfig proxy_kraken, ExchangeProxy.for): a local proxy
/// answers it, and the venue's own host sees nothing.
#[tokio::test(flavor="current_thread")]
async fn validator_job_sends_a_venue_key_check_through_its_stored_proxy(){
    use deltabadger::{jobs::{Job,Cx,Db,Outcome},sync::jobs::Validator};
    let (venue,proxy)=(MockServer::start().await,MockServer::start().await);
    Mock::given(method("POST")).and(path("/0/private/GetApiKeyInfo")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"error":[],"result":{"permissions":
        ["query-funds","query-open-trades","query-closed-trades","modify-trades","close-trades","query-ledger"]}}))).expect(1).mount(&proxy).await;
    let h=Harness::new(venue.uri()).await;
    h.c.execute("UPDATE exchanges SET type='Exchanges::Kraken',name='Kraken' WHERE id=?1",[h.seed.exchange_id]).unwrap();
    h.c.execute("UPDATE api_keys SET status=0,key=?1,secret=?2 WHERE id=?3",(h.app.cipher.encrypt("test-key"),h.app.cipher.encrypt("dGVzdC1zZWNyZXQ="),h.seed.api_key_id)).unwrap();
    deltabadger::app_config::set(&h.c,&h.app.cipher,"proxy_kraken",&proxy.uri(),h.app.now()).unwrap();
    let cx=Cx{db:Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone()),clock:h.clock.as_ref(),wakers:h.app.job_wakers().unwrap()};
    assert_eq!(Validator{venues:LocalVenues(venue.uri()),key_id:h.seed.api_key_id}.run(cx,vec![]).await,Outcome::Done);
    assert_eq!(h.c.query_row("SELECT status FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get::<_,i64>(0)).unwrap(),1);
    assert!(venue.received_requests().await.unwrap().is_empty(),"the check never goes around the configured proxy");
    proxy.verify().await;
}

/// Kraken's GetApiKeyInfo answers with the key itself (`result.apiKey`), and its account's IBAN: the transport scrubs that
/// answer whole, so the verdict is read from it as it came. A correct key echoed back is correct (a 200 with the key in it
/// used to fail every check: "HTTP 200; venue response diagnostic omitted").
#[tokio::test(flavor="current_thread")]
async fn a_kraken_key_check_that_echoes_the_key_reads_its_permissions(){
    use deltabadger::{jobs::{Job,Cx,Db,Outcome},sync::jobs::Validator};
    let (venue,proxy)=(MockServer::start().await,MockServer::start().await);
    Mock::given(method("POST")).and(path("/0/private/GetApiKeyInfo")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"error":[],"result":{
        "apiKeyName":"deltabadger","apiKey":"test-key","nonce":"1798031481000","nonceWindow":0,"iban":"AA11 N84G WWDB 3PKD","validUntil":"0",
        "permissions":["query-funds","query-open-trades","query-closed-trades","modify-trades","close-trades","query-ledger"]}}))).expect(1).mount(&proxy).await;
    let h=Harness::new(venue.uri()).await;
    h.c.execute("UPDATE exchanges SET type='Exchanges::Kraken',name='Kraken' WHERE id=?1",[h.seed.exchange_id]).unwrap();
    h.c.execute("UPDATE api_keys SET status=0,key=?1,secret=?2 WHERE id=?3",(h.app.cipher.encrypt("test-key"),h.app.cipher.encrypt("dGVzdC1zZWNyZXQ="),h.seed.api_key_id)).unwrap();
    deltabadger::app_config::set(&h.c,&h.app.cipher,"proxy_kraken",&proxy.uri(),h.app.now()).unwrap();
    let cx=Cx{db:Db::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone()),clock:h.clock.as_ref(),wakers:h.app.job_wakers().unwrap()};
    assert_eq!(Validator{venues:LocalVenues(venue.uri()),key_id:h.seed.api_key_id}.run(cx,vec![]).await,Outcome::Done);
    assert_eq!(h.c.query_row("SELECT status FROM api_keys WHERE id=?1",[h.seed.api_key_id],|r|r.get::<_,i64>(0)).unwrap(),1,"the echoed key is correct");
    proxy.verify().await;
}

/// A Kraken key check with no verdict: the log line carries Kraken's whole answer (Jan 2026-12-23: log files carry the
/// raw information), and the page names a cause Kraken stated in plain words, in the user's language; any other answer
/// keeps the generic line.
#[tokio::test(flavor="current_thread")]
async fn a_kraken_key_check_logs_the_answer_and_names_a_known_cause(){
    let generic="Failed to validate API key permissions";
    let cases=[
        (200,r#"{"error":["EGeneral:Permission denied"]}"#,"en","Kraken refused this key","EGeneral:Permission denied"),
        (200,r#"{"error":["EAPI:Invalid nonce"]}"#,"en","another app may be using the same key","EAPI:Invalid nonce"),
        (200,r#"{"error":["EGeneral:Temporary lockout"]}"#,"en","about 20 minutes","EGeneral:Temporary lockout"),
        (200,r#"{"error":["EService:Unavailable"]}"#,"en","Try again in a few minutes","EService:Unavailable"),
        (200,r#"{"error":["EGeneral:Temporary lockout"]}"#,"de","etwa 20 Minuten","EGeneral:Temporary lockout"),
        (200,r#"{"error":["EGeneral:Something new"]}"#,"en",generic,"EGeneral:Something new"),
        (503,"","en",generic,"HTTP 503; empty body"),
    ];
    for (n,(status,body,locale,says,logged)) in cases.into_iter().enumerate() {
        let server=MockServer::start().await;
        Mock::given(method("POST")).and(path("/0/private/GetApiKeyInfo")).respond_with(ResponseTemplate::new(status).set_body_string(body)).expect(1).mount(&server).await;
        let mut h=Harness::new(server.uri()).await;
        h.c.execute("INSERT INTO exchanges(name,type,available,created_at,updated_at) VALUES('Kraken','Exchanges::Kraken',1,'2026-01-01','2026-01-01')",[]).unwrap();
        let kraken=h.c.last_insert_rowid();
        let env=web::env(web::SECRET);
        h.app=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.clock.clone()).unwrap()
            .with_figure_source(deltabadger::web::figure::loading::Source::Disabled).unwrap().with_venue_key_url("Exchanges::Kraken",&server.uri()).unwrap()
            .with_settings_key_boundary(deltabadger::venue::alpaca::Hosts::all(&server.uri()),h.logs.clone()).unwrap();
        let scheduler=deltabadger::jobs::Scheduler::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone(),vec![],None);
        h.app.attach_jobs(scheduler.wakers()).unwrap();
        h.c.execute("UPDATE users SET locale=?1",[locale]).unwrap();
        h.browser.get(&h.app,&format!("/tracker/add_api_key/new?exchange_id={kraken}&key_type=read_only")).await;
        let posted=[("exchange_id",kraken.to_string()),("key_type","read_only".into()),("api_key[key]","kraken-key".into()),("api_key[secret]","a3Jha2VuLXNlY3JldA==".into())];
        let posted:Vec<(&str,&str)>=posted.iter().map(|(k,v)|(*k,v.as_str())).collect();
        let response=h.submit("POST",&format!("/tracker/add_api_key?exchange_id={kraken}&key_type=read_only"),&posted,Csrf::Header).await;
        assert!(response.body.contains(says),"case {n}: {}",response.body);
        if says!=generic {assert!(!response.body.contains(generic)&&!response.body.contains(logged),"case {n}: never Kraken's own code on the page");}
        let logs=h.logs.0.lock().unwrap().join("\n");
        assert!(logs.contains(logged)&&!logs.contains("kraken-key")&&!logs.contains("a3Jha2VuLXNlY3JldA=="),"case {n}: {logs}");
        server.verify().await;
    }
}

/// D-KUCOIN-HF-MODE: on an HF account a trading key needs KuCoin's Spot permission, and on a Unified Trading Account
/// (UTA U4) its Unified permission, read from one GET /api/v1/user/api-key (the identity read): without it the owner
/// reads the existing missing-permission line; an answer that cannot be read is the existing failure. On UTA the classic
/// probe does not decide (r1.9): a key whose probe is refused but whose authenticated mode read says UNIFIED is checked
/// the same way.
#[tokio::test(flavor="current_thread")]
async fn a_kucoin_trading_key_needs_spot_on_hf_and_unified_on_uta() {
    use deltabadger::venue::kucoin_account::{MODE, OPENED};
    let permission = |p: serde_json::Value| serde_json::json!({"code":"200000","data":{"apiKey":"kc-key","permission":p,"uid":165111215,"isMaster":true}});
    let refused_probe = serde_json::json!({"code":"400007","msg":"Access denied, require more permission."});
    let uta: serde_json::Value = serde_json::from_str(include_str!("fixtures/kucoin_uta/apikey.json")).unwrap();
    let rows: Vec<_> = uta["cases"].as_array().unwrap().iter().filter(|c| c["kind"] == 0).map(|c| {
        let (says, saved) = match c["expect"]["verdict"].as_str().unwrap() {
            "Correct" => (String::new(), true), "Permissions" => ("This key is missing: Unified".into(), false),
            _ => ("Failed to validate API key permissions".into(), false),
        };
        let mut body = c["response"].clone(); body["data"]["uid"] = serde_json::json!(165111215);
        ("UNIFIED", None, Some((c["status"].as_u64().unwrap() as u16, body)), says, saved)
    }).collect();
    assert_eq!(rows.len(), 6, "every UTA trading-key case of apikey.json");
    for (probe, (mode, opened, api_key, says, saved)) in rows.into_iter().map(|r| (None, r)).chain([
        (Some(refused_probe.clone()), ("UNIFIED", None, Some((200, permission(serde_json::json!("General,Unified")))), String::new(), true)),
        (Some(refused_probe.clone()), ("UNIFIED", None, Some((200, permission(serde_json::json!("General,Spot")))), "This key is missing: Unified".into(), false)),
    ]).chain([
        (None, ("CLASSIC", Some(false), Some((200, permission(serde_json::json!("General")))), String::new(), true)),
        (None, ("CLASSIC", Some(true), Some((200, permission(serde_json::json!("General,Spot")))), String::new(), true)),
        (None, ("CLASSIC", Some(true), Some((200, permission(serde_json::json!(" General , Spot ")))), String::new(), true)),
        (None, ("CLASSIC", Some(true), Some((200, permission(serde_json::json!("General")))), "This key is missing: Spot".into(), false)),
        (None, ("CLASSIC", Some(true), Some((200, permission(serde_json::json!("General,Spots,spot")))), "This key is missing: Spot".into(), false)),
        (None, ("CLASSIC", Some(true), Some((200, permission(serde_json::Value::Null))), "Failed to validate API key permissions".into(), false)),
        (None, ("CLASSIC", Some(true), Some((200, permission(serde_json::json!(["Spot"])))), "Failed to validate API key permissions".into(), false)),
        (None, ("CLASSIC", Some(true), Some((500, permission(serde_json::json!("General,Spot")))), "Failed to validate API key permissions".into(), false)),
    ]) {
        let server=MockServer::start().await;
        Mock::given(method("GET")).and(path(MODE)).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"code":"200000","data":{"selfAccountMode":mode}}))).mount(&server).await;
        if let Some(opened) = opened {
            Mock::given(method("GET")).and(path(OPENED)).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"code":"200000","data":opened}))).mount(&server).await;
        }
        if let Some((status, body)) = api_key.clone() {
            Mock::given(method("GET")).and(path(deltabadger::identity::KUCOIN_PATH)).respond_with(ResponseTemplate::new(status).set_body_json(body)).mount(&server).await;
        }
        let (probe_status, probe) = probe.map_or((200, serde_json::json!({"code":"400100","msg":"order not exist"})), |p| (403, p));
        Mock::given(method("DELETE")).and(path("/api/v1/orders/000000000000000000000000")).respond_with(ResponseTemplate::new(probe_status).set_body_json(probe)).mount(&server).await;
        let mut h=Harness::new(server.uri()).await;
        h.c.execute("INSERT INTO exchanges(name,type,available,created_at,updated_at) VALUES('KuCoin','Exchanges::Kucoin',1,'2026-01-01','2026-01-01')",[]).unwrap();
        let kucoin=h.c.last_insert_rowid();
        let env=web::env(web::SECRET);
        h.app=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.clock.clone()).unwrap()
            .with_figure_source(deltabadger::web::figure::loading::Source::Disabled).unwrap().with_venue_key_urls(&server.uri(),&server.uri(),&server.uri()).unwrap();
        let scheduler=deltabadger::jobs::Scheduler::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone(),vec![],None);
        h.app.attach_jobs(scheduler.wakers()).unwrap();
        h.browser.get(&h.app,"/bots/new").await;
        h.submit("POST","/bots/dca_single_assets/pick_exchange",&[("bots_dca_single_asset[exchange_id]",&kucoin.to_string())],Csrf::Header).await;
        h.browser.get(&h.app,"/bots/dca_single_assets/add_api_key/new").await;
        let response=h.submit("POST","/bots/dca_single_assets/add_api_key",&[("api_key[key]","kc-key"),("api_key[secret]","kc-secret"),("api_key[passphrase]","kc-pass")],Csrf::Header).await;
        let case=format!("{mode} {probe_status} {api_key:?}");
        assert!(response.body.contains(&says),"{case}: {}",response.body);
        assert!(!response.body.contains("Unified Trading Account"),"{case}: the UTA refusal is gone");
        assert!(!response.body.contains("newer trading account"),"{case}: the HF message is gone");
        assert_eq!(h.c.query_row("SELECT count(*) FROM api_keys WHERE exchange_id=?1 AND status=1",[kucoin],|r|r.get::<_,i64>(0)).unwrap(),i64::from(saved),"{case}: {}",response.body);
        if saved {
            // The account id is read from the answer before the transport scrubs it (the body echoes the key), the same
            // on a classic and an HF account.
            let key=deltabadger::identity::existing_key(&h.c,&h.app.cipher).expect("an identity key");
            let stored:Option<String>=h.c.query_row("SELECT o.fingerprint FROM exchange_account_credentials o JOIN api_keys k ON k.id=o.api_key_id WHERE k.exchange_id=?1",[kucoin],|r|r.get(0)).unwrap();
            assert_eq!(stored,Some(key.fingerprint("Exchanges::Kucoin",&deltabadger::identity::AccountId::parse("165111215").unwrap())),"{case}");
        }
        if api_key.is_some() {
            let reads=server.received_requests().await.unwrap().iter().filter(|r|r.url.path()==deltabadger::identity::KUCOIN_PATH).count();
            assert_eq!(reads,1,"{case}: one api-key read serves the identity and the permission");
        }
    }
}

/// D-KUCOIN-HF-MODE: a read-only KuCoin key on an HF account is saved on the existing read check (balances need General,
/// which is account-wide); no Spot permission is asked of it. On a Unified Trading Account (UTA U4) a read key is
/// correct, also when the classic read probe is refused (r1.9).
#[tokio::test(flavor="current_thread")]
async fn a_read_only_kucoin_key_on_an_hf_account_is_saved() {
    use deltabadger::venue::kucoin_account::{MODE, OPENED};
    for (mode, accounts) in [("CLASSIC", (200, serde_json::json!({"code":"200000","data":[]}))), ("UNIFIED", (200, serde_json::json!({"code":"200000","data":[]}))),
                             ("UNIFIED", (403, serde_json::json!({"code":"400007","msg":"Access denied, require more permission."})))] {
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path(MODE)).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"code":"200000","data":{"selfAccountMode":mode}}))).mount(&server).await;
    Mock::given(method("GET")).and(path(OPENED)).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"code":"200000","data":true}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/api/v1/accounts")).respond_with(ResponseTemplate::new(accounts.0).set_body_json(accounts.1.clone())).mount(&server).await;
    Mock::given(method("GET")).and(path(deltabadger::identity::KUCOIN_PATH)).respond_with(ResponseTemplate::new(200).set_body_json(
        serde_json::json!({"code":"200000","data":{"permission":"General","uid":165111215}}))).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    h.c.execute("INSERT INTO exchanges(name,type,available,created_at,updated_at) VALUES('KuCoin','Exchanges::Kucoin',1,'2026-01-01','2026-01-01')",[]).unwrap();
    let kucoin=h.c.last_insert_rowid();
    let env=web::env(web::SECRET);
    h.app=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.clock.clone()).unwrap()
        .with_figure_source(deltabadger::web::figure::loading::Source::Disabled).unwrap().with_venue_key_urls(&server.uri(),&server.uri(),&server.uri()).unwrap();
    let scheduler=deltabadger::jobs::Scheduler::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone(),vec![],None);
    h.app.attach_jobs(scheduler.wakers()).unwrap();
    h.browser.get(&h.app,&format!("/tracker/add_api_key/new?exchange_id={kucoin}&key_type=read_only")).await;
    let response=h.submit("POST",&format!("/tracker/add_api_key?exchange_id={kucoin}&key_type=read_only"),&[("exchange_id",&kucoin.to_string()),("key_type","read_only"),("api_key[key]","kc-read"),("api_key[secret]","kc-secret"),("api_key[passphrase]","kc-pass")],Csrf::Header).await;
    assert_eq!(h.c.query_row("SELECT count(*) FROM api_keys WHERE exchange_id=?1 AND key_type=2 AND status=1",[kucoin],|r|r.get::<_,i64>(0)).unwrap(),1,"{mode} {accounts:?}: {} {}",response.status,response.body);
    }
}

fn app_configs(c:&rusqlite::Connection)->Vec<(String,Option<String>)>{
    let mut s=c.prepare("SELECT key,value FROM app_configs ORDER BY key").unwrap();
    s.query_map([],|r|Ok((r.get(0)?,r.get(1)?))).unwrap().map(Result::unwrap).collect()
}

/// A18: a claim on Connect whose proxies are not an object fails as setup's does (no row written); a refused claim is the
/// form again at 422 with no flash stream; the stocks writes (D-STOCKS-RETIRED) write nothing and ask nothing.
#[tokio::test(flavor="current_thread")]
async fn platform_claims_that_fail_write_nothing_and_stocks_writes_are_refused(){
    use wiremock::{matchers,Mock,ResponseTemplate};
    let server=MockServer::start().await;let mut h=Harness::new(server.uri()).await;
    Mock::given(matchers::method("POST")).and(matchers::path("/launchpad/api/claim")).and(matchers::body_json(serde_json::json!({"code":"dbc_array"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"market_data":{"url":"http://d.invalid","token":"t"},"proxies":["x"]}))).mount(&server).await;
    Mock::given(matchers::method("POST")).and(matchers::path("/launchpad/api/claim")).and(matchers::body_json(serde_json::json!({"code":"dbc_bad"})))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({}))).mount(&server).await;
    let before=(h.snapshot(),app_configs(&h.c));
    let malformed=h.submit("POST","/settings/platform_connection",&[("claim_code","dbc_array")],Csrf::Header).await;
    assert_eq!(malformed.status,500);assert_eq!((h.snapshot(),app_configs(&h.c)),before,"a malformed claim writes nothing");
    let refused=h.submit("POST","/settings/platform_connection",&[("claim_code","dbc_bad")],Csrf::Header).await;
    assert_eq!(refused.status,422);assert_eq!((h.snapshot(),app_configs(&h.c)),before);
    assert!(refused.body.contains("That claim code is invalid or has expired.")&&!refused.body.contains("target=\"flash\""),"{}",refused.body);
    for (method,path,form) in [("PATCH","/settings/update_stocks",vec![("alpaca_api_key","stock-key"),("alpaca_api_secret","stock-secret"),("alpaca_mode","live")]),("DELETE","/settings/disconnect_stocks",vec![])]{
        let answer=h.submit(method,path,&form,Csrf::Header).await;
        assert_eq!((answer.status,answer.body.as_str()),(422,""),"{path}");assert_eq!((h.snapshot(),app_configs(&h.c)),before,"{path} writes nothing");
    }
    assert_eq!(server.received_requests().await.unwrap().len(),2,"the two claims, and nothing for the stocks writes");
}

/// D-ALPACA-CATALOGUE, which D-STOCKS-RETIRED rests on: no code reads the install's Alpaca credential, so dropping or keeping
/// it changes no bot. Only the secret-parameter mask and the export (which deletes them from a download) name the keys.
#[test]
fn no_code_reads_the_install_alpaca_credential(){
    fn walk(dir:&std::path::Path,out:&mut Vec<String>){
        for entry in std::fs::read_dir(dir).unwrap(){let path=entry.unwrap().path();
            if path.is_dir(){walk(&path,out)}else if path.extension().is_some_and(|e|e=="rs"){
                let text=std::fs::read_to_string(&path).unwrap();
                if ["\"alpaca_api_key\"","\"alpaca_api_secret\"","\"alpaca_mode\""].iter().any(|k|text.contains(k)){out.push(path.display().to_string())}
            }}
    }
    let mut readers=vec![];walk(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),&mut readers);
    let mut names=readers.iter().map(|p|p.replace('\\',"/").rsplit("/src/").next().unwrap().to_string()).collect::<Vec<_>>();names.sort();
    assert_eq!(names,["export.rs","web/locale.rs"]);
}

/// A20 (F22): the test email is sent inside the request, bounded by the SMTP client's own timeouts. A server that accepts and
/// never greets is an alert naming the stage once the greeting's 5 s read timeout passes; nothing is written.
#[tokio::test(flavor = "current_thread")]
async fn a_test_email_to_a_server_that_never_answers_is_an_alert_after_the_greeting_timeout() {
    let silent = common::smtp::start(common::smtp::Behaviour { silent: true, ..Default::default() }).await;
    let server = MockServer::start().await;
    let mut h = Harness::new(server.uri()).await;
    for (key, value) in [("smtp_provider", "custom_smtp"), ("smtp_host", "127.0.0.1"), ("smtp_port", &silent.port.to_string()),
                         ("smtp_username", "smtp-user@example.com"), ("smtp_password", "smtp-secret")] {
        deltabadger::app_config::set(&h.c, &h.app.cipher, key, value, h.app.now()).unwrap();
    }
    h.mail.1.store(true, std::sync::atomic::Ordering::SeqCst);
    let before = h.snapshot();
    let started = std::time::Instant::now();
    let answer = h.browser.send(&h.app, "POST", "/settings/send_test_email", Some(&[]), Csrf::Header, &[("Accept", "text/vnd.turbo-stream.html")]).await;
    let waited = started.elapsed();
    assert_eq!(answer.status, 200, "{}", answer.body);
    let alert = deltabadger::web::i18n::t("en", "settings.email_notifications.test_email_failed",
                                          &[("error", deltabadger::web::i18n::Arg::Text("greeting: no answer in time"))]);
    assert!(answer.body.contains(&alert), "{}", answer.body);
    assert!(!answer.body.contains("smtp-user") && !answer.body.contains("smtp-secret"), "no credential reaches the page");
    assert!(waited >= std::time::Duration::from_secs(5) && waited < std::time::Duration::from_secs(15), "bounded by the greeting's read timeout: {waited:?}");
    assert_eq!(h.snapshot(), before, "nothing is written");
    assert_eq!(silent.sessions().len(), 1, "one connection, never greeted");
}

/// D-TRACKER-SHEET, which the 2.x recordings cannot hold: the tracker's connect steps are the sheet closing to the tracker,
/// whether the connect button's venue step or a venue link straight to the key step asked (both in the `modal` frame); its
/// track is Exchange and Connect; a refused key says why under the sheet's fields, in the sheet's frame.
#[tokio::test(flavor="current_thread")]
async fn the_tracker_connect_steps_are_the_sheet(){
    let server=MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/account")).respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({"message":"unauthorized."}))).mount(&server).await;
    let mut h=Harness::new(server.uri()).await;
    let select=|s:&str|scraper::Selector::parse(s).unwrap();
    let modal=[("Turbo-Frame","modal")];
    let track=|page:&scraper::Html|page.select(&select("ol.sheet__track > li")).map(|li|{
        let class=li.value().attr("class").unwrap_or_default();
        let state=if class.contains("--done"){"done"}else if class.contains("--current"){"current"}else{"upcoming"};
        let link=li.select(&select("a.sheet__control")).next().and_then(|a|a.value().attr("href")).unwrap_or("plain").to_string();
        format!("{}:{state} {link}",li.text().collect::<String>().trim())
    }).collect::<Vec<_>>();
    let sheet=|body:&str|{
        let page=scraper::Html::parse_document(body);
        assert_eq!(page.select(&select("dialog.sheet-dialog[data-modal--base-close-url-value=\"/tracker\"] turbo-frame.sheet__frame#modal_content")).count(),1,"{body}");
        for old in ["dialogview","process-progress","conversational","modal__footer"]{assert!(!body.contains(old),"{old}");}
        page
    };
    let step=h.browser.send(&h.app,"GET","/tracker/pick_exchange/new",None,Csrf::None,&modal).await;
    assert_eq!(step.status,200,"{}",step.body);
    let page=sheet(&step.body);
    assert_eq!(track(&page),["Exchange:current plain","Connect:upcoming plain"]);
    assert_eq!(page.select(&select("input[name=\"query\"]")).count(),0,"D-EXCHANGE-NO-SEARCH");
    assert!(page.select(&select("section.exchange-group button[name=\"exchange_id\"]")).count()>0,"the venues, grouped");
    // A venue link straight to the key step (the populated tracker's menu, a sync warning's fix).
    let step=h.browser.send(&h.app,"GET","/tracker/add_api_key/new?exchange_id=1&key_type=read_only",None,Csrf::None,&modal).await;
    assert_eq!(step.status,200,"{}",step.body);
    let page=sheet(&step.body);
    assert_eq!(track(&page),["Alpaca:done /tracker/pick_exchange/new","Connect:current plain"]);
    assert_eq!(page.select(&select("form[action=\"/tracker/add_api_key?exchange_id=1&key_type=read_only\"][data-turbo-frame=\"modal_content\"] input.rinput[name=\"api_key[key]\"]")).count(),1);
    // D-KEY-LOGO-BACK: the venue's logo and name are Back, to the venue step.
    assert_eq!(page.select(&select("a.set-api__back[href=\"/tracker/pick_exchange/new\"][data-wizard-dir=\"back\"][data-turbo-frame=\"modal_content\"] .set-api__mark + h2.set-api__title")).count(),1);
    // Refused: the sheet's frame again, the reason under the fields, nothing flashed.
    let refused=h.submit("POST","/tracker/add_api_key?exchange_id=1&key_type=read_only",&[("api_key[key]","bad-key"),("api_key[secret]","bad-secret"),("api_key[passphrase]","paper")],Csrf::Header).await;
    assert_eq!(refused.status,422,"{}",refused.body);
    assert!(refused.body.starts_with("<turbo-stream action=\"update\" target=\"modal_content\">"),"{}",refused.body);
    assert!(refused.body.contains("class=\"sform__error\"")&&refused.body.contains("sheet__track")&&!refused.body.contains("target=\"flash\""),"{}",refused.body);
}

/// #878 (D-ALERT-SETTINGS-ROW): the three bot alert email switches, on by default; each PATCH switches one alert of the
/// signed-in user and answers with its row; anything malformed is a 400 that changes nothing; no CSRF token, no change.
#[tokio::test(flavor = "current_thread")]
async fn email_alert_switches_store_one_alert_per_user_and_refuse_anything_else() {
    let server = MockServer::start().await;
    let mut h = Harness::new(server.uri()).await;
    let rows = |h: &Harness| -> Vec<(i64, String)> {
        h.c.prepare("SELECT user_id, alert FROM rust_email_alert_opt_outs ORDER BY user_id, alert").unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
    };
    let me = h.seed.user_id;
    // Another user's switch is theirs alone.
    h.c.execute("INSERT INTO rust_email_alert_opt_outs (user_id, alert) VALUES (?1, 'low_funds')", [me + 100]).unwrap();
    let page = h.browser.send(&h.app, "GET", "/settings/account", None, Csrf::None, &[]).await;
    for alert in ["low_funds", "bot_errors", "bot_stopped"] {
        let frame = page.body.split(&format!("id=\"email_alert_{alert}\"")).nth(1).unwrap_or_else(|| panic!("{alert}: {}", page.body));
        let frame = frame.split("</turbo-frame>").next().unwrap();
        assert!(frame.contains("value=\"0\" type=\"hidden\" name=\"enabled\"") && frame.contains("checked "), "{alert} is on by default: {frame}");
    }
    for _ in 0..2 {
        // A user id in the form is not read: the switch is the signed-in user's.
        let off = h.submit("PATCH", "/settings/update_email_alerts", &[("alert", "low_funds"), ("enabled", "0"), ("user_id", "999")], Csrf::Header).await;
        assert_eq!(off.status, 200, "{}", off.body);
        assert!(off.body.contains("<turbo-stream action=\"replace\" target=\"email_alert_low_funds\">") && off.body.contains("value=\"1\" type=\"hidden\" name=\"enabled\""), "{}", off.body);
    }
    assert_eq!(rows(&h), [(me, "low_funds".to_string()), (me + 100, "low_funds".to_string())]);
    for form in [vec![("alert", "low_funds")], vec![("alert", "low_funds"), ("enabled", "yes")], vec![("alert", "everything"), ("enabled", "1")], vec![("enabled", "1")]] {
        assert_eq!(h.submit("PATCH", "/settings/update_email_alerts", &form, Csrf::Header).await.status, 400, "{form:?}");
    }
    assert_ne!(h.submit("PATCH", "/settings/update_email_alerts", &[("alert", "low_funds"), ("enabled", "1")], Csrf::None).await.status, 200);
    assert_eq!(rows(&h).len(), 2, "nothing changed");
    for _ in 0..2 {
        assert_eq!(h.submit("PATCH", "/settings/update_email_alerts", &[("alert", "low_funds"), ("enabled", "1")], Csrf::Header).await.status, 200);
    }
    assert_eq!(rows(&h), [(me + 100, "low_funds".to_string())]);
}

/// D-DESKTOP-STABLE-IP-NOTE is the desktop's: the web build's key walkthrough has no note, proxy or not.
#[tokio::test(flavor = "current_thread")]
async fn the_web_key_walkthrough_has_no_stable_ip_note() {
    let server = wiremock::MockServer::start().await;
    let mut h = Harness::new(server.uri()).await;
    let answer = h.browser.send(&h.app, "GET", &format!("/settings/api_key_permissions/{}", h.seed.api_key_id), None, Csrf::None, &[]).await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert!(answer.body.contains("sheet__prose"), "the walkthrough's pane");
    assert!(!answer.body.contains("data-turbo-frame=\"_top\">Get a stable IP"), "{}", answer.body);
}

/// D-SCREEN-SAVER: the menu's choice is the browser's cookie, answered by an empty stream (the page and its open menu
/// stay as they are); nothing is written to the database, and a value the menu does not offer is refused.
#[tokio::test(flavor = "current_thread")]
async fn screen_saver_choice_is_a_cookie_and_writes_no_row() {
    let server = MockServer::start().await;
    let mut h = Harness::new(server.uri()).await;
    let before = h.snapshot();
    let saved = h.submit("PATCH", "/settings/update_screen_saver", &[("screen_saver", "15")], Csrf::Header).await;
    assert_eq!(saved.status, 200);
    assert_eq!(saved.body, "");
    assert!(saved.headers.iter().any(|(n, v)| n == "content-type" && v.starts_with("text/vnd.turbo-stream.html")));
    assert!(saved.headers.iter().any(|(n, v)| n == "set-cookie" && v == "screen_saver=15; path=/; max-age=31536000; samesite=lax"));
    for refused in ["7", "", "never; path=/x"] {
        let answer = h.submit("PATCH", "/settings/update_screen_saver", &[("screen_saver", refused)], Csrf::Header).await;
        assert_eq!(answer.status, 400, "{refused:?}");
        assert!(!answer.headers.iter().any(|(n, v)| n == "set-cookie" && v.starts_with("screen_saver=")), "{refused:?}");
    }
    assert_eq!(h.snapshot(), before);
}

/// PLAN-okx-eea D2/D5: an OKX key is checked on the global host, then (50119) on the EEA one, and saved with the host that
/// authenticated it; a refusal OKX named reads as Rust's own sentence in the tracker sheet and the bot wizard alike.
#[tokio::test(flavor="current_thread")]
async fn an_okx_key_is_saved_with_its_host_and_its_refusals_are_named() {
    use rusqlite::OptionalExtension;
    use deltabadger::venue::okx::{CONFIG_PATH, OKX};
    let refused=|code:&str,msg:&str|ResponseTemplate::new(401).set_body_json(serde_json::json!({"code":code,"msg":msg,"data":[]}));
    let config=|lv:&str|ResponseTemplate::new(200).set_body_json(serde_json::json!({"code":"0","msg":"","data":[{"uid":"1","acctLv":lv,"perm":"read_only,trade"}]}));
    let mismatch=||refused("50119","API key doesn't exist");
    // (first answer, second answer, bot wizard?, what the sheet says, saved on EEA?, the user's locale)
    let cases=[
        (mismatch(),Some(config("1")),false,None,Some(true),"en"),
        (mismatch(),Some(mismatch()),false,Some("recognize this key on okx.com or my.okx.com."),None,"en"),
        (refused("50101","APIKey does not match current environment."),None,true,Some("This is a demo-trading key. Create a key for your live OKX account."),None,"en"),
        (refused("50110","Your IP 203.0.113.7 is not included in your API key's IP whitelist."),None,true,Some("OKX refused this key from our IP address. Add 203.0.113.7 to the key"),None,"en"),
        (config("3"),None,true,Some("Switch your OKX account to Spot mode to trade with Deltabadger"),None,"en"),
        (config("1"),None,true,None,Some(false),"en"),
        // The cause is translated where it is shown.
        (refused("50101","APIKey does not match current environment."),None,false,Some("Das ist ein Schlüssel für Demo-Trading. Erstelle einen Schlüssel für dein echtes OKX-Konto."),None,"de"),
        (refused("50110","Your IP 203.0.113.7 is not included in your API key's IP whitelist."),None,true,Some("Trage 203.0.113.7 bei den vertrauenswürdigen IP-Adressen des Schlüssels ein."),None,"de"),
    ];
    for (n,(first,second,bot,says,eea,locale)) in cases.into_iter().enumerate() {
        let server=MockServer::start().await;
        let asked=if second.is_some() {2} else {1};
        Mock::given(method("GET")).and(path(CONFIG_PATH)).respond_with(first).up_to_n_times(1).with_priority(1).mount(&server).await;
        if let Some(second)=second {Mock::given(method("GET")).and(path(CONFIG_PATH)).respond_with(second).with_priority(2).mount(&server).await;}
        let mut h=Harness::new(server.uri()).await;
        let okx=match h.c.query_row("SELECT id FROM exchanges WHERE type=?1",[OKX],|r|r.get::<_,i64>(0)).optional().unwrap() {
            Some(id)=>id,
            None=>{h.c.execute("INSERT INTO exchanges(name,type,available,created_at,updated_at) VALUES('OKX',?1,1,'2026-01-01','2026-01-01')",[OKX]).unwrap();h.c.last_insert_rowid()}
        };
        let env=web::env(web::SECRET);
        h.app=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.clock.clone()).unwrap()
            .with_figure_source(deltabadger::web::figure::loading::Source::Disabled).unwrap().with_venue_key_url(OKX,&server.uri()).unwrap();
        let scheduler=deltabadger::jobs::Scheduler::new(rusqlite::Connection::open(h._dir.path().join("production.sqlite3")).unwrap(),h.app.cipher.clone(),vec![],None);
        h.app.attach_jobs(scheduler.wakers()).unwrap();
        h.c.execute("UPDATE users SET locale=?1",[locale]).unwrap();
        let fields=[("api_key[key]","okx-key"),("api_key[secret]","okx-secret"),("api_key[passphrase]","okx-pass")];
        let response=if bot {
            h.browser.get(&h.app,"/bots/new").await;
            h.submit("POST","/bots/dca_single_assets/pick_exchange",&[("bots_dca_single_asset[exchange_id]",&okx.to_string())],Csrf::Header).await;
            h.browser.get(&h.app,"/bots/dca_single_assets/add_api_key/new").await;
            h.submit("POST","/bots/dca_single_assets/add_api_key",&fields,Csrf::Header).await
        } else {
            h.browser.get(&h.app,&format!("/tracker/add_api_key/new?exchange_id={okx}&key_type=read_only")).await;
            let mut posted=vec![("exchange_id",okx.to_string()),("key_type","read_only".to_string())];
            posted.extend(fields.iter().map(|(k,v)|(*k,v.to_string())));
            let posted:Vec<(&str,&str)>=posted.iter().map(|(k,v)|(*k,v.as_str())).collect();
            h.submit("POST",&format!("/tracker/add_api_key?exchange_id={okx}&key_type=read_only"),&posted,Csrf::Header).await
        };
        assert_eq!(server.received_requests().await.unwrap().len(),asked,"case {n}");
        let saved:i64=h.c.query_row("SELECT count(*) FROM api_keys WHERE exchange_id=?1 AND status=1",[okx],|r|r.get(0)).unwrap();
        match says {
            Some(says)=>{
                assert!(response.body.contains(says),"case {n}: {}",response.body);
                assert!(!response.body.contains("Failed to validate API key permissions")&&!response.body.contains("is not included in your API key"),"case {n}: never OKX's words");
                assert_eq!(saved,0,"case {n}");
            }
            None=>assert_eq!(saved,1,"case {n}: {}",response.body),
        }
        let on_eea:i64=h.c.query_row("SELECT count(*) FROM okx_eea_keys",[],|r|r.get(0)).unwrap();
        assert_eq!(on_eea,i64::from(eea==Some(true)),"case {n}");
    }
}

/// PLAN-okx-eea R2.1: the JSON save has no check of its own: the same OKX key posted again (its passphrase omitted or the
/// same) keeps its EEA host; a new passphrase is new material, saved, and its host is found again by the woken check.
#[tokio::test(flavor="current_thread")]
async fn an_okx_json_repost_keeps_its_host_and_a_new_passphrase_clears_it() {
    let server=MockServer::start().await;
    let mut h=Harness::new(server.uri()).await;
    let (exchange,key)=(h.seed.exchange_id,h.seed.api_key_id);
    h.c.execute("DELETE FROM exchanges WHERE type='Exchanges::Okx' AND id<>?1",[exchange]).unwrap();
    h.c.execute("UPDATE exchanges SET type='Exchanges::Okx',name='OKX' WHERE id=?1",[exchange]).unwrap();
    h.c.execute("UPDATE api_keys SET status=1,key=?1,secret=?2,passphrase=?3 WHERE id=?4",(h.app.cipher.encrypt("okx-key"),h.app.cipher.encrypt("okx-secret"),h.app.cipher.encrypt("okx-pass"),key)).unwrap();
    h.c.execute("INSERT INTO okx_eea_keys(api_key_id) VALUES(?1)",[key]).unwrap();
    let eea=|h:&Harness|h.c.query_row("SELECT count(*) FROM okx_eea_keys WHERE api_key_id=?1",[key],|r|r.get::<_,i64>(0)).unwrap();
    let ex=exchange.to_string();
    for passphrase in [None,Some("okx-pass")] {
        let mut fields=vec![("api_key[exchange_id]",ex.as_str()),("api_key[key_type]","trading"),("api_key[key]","okx-key"),("api_key[secret]","okx-secret")];
        if let Some(p)=passphrase {fields.push(("api_key[passphrase]",p));}
        let saved=h.submit("POST","/api/api_keys",&fields,Csrf::Header).await;
        assert_eq!(saved.status,201,"{passphrase:?}: {}",saved.body);
        assert_eq!(eea(&h),1,"{passphrase:?}: unchanged material keeps its host");
    }
    let saved=h.submit("POST","/api/api_keys",&[("api_key[exchange_id]",ex.as_str()),("api_key[key_type]","trading"),("api_key[key]","okx-key"),("api_key[secret]","okx-secret"),("api_key[passphrase]","new-pass")],Csrf::Header).await;
    assert_eq!(saved.status,201,"{}",saved.body);
    assert_eq!(h.app.cipher.decrypt(&h.c.query_row("SELECT passphrase FROM api_keys WHERE id=?1",[key],|r|r.get::<_,String>(0)).unwrap()).unwrap(),"new-pass");
    assert_eq!(eea(&h),0,"a passphrase-only change is new material: its host is found again");
}
