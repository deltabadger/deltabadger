//! /cable driven the way @rails/actioncable and turbo-rails' `<turbo-cable-stream-source>` drive it
//! (node_modules/@rails/actioncable/src/connection.js, subscriptions.js, connection_monitor.js).
mod common;
use common::web::{self, TestClock};
use deltabadger::web::session::{self, SessionData};
use deltabadger::web::{cable, server, App, Config};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::time::Duration;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Every user's `encrypted_password` here. Nothing verifies it; its first 29 characters are the
/// salt a session must carry.
const HASH: &str = "$2a$04$abcdefghijklmnopqrstuuKq8n2RkM1bXh0Zc3TtYw5LpJv7dEoGi";
/// What it becomes when a test changes a password: another salt.
const NEW_HASH: &str = "$2a$04$ZYXWVUTSRQPONMLKJIHGFuKq8n2RkM1bXh0Zc3TtYw5LpJv7dEoGi";
const OWNER: i64 = 1;
const SECOND: i64 = 2;

/// The session cookie of a browser signed in as `user_id` while the password was `hash`.
fn signed_in_with(app: &App, user_id: i64, hash: &str) -> String {
    session::seal(&app.keys.session, &SessionData { user: Some((user_id, hash[..29].to_string())), ..SessionData::default() }, app.now())
}

fn signed_in(app: &App, user_id: i64) -> String {
    signed_in_with(app, user_id, HASH)
}

/// As `served_with`, asking each connection every 100 ms whether its session is still good.
async fn served() -> (tempfile::TempDir, App, SocketAddr) {
    let (dir, app, address, _clock) = served_with(Duration::from_millis(100)).await;
    (dir, app, address)
}

/// An install with two confirmed users, OWNER and SECOND, served on a local port. `recheck` is how
/// often an open connection's session is checked again (60 seconds outside tests).
async fn served_with(recheck: Duration) -> (tempfile::TempDir, App, SocketAddr, std::sync::Arc<TestClock>) {
    served_under(recheck, server::Limits::default(), Some("http://localhost:3000")).await
}

/// As `served_with`, under the server's `limits`, and with or without an APP_ROOT_URL.
async fn served_under(recheck: Duration, limits: server::Limits, root_url: Option<&'static str>) -> (tempfile::TempDir, App, SocketAddr, std::sync::Arc<TestClock>) {
    let (dir, opened, seeded) = common::install();
    assert_eq!(seeded.user_id, OWNER);
    opened.primary.execute("UPDATE users SET encrypted_password = ?1, confirmed_at = '2026-01-01 00:00:00'", [HASH]).unwrap();
    opened.primary.execute("INSERT INTO users (email, encrypted_password, admin, confirmed_at, created_at, updated_at) \
                            VALUES ('second@example.com', ?1, 0, ?2, ?2, ?2)", (HASH, "2026-01-01 00:00:00")).unwrap();
    assert_eq!(opened.primary.last_insert_rowid(), SECOND);
    // With `root_url`, a deployment that names its own origin; the listener itself is 127.0.0.1:<port>.
    let env = |name: &str| match name {
        "SECRET_KEY_BASE" => Some(web::SECRET.to_string()),
        "APP_ROOT_URL" => root_url.map(str::to_string),
        _ => None,
    };
    let clock = TestClock::at("2026-09-10T12:00:30Z");
    let app = App::new(Config::from_env(&env).unwrap(), &env, opened.primary, clock.clone()).unwrap();
    // The transport alone: no figures are filled or published on these streams (every account has figures, with an
    // Alpaca key or without).
    let app = app.with_cable_timing(Duration::from_millis(50), recheck).unwrap().with_figure_source(deltabadger::web::figure::loading::Source::Disabled).unwrap();
    OWNER_COOKIE.get_or_init(|| signed_in(&app, OWNER));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(server::serve_on(listener, app.clone(), limits)); // the loop `deltabadger serve` runs
    (dir, app, address, clock)
}

/// As the browser's consumer opens it: both protocols on offer, the page's origin, and the
/// browser's session cookie, if it has one.
async fn open_as(address: SocketAddr, origin: &str, cookie: Option<&str>) -> Result<(Socket, Option<String>), u16> {
    open_with(address, origin, cookie, &[]).await
}

/// As `open_as`, with the headers a proxy in front adds.
async fn open_with(address: SocketAddr, origin: &str, cookie: Option<&str>, forwarded: &[(&'static str, &str)]) -> Result<(Socket, Option<String>), u16> {
    let mut request = format!("ws://{address}/cable").into_client_request().unwrap();
    for (name, value) in forwarded { request.headers_mut().insert(*name, value.parse().unwrap()); }
    request.headers_mut().insert("sec-websocket-protocol", "actioncable-v1-json, actioncable-unsupported".parse().unwrap());
    request.headers_mut().insert("origin", origin.parse().unwrap());
    if let Some(cookie) = cookie {
        request.headers_mut().insert("cookie", format!("_deltabadger_rust_session={cookie}").parse().unwrap());
    }
    match tokio_tungstenite::connect_async(request).await {
        Ok((socket, response)) => Ok((socket, response.headers().get("sec-websocket-protocol").map(|v| v.to_str().unwrap().to_string()))),
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => Err(response.status().as_u16()),
        Err(other) => panic!("{other:?}"),
    }
}

/// The owner's browser. Every install here has the same secret, users and clock, so one cookie serves all.
static OWNER_COOKIE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

async fn open(address: SocketAddr, origin: &str) -> Result<(Socket, Option<String>), u16> {
    open_as(address, origin, Some(OWNER_COOKIE.get().expect("served() ran first"))).await
}

async fn next(socket: &mut Socket) -> Value {
    let message = tokio::time::timeout(Duration::from_secs(2), socket.next()).await.expect("a message within 2 s").unwrap().unwrap();
    serde_json::from_str(message.to_text().unwrap()).unwrap()
}

/// The next message that is not a ping.
async fn next_event(socket: &mut Socket) -> Value {
    loop {
        let message = next(socket).await;
        if message["type"] != "ping" { return message; }
    }
}

/// `JSON.stringify({channel, signed_stream_name})`, as turbo-rails builds the identifier.
fn identifier(app: &App, stream: &str) -> String {
    json!({ "channel": "Turbo::StreamsChannel", "signed_stream_name": cable::signed_stream_name(&app.keys.streams, stream) }).to_string()
}

async fn command(socket: &mut Socket, command: &str, identifier: &str) {
    socket.send(Message::Text(json!({ "command": command, "identifier": identifier }).to_string().into())).await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn the_handshake_is_action_cables() {
    let (_dir, app, address) = served().await;
    let (mut socket, protocol) = open(address, "http://localhost:3000").await.unwrap();
    assert_eq!(protocol.as_deref(), Some("actioncable-v1-json"), "the client disconnects for good on any other protocol");
    assert_eq!(next(&mut socket).await, json!({ "type": "welcome" }));

    let id = identifier(&app, "user_1:bot_updates");
    command(&mut socket, "subscribe", &id).await;
    assert_eq!(next_event(&mut socket).await, json!({ "identifier": id, "type": "confirm_subscription" }), "this is what sets the element's `connected` attribute");

    app.hub.broadcast("user_1:bot_updates", "<turbo-stream action=\"remove\" target=\"bot_1\"></turbo-stream>");
    app.hub.broadcast("user_2:bot_updates", "<turbo-stream action=\"remove\" target=\"other\"></turbo-stream>");
    assert_eq!(next_event(&mut socket).await, json!({ "identifier": id, "message": "<turbo-stream action=\"remove\" target=\"bot_1\"></turbo-stream>" }));

    let ping = next(&mut socket).await; // only another stream's broadcast was pending: the next message is a ping
    assert_eq!(ping, json!({ "type": "ping", "message": 1_789_041_630 }), "epoch seconds from the app's clock");
}

#[tokio::test(flavor = "current_thread")]
async fn a_name_this_process_did_not_sign_is_rejected() {
    let (_dir, _app, address) = served().await;
    let (mut socket, _) = open(address, "http://localhost:3000").await.unwrap();
    next(&mut socket).await;
    for forged in ["InVzZXJfNzpib3RfdXBkYXRlcyI=--314db8d9ed04fea11386095332ae2b145a1fbd114d2bac92453058f9098d58a4", "nonsense", ""] {
        let id = json!({ "channel": "Turbo::StreamsChannel", "signed_stream_name": forged }).to_string();
        command(&mut socket, "subscribe", &id).await;
        assert_eq!(next_event(&mut socket).await, json!({ "identifier": id, "type": "reject_subscription" }));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_repeated_subscribe_is_confirmed_once_and_unsubscribe_stops_delivery() {
    let (_dir, app, address) = served().await;
    let (mut socket, _) = open(address, "http://localhost:3000").await.unwrap();
    next(&mut socket).await;
    let id = identifier(&app, "settings_sync");
    command(&mut socket, "subscribe", &id).await;
    command(&mut socket, "subscribe", &id).await; // the client's 500 ms subscribe retry
    assert_eq!(next_event(&mut socket).await["type"], "confirm_subscription");
    app.hub.broadcast("settings_sync", "one");
    assert_eq!(next_event(&mut socket).await, json!({ "identifier": id, "message": "one" }), "no second confirmation came first");

    command(&mut socket, "unsubscribe", &id).await;
    let other = identifier(&app, "user_1:preferences");
    command(&mut socket, "subscribe", &other).await;
    assert_eq!(next_event(&mut socket).await["type"], "confirm_subscription");
    app.hub.broadcast("settings_sync", "two");
    app.hub.broadcast("user_1:preferences", "three");
    assert_eq!(next_event(&mut socket).await, json!({ "identifier": other, "message": "three" }));
}

#[tokio::test(flavor = "current_thread")]
async fn a_reconnecting_client_is_welcomed_and_confirmed_again() {
    let (_dir, app, address) = served().await;
    let id = identifier(&app, "user_1:bot_updates");
    for _ in 0..2 {
        let (mut socket, _) = open(address, "http://localhost:3000").await.unwrap();
        assert_eq!(next(&mut socket).await["type"], "welcome");
        command(&mut socket, "subscribe", &id).await; // subscriptions.reload() after every welcome
        assert_eq!(next_event(&mut socket).await["type"], "confirm_subscription");
        socket.close(None).await.unwrap();
    }
}

/// With APP_ROOT_URL a page may connect from its origin, and from the one the request came to (Action Cable's
/// allow_same_origin_as_host, on by default; D-B5-ORIGIN-HOST): an Umbrel page opened at the device's address.
#[tokio::test(flavor = "current_thread")]
async fn with_app_root_url_its_origin_or_the_requests_own_may_connect() {
    let (_dir, _app, address) = served().await;
    assert!(open(address, "http://localhost:3000").await.is_ok(), "APP_ROOT_URL's origin");
    assert_eq!(open(address, "http://evil.example").await.err(), Some(404));
    assert!(open(address, &format!("http://{address}")).await.is_ok(), "the host the request came to");
    assert_eq!(open(address, "https://localhost:3000").await.err(), Some(404), "the scheme is part of an origin");
    assert_eq!(open(address, "http://localhost:3000.evil.example").await.err(), Some(404));
    assert_eq!(open(address, "http://localhost:30001").await.err(), Some(404));
    let cookie = OWNER_COOKIE.get().map(String::as_str);
    assert!(open_with(address, &format!("https://{address}"), cookie, &[("x-forwarded-proto", "https")]).await.is_ok(), "the request's own, by the scheme a proxy forwarded");
    assert_eq!(open(address, &format!("https://{address}")).await.err(), Some(404), "the request came over http");
    assert_eq!(open_with(address, &format!("http://{address}"), cookie, &[("x-forwarded-proto", "https")]).await.err(), Some(404));
    assert_eq!(open_with(address, "http://bot.example", cookie, &[("x-forwarded-host", "bot.example")]).await.err(), Some(404), "a forwarded host is not consulted");
    let no_origin = {
        let mut request = format!("ws://{address}/cable").into_client_request().unwrap();
        request.headers_mut().insert("cookie", format!("_deltabadger_rust_session={}", cookie.unwrap()).parse().unwrap());
        tokio_tungstenite::connect_async(request).await
    };
    assert!(matches!(no_origin, Err(tokio_tungstenite::tungstenite::Error::Http(response)) if response.status() == 404), "no Origin header at all");
}

/// Without APP_ROOT_URL the origin is the one the request came to, as Action Cable's
/// allow_same_origin_as_host reads it: the scheme by Rack's `ssl?`, and the Host header.
#[tokio::test(flavor = "current_thread")]
async fn without_app_root_url_the_origin_of_the_requests_own_host_may_connect() {
    let (_dir, _app, address, _clock) = served_under(Duration::from_millis(100), server::Limits::default(), None).await;
    let cookie = OWNER_COOKIE.get().map(String::as_str);
    assert!(open(address, &format!("http://{address}")).await.is_ok(), "the host the request came to");
    assert_eq!(open(address, "http://localhost:3000").await.err(), Some(404), "no origin is configured, and this is not the request's");
    assert_eq!(open(address, "http://evil.example").await.err(), Some(404));
    assert_eq!(open(address, &format!("https://{address}")).await.err(), Some(404), "the scheme is part of an origin");
    // Behind a proxy that terminated TLS the page's origin is https.
    assert!(open_with(address, &format!("https://{address}"), cookie, &[("x-forwarded-proto", "https")]).await.is_ok());
    assert_eq!(open_with(address, &format!("http://{address}"), cookie, &[("x-forwarded-proto", "https")]).await.err(), Some(404));
    assert!(open_with(address, &format!("http://{address}"), cookie, &[("x-forwarded-proto", "ws")]).await.is_ok(), "`ssl?` is https or wss; anything else is http");
    assert!(open_with(address, &format!("https://{address}"), cookie, &[("x-forwarded-proto", "wss")]).await.is_ok());
    // The host is the Host header's, as in Action Cable: a forwarded host is not consulted here.
    assert_eq!(open_with(address, "http://bot.example", cookie, &[("x-forwarded-host", "bot.example")]).await.err(), Some(404));
}

/// 2.x lets anyone who holds a signed stream name subscribe to it. Here a stream that belongs to
/// one user (`user_<id>`, `user_<id>:…`) is for that user's connections only, so a name that leaked
/// from one account's page is no use to another account.
#[tokio::test(flavor = "current_thread")]
async fn a_users_streams_are_for_that_users_connections_only() {
    let (_dir, app, address) = served().await;
    let origin = "http://localhost:3000";
    let (mut owner, _) = open(address, origin).await.unwrap();
    let (mut second, _) = open_as(address, origin, Some(&signed_in(&app, SECOND))).await.unwrap();
    next(&mut owner).await;
    next(&mut second).await;
    for owners in ["user_1:bot_updates", "user_1:preferences", "user_1", "user_01:bot_updates", "user_99999999999999999999:bot_updates"] {
        command(&mut second, "subscribe", &identifier(&app, owners)).await;
        assert_eq!(next_event(&mut second).await["type"], "reject_subscription", "{owners} is not the second user's");
    }
    for own in ["user_2:bot_updates", "user_2"] {
        command(&mut second, "subscribe", &identifier(&app, own)).await;
        assert_eq!(next_event(&mut second).await["type"], "confirm_subscription", "{own}");
    }
    for anyones in ["settings_sync", "user_1x:bot_updates", "users_1:bot_updates", "user_:x", "bot_7"] {
        command(&mut second, "subscribe", &identifier(&app, anyones)).await;
        assert_eq!(next_event(&mut second).await["type"], "confirm_subscription", "{anyones} names no user: unchanged");
    }
    command(&mut owner, "subscribe", &identifier(&app, "user_1:bot_updates")).await;
    assert_eq!(next_event(&mut owner).await["type"], "confirm_subscription", "the owner's own");
    app.hub.broadcast("user_1:bot_updates", "for the owner");
    app.hub.broadcast("user_2:bot_updates", "for the second user");
    assert_eq!(next_event(&mut owner).await["message"], "for the owner");
    assert_eq!(next_event(&mut second).await["message"], "for the second user", "the owner's broadcast never reached it");
}

/// A WebSocket is a connection for as long as it is open: the upgrade does not give its place back.
#[tokio::test(flavor = "current_thread")]
async fn an_open_websocket_keeps_its_place_among_the_servers_connections() {
    let limits = server::Limits { max_connections: 1, ..server::Limits::default() };
    let (_dir, _app, address, _clock) = served_under(Duration::from_millis(100), limits, Some("http://localhost:3000")).await;
    let (mut socket, _) = open(address, "http://localhost:3000").await.unwrap();
    assert_eq!(next(&mut socket).await["type"], "welcome");
    let request = b"GET /up HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    let waiting = web::until_closed(address, request, Duration::from_millis(500)).await;
    assert!(waiting.is_err(), "a second connection was served while the socket held the only place: {waiting:?}");
    socket.close(None).await.unwrap();
    drop(socket);
    assert!(web::until_closed(address, request, Duration::from_secs(5)).await.unwrap().starts_with("HTTP/1.1 200"));
}

/// The server's write-stall timeout ends a connection whose client takes nothing of a write. A
/// socket that is quiet has no such write: it lives across any number of timeouts, whether its
/// client reads the pings as they come or leaves them lying for a while, and it still answers.
#[tokio::test(flavor = "current_thread")]
async fn a_healthy_websocket_outlives_the_write_stall_timeout() {
    let stall = Duration::from_millis(300);
    let limits = server::Limits { write_stall_timeout: stall, ..server::Limits::default() };
    let (_dir, app, address, _clock) = served_under(Duration::from_millis(100), limits, Some("http://localhost:3000")).await;
    let (mut socket, _) = open(address, "http://localhost:3000").await.unwrap();
    assert_eq!(next(&mut socket).await["type"], "welcome");
    let started = std::time::Instant::now();
    let mut pings = 0;
    while started.elapsed() < stall * 4 {
        assert_eq!(next(&mut socket).await["type"], "ping");
        pings += 1;
    }
    assert!(pings >= 4, "{pings} pings in four timeouts, at one every 50 ms");
    tokio::time::sleep(stall * 4).await; // the pings of these timeouts wait in the socket's buffers
    let id = identifier(&app, "user_1:bot_updates");
    command(&mut socket, "subscribe", &id).await;
    assert_eq!(next_event(&mut socket).await, json!({ "identifier": id, "type": "confirm_subscription" }));
    assert_eq!(app.hub.open(OWNER), 1, "the same connection, still open after eight timeouts");
}

/// Whether the server ends the connection within three seconds: pings may still arrive, then a
/// close, an error or the end of the stream.
async fn closed(socket: &mut Socket) -> bool {
    let ended = async {
        while let Some(Ok(message)) = socket.next().await {
            if matches!(message, Message::Close(_)) { break; }
        }
    };
    tokio::time::timeout(Duration::from_secs(3), ended).await.is_ok()
}

#[tokio::test(flavor = "current_thread")]
async fn a_message_larger_than_any_command_ends_the_connection() {
    let (_dir, app, address) = served().await;
    // A signed-in browser needs no signed name to get this far. The server reads the length from the
    // frame header and stops there; it never holds the megabyte.
    let (mut socket, _) = open(address, "http://localhost:3000").await.unwrap();
    next(&mut socket).await;
    let _ = socket.send(Message::Text("x".repeat(1024 * 1024).into())).await; // the server may hang up mid-write
    assert!(closed(&mut socket).await, "an oversized message is not read, parsed or answered");

    // One byte over the limit is over; a real command is some 200 bytes and goes through.
    let (mut socket, _) = open(address, "http://localhost:3000").await.unwrap();
    next(&mut socket).await;
    let id = identifier(&app, "user_1:bot_updates");
    assert!(json!({ "command": "subscribe", "identifier": id }).to_string().len() < cable::MAX_MESSAGE_BYTES / 8);
    command(&mut socket, "subscribe", &id).await;
    assert_eq!(next_event(&mut socket).await["type"], "confirm_subscription");
    socket.send(Message::Text("x".repeat(cable::MAX_MESSAGE_BYTES + 1).into())).await.unwrap();
    assert!(closed(&mut socket).await);
}

#[tokio::test(flavor = "current_thread")]
async fn a_connection_holds_a_bounded_number_of_subscriptions() {
    let (_dir, app, address) = served().await;
    let (mut socket, _) = open(address, "http://localhost:3000").await.unwrap();
    next(&mut socket).await;
    for n in 0..cable::MAX_SUBSCRIPTIONS {
        command(&mut socket, "subscribe", &identifier(&app, &format!("stream_{n}"))).await;
        assert_eq!(next_event(&mut socket).await["type"], "confirm_subscription", "subscription {n}");
    }
    command(&mut socket, "subscribe", &identifier(&app, "one_more")).await;
    assert!(closed(&mut socket).await, "the subscription over the limit ends the connection");
}

#[tokio::test(flavor = "current_thread")]
async fn only_a_signed_in_browser_may_connect() {
    let (dir, app, address) = served().await;
    let origin = "http://localhost:3000";
    assert_eq!(open_as(address, origin, None).await.err(), Some(401), "no cookie");
    assert_eq!(open_as(address, origin, Some("junk")).await.err(), Some(401), "not a cookie of ours");
    let signed_out = session::seal(&app.keys.session, &SessionData { csrf: Some("c3Jm".into()), ..SessionData::default() }, app.now());
    assert_eq!(open_as(address, origin, Some(&signed_out)).await.err(), Some(401), "a session, but nobody signed in (the login page's)");
    assert_eq!(open_as(address, origin, Some(&signed_in(&app, 99))).await.err(), Some(401), "no such user");
    let owed = SessionData { pending: Some(session::Pending { user_id: SECOND, started_at: app.now().timestamp(), salt: "unused".into() }), ..SessionData::default() };
    assert_eq!(open_as(address, origin, Some(&session::seal(&app.keys.session, &owed, app.now()))).await.err(), Some(401), "a second-factor step still owed is not a sign-in");

    // Devise's per-request check, as on a page: each of these ends a session that was signed in.
    let second = signed_in(&app, SECOND);
    assert!(open_as(address, origin, Some(&second)).await.is_ok());
    assert!(open_as(address, origin, Some(&format!("junk; _deltabadger_rust_session={second}"))).await.is_ok(), "a planted cookie of our name before the real one");
    let db = rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap();
    for (what, change, undo) in [
        ("locked", "locked_at = '2026-09-10 12:00:00'", "locked_at = NULL"),
        ("unconfirmed", "confirmed_at = NULL", "confirmed_at = '2026-01-01 00:00:00'"),
        ("password changed", "encrypted_password = '$2a$04$ANOTHERSALTANOTHERSALTANOTHERSALTANOTHERSALTANOTHERSALT0'", "encrypted_password = encrypted_password"),
    ] {
        db.execute(&format!("UPDATE users SET {change} WHERE id = {SECOND}"), []).unwrap();
        assert_eq!(open_as(address, origin, Some(&second)).await.err(), Some(401), "{what}");
        db.execute(&format!("UPDATE users SET {undo} WHERE id = {SECOND}"), []).unwrap();
    }
    assert!(open(address, origin).await.is_ok(), "the owner was never affected");
}

#[tokio::test(flavor = "current_thread")]
async fn a_user_at_the_connection_limit_takes_nothing_from_another_user() {
    let (_dir, app, address) = served().await;
    let origin = "http://localhost:3000";
    let mut tabs = Vec::new();
    for _ in 0..cable::MAX_CONNECTIONS_PER_USER {
        tabs.push(open(address, origin).await.unwrap().0);
    }
    assert_eq!(open(address, origin).await.err(), Some(503), "one more than the user's limit is refused before the upgrade");
    assert!(open_as(address, origin, Some(&signed_in(&app, SECOND))).await.is_ok(), "the second user is not affected");
    drop(tabs.pop()); // a tab closes
    let mut reopened = false;
    for _ in 0..40 {
        if open(address, origin).await.is_ok() { reopened = true; break; }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(reopened, "a closed connection gives its place back");
}

/// A connection lives longer than the request that authenticated it. Each one asks again, every
/// `cable_recheck` (100 ms here, 60 seconds outside tests), whether its session would still open it.
#[tokio::test(flavor = "current_thread")]
async fn an_open_connection_ends_when_its_session_would_no_longer_authenticate() {
    let (dir, app, address, clock) = served_with(Duration::from_millis(100)).await;
    let origin = "http://localhost:3000";
    let db = rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap();
    let (mut owner, _) = open(address, origin).await.unwrap();
    assert_eq!(next(&mut owner).await["type"], "welcome");

    let (mut second, _) = open_as(address, origin, Some(&signed_in(&app, SECOND))).await.unwrap();
    db.execute("UPDATE users SET encrypted_password = ?1 WHERE id = ?2", (NEW_HASH, SECOND)).unwrap();
    assert!(closed(&mut second).await, "a password change ends the sockets the old session opened");

    let (mut second, _) = open_as(address, origin, Some(&signed_in_with(&app, SECOND, NEW_HASH))).await.unwrap();
    db.execute("UPDATE users SET locked_at = '2026-09-10 12:00:00' WHERE id = ?1", [SECOND]).unwrap();
    assert!(closed(&mut second).await, "so does a lock");

    assert_eq!(next(&mut owner).await["type"], "ping", "the owner's connection was never touched");
    clock.set(web::at("2026-10-10T12:00:30Z"));
    assert!(closed(&mut owner).await, "and a connection does not outlive its cookie: 30 days after the session was written");
}

/// A client that stops reading and keeps asking for subscriptions that are rejected, until the
/// rejections have nowhere to go: the server's writer is blocked, and so, soon after, is this
/// client's own. (Each rejection echoes an identifier of 3,000 bytes; the buffers between the two
/// ends hold a few megabytes.)
async fn jam(socket: &mut Socket) {
    let forged = json!({ "channel": "Turbo::StreamsChannel", "signed_stream_name": "x".repeat(3000) }).to_string();
    let flood = async {
        while socket.send(Message::Text(json!({ "command": "subscribe", "identifier": forged }).to_string().into())).await.is_ok() {}
    };
    assert!(tokio::time::timeout(Duration::from_secs(2), flood).await.is_err(), "the server went on accepting commands for two seconds");
}

/// Whether `user`'s connections are all gone within `within`, by the hub's own count.
async fn gone(app: &App, user: i64, within: Duration) -> bool {
    let wait = async { while app.hub.open(user) > 0 { tokio::time::sleep(Duration::from_millis(20)).await; } };
    tokio::time::timeout(within, wait).await.is_ok()
}

/// Revocation must not wait for a write. A connection whose client reads nothing has its writer
/// blocked, and is closed all the same when the periodic check finds its password changed.
#[tokio::test(flavor = "current_thread")]
async fn a_connection_whose_client_stopped_reading_is_still_closed_when_its_password_changes() {
    let (dir, app, address, _clock) = served_with(Duration::from_millis(100)).await;
    let (mut stuck, _) = open_as(address, "http://localhost:3000", Some(&signed_in(&app, SECOND))).await.unwrap();
    jam(&mut stuck).await;
    assert_eq!(app.hub.open(SECOND), 1, "blocked, and alive");
    let db = rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap();
    db.execute("UPDATE users SET encrypted_password = ?1 WHERE id = ?2", (NEW_HASH, SECOND)).unwrap();
    assert!(gone(&app, SECOND, Duration::from_secs(3)).await, "the recheck ended the task although its write never finished");
}

/// Without any revocation: a write that cannot finish ends the connection after `SEND_DEADLINE`.
#[tokio::test(flavor = "current_thread")]
async fn a_write_that_cannot_finish_ends_the_connection() {
    let (_dir, app, address, _clock) = served_with(Duration::from_secs(3600)).await;
    let (mut stuck, _) = open_as(address, "http://localhost:3000", Some(&signed_in(&app, SECOND))).await.unwrap();
    jam(&mut stuck).await;
    assert!(!gone(&app, SECOND, cable::SEND_DEADLINE / 2).await, "not before the deadline");
    assert!(gone(&app, SECOND, cable::SEND_DEADLINE * 2).await, "a client that reads nothing does not hold a task for ever");
}

/// One broadcast is one write per identifier subscribed to its stream, and a page may subscribe to
/// one stream under several identifiers. The first write that misses its deadline ends the
/// connection: the writes still owed are not tried, each for another deadline.
#[tokio::test(flavor = "current_thread")]
async fn a_broadcast_to_a_client_that_stopped_reading_ends_the_connection_at_the_first_missed_deadline() {
    let (_dir, app, address, _clock) = served_with(Duration::from_secs(3600)).await;
    let (mut socket, _) = open_as(address, "http://localhost:3000", Some(&signed_in(&app, SECOND))).await.unwrap();
    next(&mut socket).await;
    let signed = cable::signed_stream_name(&app.keys.streams, "user_2:bot_updates");
    for n in 0..8 {
        let id = json!({ "channel": "Turbo::StreamsChannel", "signed_stream_name": signed, "n": n }).to_string();
        command(&mut socket, "subscribe", &id).await;
        assert_eq!(next_event(&mut socket).await["type"], "confirm_subscription", "identifier {n}, the same stream");
    }
    // From here the client reads nothing. Four broadcasts of a megabyte are 32 writes of a megabyte,
    // far more than the buffers between the two ends hold: one of the first writes blocks.
    for _ in 0..4 {
        app.hub.broadcast("user_2:bot_updates", &"x".repeat(1024 * 1024));
    }
    // The write that is blocked gets one deadline. On this machine the connection was gone about
    // 10.06 seconds later in nearly every run and 15.2 in a few: now and then a blocked megabyte
    // still gets through after some five seconds (the kernel probing the full window, it seems),
    // and the deadline of the next write starts then. With a deadline for each of the thirty-odd
    // writes still owed it would live for minutes.
    let blocked_at = std::time::Instant::now();
    assert!(gone(&app, SECOND, cable::SEND_DEADLINE * 3).await, "one deadline, not one for every write still owed");
    assert!(blocked_at.elapsed() > cable::SEND_DEADLINE / 2, "and not before the deadline: {:?}", blocked_at.elapsed());
}

/// Sixteen sockets opened with a cookie from before a password change must not keep the user out.
/// Here the periodic check is an hour away: the new connection itself makes room. One of the
/// sixteen has stopped reading, so its writer is blocked when it is told to go.
#[tokio::test(flavor = "current_thread")]
async fn a_17th_connection_succeeds_after_the_16_stale_ones_are_invalidated() {
    let (dir, app, address, _clock) = served_with(Duration::from_secs(3600)).await;
    let origin = "http://localhost:3000";
    let stolen = signed_in(&app, SECOND);
    let mut held = Vec::new();
    for _ in 0..cable::MAX_CONNECTIONS_PER_USER {
        held.push(open_as(address, origin, Some(&stolen)).await.unwrap().0);
    }
    jam(&mut held[0]).await;
    assert_eq!(open_as(address, origin, Some(&stolen)).await.err(), Some(503), "the user is at the limit");

    let db = rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap();
    db.execute("UPDATE users SET encrypted_password = ?1 WHERE id = ?2", (NEW_HASH, SECOND)).unwrap();
    let recovered = signed_in_with(&app, SECOND, NEW_HASH);
    assert_eq!(open_as(address, origin, Some(&stolen)).await.err(), Some(401), "the old cookie opens nothing any more");
    let (mut seventeenth, _) = open_as(address, origin, Some(&recovered)).await.expect("the 16 stale connections gave their places back");
    assert_eq!(app.hub.open(SECOND), 1, "the new connection was admitted only after every one of the sixteen tasks had ended");
    for socket in &mut held {
        assert!(closed(socket).await, "and each of them was closed, the blocked one too");
    }
    assert_eq!(next(&mut seventeenth).await["type"], "welcome");

    // The limit itself still holds for connections that are good.
    let mut good = vec![seventeenth];
    for _ in 1..cable::MAX_CONNECTIONS_PER_USER {
        good.push(open_as(address, origin, Some(&recovered)).await.unwrap().0);
    }
    assert_eq!(open_as(address, origin, Some(&recovered)).await.err(), Some(503));
}

/// The ceiling for the whole process, without 256 sockets: the count the upgrade consults.
#[test]
fn the_process_has_a_ceiling_whoever_holds_the_connections() {
    let hub = cable::Hub::default();
    let enter = |user: i64| hub.enter(user, "salt", i64::MAX);
    let users = (cable::MAX_CONNECTIONS / cable::MAX_CONNECTIONS_PER_USER) as i64;
    let mut first_place = None;
    for user in 1..=users {
        for _ in 0..cable::MAX_CONNECTIONS_PER_USER { first_place = first_place.or(enter(user).map(|(id, _)| id)); }
        assert!(enter(user).is_none(), "user {user} is at its own limit");
    }
    assert!(enter(users + 1).is_none(), "the process is full: a user with no connection is refused too");
    hub.leave(1, first_place.unwrap());
    hub.leave(1, first_place.unwrap()); // giving a place back twice gives back one
    assert!(enter(users + 1).is_some(), "a place given back is anyone's");
    assert!(enter(1).is_none(), "and the process is full again");

}

/// A connection told to close is counted until its task has ended: the count is never less than
/// the connections that are alive. (The upgrade waits for the places; see `connect`.)
#[tokio::test(flavor = "current_thread")]
async fn a_place_is_given_back_when_its_connection_has_ended_not_when_it_is_told_to_close() {
    let hub = cable::Hub::default();
    let stale: Vec<_> = (0..cable::MAX_CONNECTIONS_PER_USER).map(|_| hub.enter(7, "old salt", i64::MAX).unwrap()).collect();
    assert_eq!(hub.evict_stale(7, "old salt", 0), 0, "all sixteen are good for this salt");
    assert_eq!(hub.evict_stale(7, "new salt", 0), cable::MAX_CONNECTIONS_PER_USER, "the password changed: all sixteen are told to close");
    for (_, told) in &stale {
        assert!(tokio::time::timeout(Duration::from_millis(50), told.notified()).await.is_ok(), "each got the signal");
    }
    assert_eq!(hub.open(7), cable::MAX_CONNECTIONS_PER_USER, "told, and still counted: they are still being torn down");
    assert!(hub.enter(7, "new salt", i64::MAX).is_none(), "so there is no room yet");
    for (index, (id, _)) in stale.iter().enumerate() {
        hub.leave(7, *id); // the connection's task has ended
        assert_eq!(hub.open(7), cable::MAX_CONNECTIONS_PER_USER - index - 1);
    }
    assert!(hub.enter(7, "new salt", 100).is_some(), "now there is");
    assert_eq!((hub.evict_stale(7, "new salt", 99), hub.evict_stale(7, "new salt", 100)), (0, 1), "a cookie that ran out at 100 is stale at 100");
}

#[test]
fn stream_names_are_signed_in_v2_shape_under_our_own_key() {
    let key = [7u8; 32];
    let signed = cable::signed_stream_name(&key, "user_7:bot_updates");
    let recorded = common::vectors()["turbo"]["stream_from"].as_str().unwrap().to_string();
    let v2_signed = recorded.split("signed-stream-name=\"").nth(1).unwrap().split('"').next().unwrap();
    assert_eq!(signed.split("--").next(), v2_signed.split("--").next(), "the data part is base64 of the JSON string, as in 2.x");
    assert_eq!(cable::verified_stream_name(&key, &signed).as_deref(), Some("user_7:bot_updates"));
    assert_eq!(cable::verified_stream_name(&key, v2_signed), None, "a name 2.x signed is not ours");
    assert_eq!(cable::verified_stream_name(&[8u8; 32], &signed), None);
    assert_eq!(cable::stream_source(&key, "user_7:bot_updates").replace(&signed, v2_signed), recorded, "the element is turbo_stream_from's");
}

/// Real HTTP writes and authenticated subscriptions share the normal pipeline.
#[tokio::test(flavor = "current_thread")]
async fn action_committed_fragments_are_private_and_failures_and_noops_are_silent() -> Result<(), Box<dyn std::error::Error>> {
    use common::{seed, web::{Browser, Csrf}};
    let (_dir, opened, seeded) = common::install_alpaca();
    opened.primary.execute("UPDATE users SET encrypted_password=?1,confirmed_at='2026-01-01 00:00:00',wash_sale_enabled=0", [HASH])?;
    opened.primary.execute("INSERT INTO users(email,encrypted_password,confirmed_at,created_at,updated_at) VALUES('other@example.com',?1,?2,?2,?2)", (HASH,"2026-01-01 00:00:00"))?;
    let mut spec = seed::BotSpec::weekly(5.0, "2026-09-10 12:00:00");
    spec.status = 2;
    let bot = seed::insert_bot(&opened.primary, &seeded, &spec);
    opened.primary.execute("UPDATE bots SET label='Action test' WHERE id=?1",[bot])?;
    let env = |name: &str| match name { "SECRET_KEY_BASE" => Some("engine-test-secret".to_string()), "APP_ROOT_URL" => Some("http://localhost:3000".to_string()), _ => None };
    let app = App::new(Config::from_env(&env).map_err(|e|format!("{e:?}"))?, &env, opened.primary, TestClock::at("2026-09-10T12:00:30Z")).map_err(|e|format!("{e:?}"))?;
    // No market data: the figures stay cold, and a subscription asks for no publication (`loading::resubscribed`), so
    // only the actions' own fragments are broadcast.
    let app = app.with_figure_source(deltabadger::web::figure::loading::Source::Disabled).map_err(|e|format!("{e:?}"))?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(server::serve_on(listener,app.clone(),server::Limits::default()));
    struct Abort(tokio::task::JoinHandle<Result<(), deltabadger::web::WebError>>);
    impl Drop for Abort { fn drop(&mut self) { self.0.abort(); } }
    let _server = Abort(server);
    let (mut owner, _) = open_as(address,"http://localhost:3000",Some(&signed_in(&app,1))).await.map_err(|s|format!("owner socket {s}"))?;
    next(&mut owner).await;
    let stream = identifier(&app,"user_1:bot_updates");
    command(&mut owner,"subscribe",&stream).await;
    assert_eq!(next_event(&mut owner).await["type"],"confirm_subscription");
    let (mut other, _) = open_as(address,"http://localhost:3000",Some(&signed_in(&app,2))).await.map_err(|s|format!("other socket {s}"))?;
    next(&mut other).await;
    command(&mut other,"subscribe",&stream).await;
    assert_eq!(next_event(&mut other).await["type"],"reject_subscription");
    let mut browser = Browser { cookie: Some(signed_in(&app,1)), page: None };
    assert_eq!(browser.get(&app,&format!("/bots/{bot}")).await.status,200);
    let headers = [("accept","text/vnd.turbo-stream.html")];
    let start = browser.send(&app,"PATCH",&format!("/bots/{bot}/start?start_fresh=true"),None,Csrf::Header,&headers).await;
    assert_eq!(start.status,200,"{}",start.body);
    for target in ["status_bar", "progress_bar", "status_button", "tile_status_button", "columns"] {
        let event = next_event(&mut owner).await;
        let body = event["message"].as_str().ok_or("missing broadcast body")?;
        assert!(body.contains(&format!("{target}_bots_dca_multi_asset_{bot}")),"{body}");
        if target == "columns" { assert!(body.contains("add_class") && body.contains("bot-locked")); }
    }
    let refused = browser.send(&app,"PATCH",&format!("/bots/{bot}/start"),None,Csrf::Header,&headers).await;
    assert_eq!(refused.status,422);
    let noop = browser.send(&app,"DELETE",&format!("/bots/{bot}/archive"),None,Csrf::Header,&headers).await;
    assert_eq!(noop.status,200);
    // A marker on the same ordered stream proves neither response queued a status fragment.
    app.hub.broadcast("user_1:bot_updates","action-test-marker");
    assert_eq!(next_event(&mut owner).await["message"],"action-test-marker");
    let stopped=browser.send(&app,"PATCH",&format!("/bots/{bot}/stop"),None,Csrf::Header,&headers).await;
    assert_eq!(stopped.status,200);
    for target in ["status_bar", "progress_bar", "status_button", "tile_status_button", "columns"] {
        let event=next_event(&mut owner).await;
        let body=event["message"].as_str().ok_or("stopped broadcast")?;
        assert!(body.contains(&format!("{target}_bots_dca_multi_asset_{bot}")));
        assert!(!body.contains("authenticity_token"),"broadcasts have no session token");
    }
    app.db(move |c| {
        c.execute("UPDATE bots SET started_at='2026-09-10 12:00:00',settings_changed_at=NULL,transient_data=json_set(transient_data,'$.last_action_job_at','2026-09-10T12:00:01Z') WHERE id=?1",[bot])?;
        c.execute("INSERT INTO transactions(bot_id,exchange_id,side,status,external_status,order_type,transaction_type,quote_amount_exec,amount_exec,price,base_asset_id,quote_asset_id,created_at,updated_at) VALUES(?1,?2,0,0,2,1,'REGULAR','5','0.0001','50000',?3,?4,'2026-09-10 12:00:02','2026-09-10 12:00:02')",(bot,seeded.exchange_id,seeded.btc,seeded.quote))?;
        Ok(())
    }).await.map_err(|e|format!("{e:?}"))?;
    let continued=browser.send(&app,"PATCH",&format!("/bots/{bot}/start?start_fresh=false"),None,Csrf::Header,&headers).await;
    assert_eq!(continued.status,200,"{}",continued.body);
    // Continue defers its status bar until the engine consumes the scheduling request.
    for target in ["status_button", "tile_status_button", "columns"] {
        let event=next_event(&mut owner).await;
        assert!(event["message"].as_str().ok_or("continue broadcast")?.contains(&format!("{target}_bots_dca_multi_asset_{bot}")));
    }
    app.hub.broadcast("user_1:bot_updates","continue-marker");
    assert_eq!(next_event(&mut owner).await["message"],"continue-marker");
    // The engine takes the request (engine::run::continue_start): then the bars follow, as
    // Bot::BroadcastAfterScheduledActionJob sends them once 2.x's job is enqueued.
    app.db(move |c| { c.execute("UPDATE bots SET transient_data=json_remove(transient_data,'$.rust_continue_start') WHERE id=?1",[bot])?; Ok(()) })
        .await.map_err(|e|format!("{e:?}"))?;
    for target in ["status_bar", "progress_bar"] {
        let event = tokio::time::timeout(std::time::Duration::from_secs(10), next_event(&mut owner)).await.map_err(|_|format!("no {target} after the engine scheduled the continue"))?;
        let body = event["message"].as_str().ok_or("scheduled broadcast")?;
        assert!(body.contains(&format!("target=\"{target}_bots_dca_multi_asset_{bot}\"")),"{body}");
        assert!(!body.contains("authenticity_token"));
    }
    app.hub.broadcast("user_1:bot_updates","scheduled-marker");
    assert_eq!(next_event(&mut owner).await["message"],"scheduled-marker");
    owner.close(None).await?;
    other.close(None).await?;
    Ok(())
}

/// A connection whose client stops reading for a while, during publications larger than the old 256-message channel
/// and with large charts among them: it stays open, and ends with the latest payload of every target. Its mailbox holds
/// one payload per target (each newer `replace` supersedes the pending one), so three rounds of 300 never exceed
/// `MAILBOX_ENTRIES`; a second user's connection, reading all along, receives its own stream's payload at once.
#[tokio::test(flavor = "current_thread")]
async fn a_connection_that_stops_reading_keeps_its_place_and_ends_with_the_latest_of_every_target() {
    let (_dir, app, address) = served().await;
    let stream = "user_1:bot_updates";
    let (mut slow, _) = open(address, "http://localhost:3000").await.unwrap();
    next(&mut slow).await;
    let id = identifier(&app, stream);
    command(&mut slow, "subscribe", &id).await;
    assert_eq!(next_event(&mut slow).await["type"], "confirm_subscription");
    let (mut other, _) = open_as(address, "http://localhost:3000", Some(&signed_in(&app, SECOND))).await.unwrap();
    next(&mut other).await;
    let other_id = identifier(&app, &format!("user_{SECOND}:bot_updates"));
    command(&mut other, "subscribe", &other_id).await;
    assert_eq!(next_event(&mut other).await["type"], "confirm_subscription");
    let chart = "x".repeat(20_000);
    for round in ["first", "second", "third"] {
        for target in 0..300 {
            app.hub.broadcast(stream, &format!("<turbo-stream action=\"replace\" target=\"t{target}\"><template>{round}{chart}</template></turbo-stream>"));
        }
        // The slow client reads nothing while the server's writes to it back up; the other user is served meanwhile.
        app.hub.broadcast(&format!("user_{SECOND}:bot_updates"), &format!("<turbo-stream action=\"replace\" target=\"tile\"><template>{round}</template></turbo-stream>"));
        assert!(next_event(&mut other).await["message"].as_str().unwrap().contains(round), "another user's connection waited on the slow one");
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    app.hub.broadcast(stream, "done");
    let mut latest = std::collections::BTreeMap::new();
    loop {
        let message = next_event(&mut slow).await;
        let html = message["message"].as_str().expect("the slow connection stays open").to_string();
        if html == "done" { break; }
        let target = html.split("target=\"").nth(1).and_then(|rest| rest.split('"').next()).unwrap().to_string();
        latest.insert(target, html);
    }
    assert_eq!(latest.len(), 300);
    assert!(latest.values().all(|html| html.contains("<template>third")), "every target ends with the latest payload");
}

#[test]
fn a_mailbox_supersedes_only_a_pending_replace_of_the_same_stream_and_target() {
    let mailbox = cable::Mailbox::default();
    mailbox.listen("s");
    let post = |html: &str| mailbox.post(&"s".into(), &html.into());
    post("<turbo-stream action=\"replace\" target=\"a\"><template>1</template></turbo-stream>");
    post("<turbo-stream action=\"remove\" target=\"b\"></turbo-stream>");
    post("<turbo-stream action=\"replace\" target=\"a\"><template>2</template></turbo-stream>");
    post("<turbo-stream action=\"append\" target=\"a\"><template>3</template></turbo-stream>");
    post("<turbo-stream action=\"replace\" target=\"a\"><template>x</template></turbo-stream><turbo-stream action=\"remove\" target=\"c\"></turbo-stream>");
    mailbox.post(&"elsewhere".into(), &"<turbo-stream action=\"replace\" target=\"a\"><template>no</template></turbo-stream>".into());
    assert_eq!(mailbox.pending(), vec![
        "<turbo-stream action=\"remove\" target=\"b\"></turbo-stream>".to_string(),
        "<turbo-stream action=\"replace\" target=\"a\"><template>2</template></turbo-stream>".into(),
        "<turbo-stream action=\"append\" target=\"a\"><template>3</template></turbo-stream>".into(),
        "<turbo-stream action=\"replace\" target=\"a\"><template>x</template></turbo-stream><turbo-stream action=\"remove\" target=\"c\"></turbo-stream>".into(),
    ], "one replace of one target is superseded; appends, removes, several elements and other streams are not");
}

/// A connection whose writer is blocked on a client that reads nothing, while publication goes on: past either bound its
/// mailbox drops what it holds and keeps nothing more, however much is published after, so the hub never holds more
/// than the bounds. The connection is closed when the blocked write's deadline ends.
#[tokio::test(flavor = "current_thread")]
async fn a_mailbox_past_its_bounds_keeps_nothing_while_its_writer_is_blocked() {
    let (_dir, app, address) = served().await;
    let stream = "user_1:bot_updates";
    let (mut slow, _) = open(address, "http://localhost:3000").await.unwrap();
    next(&mut slow).await;
    command(&mut slow, "subscribe", &identifier(&app, stream)).await;
    assert_eq!(next_event(&mut slow).await["type"], "confirm_subscription");
    // From here the client reads nothing. Eight megabytes are more than the buffers between the two ends hold.
    let big = "x".repeat(1024 * 1024);
    for target in 0..8 {
        app.hub.broadcast(stream, &format!("<turbo-stream action=\"replace\" target=\"big{target}\"><template>{big}</template></turbo-stream>"));
    }
    tokio::time::sleep(Duration::from_millis(500)).await; // the writer takes payloads until one of its writes blocks
    assert_eq!(app.hub.open(OWNER), 1, "blocked, and alive");
    let bounded = |app: &App| { let (_, payloads, bytes) = app.hub.held(); assert!(payloads <= cable::MAILBOX_ENTRIES && bytes <= cable::MAILBOX_BYTES, "{payloads} payloads, {bytes} bytes"); };
    for target in 0..2 * cable::MAILBOX_ENTRIES {
        app.hub.broadcast(stream, &format!("<turbo-stream action=\"replace\" target=\"t{target}\"><template>{target}</template></turbo-stream>"));
        bounded(&app);
    }
    for target in 0..40 {
        app.hub.broadcast(stream, &format!("<turbo-stream action=\"replace\" target=\"chart{target}\"><template>{big}</template></turbo-stream>"));
        bounded(&app);
    }
    assert_eq!(app.hub.held(), (1, 0, 0), "past its bounds, the mailbox keeps nothing");
    assert_eq!(app.hub.open(OWNER), 1, "the write in hand is still blocked");
    assert!(gone(&app, OWNER, cable::SEND_DEADLINE * 3).await, "closed when the blocked write's deadline ended");
    assert_eq!(app.hub.held(), (0, 0, 0));
}

/// Connections that open and close while nothing is broadcast leave nothing in the hub.
#[tokio::test(flavor = "current_thread")]
async fn connections_that_come_and_go_without_a_broadcast_leave_no_mailbox_behind() {
    let (_dir, app, address) = served().await;
    for _ in 0..40 {
        let (mut socket, _) = open(address, "http://localhost:3000").await.unwrap();
        next(&mut socket).await;
        assert_eq!(app.hub.held().0, 1);
        socket.close(None).await.unwrap();
        assert!(gone(&app, OWNER, Duration::from_secs(5)).await);
        assert_eq!(app.hub.held().0, 0, "a closed connection's mailbox stayed in the hub");
    }
}

/// A bot's page stream is its user's only, as a `user_<id>` stream is: the name the bot's page carries is refused on
/// another user's connection, as a name that does not verify is, and confirmed on its owner's.
#[tokio::test(flavor = "current_thread")]
async fn a_bots_page_stream_is_confirmed_only_on_its_users_connections() -> Result<(), Box<dyn std::error::Error>> {
    use common::{seed, web::Browser};
    let (_dir, opened, seeded) = common::install_alpaca();
    opened.primary.execute("UPDATE users SET encrypted_password=?1,confirmed_at='2026-01-01 00:00:00',wash_sale_enabled=0", [HASH])?;
    opened.primary.execute("INSERT INTO users(email,encrypted_password,confirmed_at,created_at,updated_at) VALUES('other@example.com',?1,?2,?2,?2)", (HASH,"2026-01-01 00:00:00"))?;
    let mut spec = seed::BotSpec::weekly(5.0, "2026-09-10 12:00:00");
    spec.status = 2;
    let bot = seed::insert_bot(&opened.primary, &seeded, &spec);
    opened.primary.execute("UPDATE bots SET label='Owned' WHERE id=?1", [bot])?;
    let env = |name: &str| match name { "SECRET_KEY_BASE" => Some(web::SECRET.to_string()), "APP_ROOT_URL" => Some("http://localhost:3000".to_string()), _ => None };
    let app = App::new(Config::from_env(&env).map_err(|e|format!("{e:?}"))?, &env, opened.primary, TestClock::at("2026-09-10T12:00:30Z")).map_err(|e|format!("{e:?}"))?
        .with_figure_source(deltabadger::web::figure::loading::Source::Disabled).map_err(|e|format!("{e:?}"))?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(server::serve_on(listener, app.clone(), server::Limits::default()));
    // The bot's own stream, signed as its page names it.
    let mut browser = Browser { cookie: Some(signed_in(&app, OWNER)), page: None };
    let page = browser.get(&app, &format!("/bots/{bot}")).await;
    assert_eq!(page.status, 200);
    let signed = page.body.split("signed-stream-name=\"").skip(1).filter_map(|rest| rest.split('"').next())
        .find(|signed| cable::verified_stream_name(&app.keys.streams, signed).is_some_and(|name| !name.starts_with("user_") && name.ends_with(":bot_updates")))
        .ok_or("the bot page subscribes to its bot's stream")?.to_string();
    let identifier = json!({ "channel": "Turbo::StreamsChannel", "signed_stream_name": signed }).to_string();
    let (mut other, _) = open_as(address, "http://localhost:3000", Some(&signed_in(&app, SECOND))).await.map_err(|s| format!("other socket {s}"))?;
    next(&mut other).await;
    command(&mut other, "subscribe", &identifier).await;
    assert_eq!(next_event(&mut other).await["type"], "reject_subscription", "another user's bot");
    let (mut owner, _) = open_as(address, "http://localhost:3000", Some(&signed_in(&app, OWNER))).await.map_err(|s| format!("owner socket {s}"))?;
    next(&mut owner).await;
    command(&mut owner, "subscribe", &identifier).await;
    assert_eq!(next_event(&mut owner).await["type"], "confirm_subscription", "the owner's bot");
    server.abort();
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn completion_notifications_reach_only_the_owners_cable_stream() {
    let (_dir, app, address) = served().await;
    let (mut owner, _) = open(address, "http://localhost:3000").await.unwrap();
    let (mut second, _) = open_as(address, "http://localhost:3000", Some(&signed_in(&app, SECOND))).await.unwrap();
    next(&mut owner).await;
    next(&mut second).await;
    for (socket, stream) in [(&mut owner, "user_1:sync"), (&mut second, "user_2:sync")] {
        command(socket, "subscribe", &identifier(&app, stream)).await;
        assert_eq!(next_event(socket).await["type"], "confirm_subscription");
    }
    app.job_notifications().imported(OWNER);
    app.job_notifications().ledger_done(OWNER);
    app.hub.broadcast("user_1:sync", "end");
    app.hub.broadcast("user_2:sync", "foreign-end");
    let fixture: Value = serde_json::from_str(include_str!("fixtures/tracker_completion.json")).unwrap();
    // The import toast is web::sync_status's (its own stream): the tracker's stream carries only its refreshes.
    assert_eq!(next_event(&mut owner).await["message"], fixture["records"]["ledger_1"][0][1]);
    assert_eq!(next_event(&mut owner).await["message"], fixture["records"]["ledger_1"][0][1]);
    assert_eq!(next_event(&mut owner).await["message"], "end", "exactly one of each");
    assert_eq!(next_event(&mut second).await["message"], "foreign-end");
    owner.close(None).await.unwrap();
    second.close(None).await.unwrap();
}

/// The import toast (web::sync_status): a page that subscribes to its owner's stream is sent the state then (nothing under
/// way: its toast, if a page still shows one, goes); another user's stream is refused.
#[tokio::test(flavor = "current_thread")]
async fn a_page_following_the_import_toast_gets_its_state_on_subscribing() {
    let (_dir, app, address) = served().await;
    let (mut owner, _) = open(address, "http://localhost:3000").await.unwrap();
    next(&mut owner).await;
    command(&mut owner, "subscribe", &identifier(&app, "user_1:sync_status")).await;
    let events = [next_event(&mut owner).await, next_event(&mut owner).await];
    assert!(events.iter().any(|e| e["type"] == "confirm_subscription"), "{events:?}");
    assert!(events.iter().any(|e| e["message"] == r#"<turbo-stream action="remove" target="sync-progress"></turbo-stream>"#), "{events:?}");
    command(&mut owner, "subscribe", &identifier(&app, "user_2:sync_status")).await;
    assert_eq!(next_event(&mut owner).await["type"], "reject_subscription");
    owner.close(None).await.unwrap();
}

/// A page shown again posts /broadcasts/wake_dispatcher under its own locale; the working bots' status bars it brings
/// (Bot::BroadcastAfterScheduledActionJob) are rendered as the owner sees them (Bot#with_user_locale), since every tab of
/// theirs hears them: a German owner's bars are German from /en/ as from /de/, and an English owner's are not.
#[tokio::test(flavor = "current_thread")]
async fn wake_dispatcher_bars_are_in_the_owners_locale_whatever_the_request_s() {
    use common::seed::{self, BotSpec};
    const HASH: &str = "$2a$04$abcdefghijklmnopqrstuuKq8n2RkM1bXh0Zc3TtYw5LpJv7dEoGi";
    let dir = common::baseline_install();
    let c = rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap();
    let s = seed::seed_kraken(&c, &seed::cipher());
    let bot = seed::insert_bot(&c, &s, &BotSpec::weekly(60.0, "2026-09-01 10:00:00"));
    c.execute("UPDATE users SET encrypted_password = ?1, confirmed_at = '2026-01-01 00:00:00', setup_completed = 1, locale = 'de' WHERE id = ?2", rusqlite::params![HASH, s.user_id]).unwrap();
    let app = web::app(dir.path(), "engine-test-secret", TestClock::starting(chrono::Utc::now()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let served = app.clone();
    let server = tokio::spawn(async move { let _ = server::serve_on(listener, served, Default::default()).await; });
    let cookie = signed_in_with(&app, s.user_id, HASH);
    let mut request = format!("ws://{address}/cable").into_client_request().unwrap();
    request.headers_mut().insert("origin", format!("http://{address}").parse().unwrap());
    request.headers_mut().insert("sec-websocket-protocol", "actioncable-v1-json".parse().unwrap());
    request.headers_mut().insert("cookie", format!("_deltabadger_rust_session={cookie}").parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    let stream = format!("user_{}:bot_updates", s.user_id);
    let identifier = json!({"channel": "Turbo::StreamsChannel", "signed_stream_name": cable::signed_stream_name(&app.keys.streams, &stream)}).to_string();
    socket.send(Message::Text(json!({"command": "subscribe", "identifier": identifier}).to_string().into())).await.unwrap();
    let mut browser = web::Browser { cookie: Some(cookie), page: None };
    let page = browser.get(&app, &format!("/de/bots/{bot}")).await;
    assert_eq!(page.status, 200, "{:?}", page.header("location"));
    let mut wake = async |path: &str| -> Vec<String> {
        let answer = browser.send_body(&app, "POST", path, Some("{}".into()), web::Csrf::Header, &[("content-type", "application/json")]).await;
        assert_eq!(answer.status, 200, "{path}");
        let mut heard = vec![];
        while let Ok(Some(Ok(Message::Text(text)))) = tokio::time::timeout(Duration::from_millis(2500), socket.next()).await {
            let value: Value = serde_json::from_str(&text).unwrap();
            if value["identifier"] == identifier.as_str() && value["message"].is_string() { heard.push(value["message"].as_str().unwrap().to_string()); }
        }
        assert!(!heard.is_empty(), "{path}: the bars were broadcast");
        heard
    };
    let from_en = wake("/en/broadcasts/wake_dispatcher").await;
    let from_de = wake("/de/broadcasts/wake_dispatcher").await;
    assert_eq!(from_en, from_de, "the request's locale does not choose the bars' language");
    c.execute("UPDATE users SET locale = 'en' WHERE id = ?1", [s.user_id]).unwrap();
    let english = wake("/de/broadcasts/wake_dispatcher").await;
    assert_ne!(english, from_de, "the bars are localized: an English owner's differ");
    server.abort();
}
