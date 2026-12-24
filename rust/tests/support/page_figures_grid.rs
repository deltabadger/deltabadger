use super::common;
use deltabadger::engine::events::EngineEvent;
use deltabadger::figures::{at::At, page_market::{Cache, Reader}};

/// A clock that, once `armed` with a count of readings to let pass, reports the next one (`read`) and holds it until
/// told (`go`). A publication reads the clock in `begin`, right after it read the account, and once more as it records
/// what it rendered against that read (`Service::record`), just before it delivers: holding that second reading lets a
/// test commit a write after every check the publication makes, deterministically.
/// (readings still to let pass, where to report the held one, what releases it)
type Armed = Option<(usize, std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>;
struct Gate { clock: std::sync::Arc<common::web::TestClock>, armed: std::sync::Mutex<Armed> }
impl deltabadger::engine::Clock for Gate {
    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        let mut armed = self.armed.lock().unwrap();
        let held = match armed.as_mut() { Some((0, ..)) => armed.take(), Some((pass, ..)) => { *pass -= 1; None } None => None };
        drop(armed);
        if let Some((_, read, go)) = held { let _ = read.send(()); let _ = go.recv(); }
        deltabadger::engine::Clock::now(&*self.clock)
    }
}

/// Alpaca over a scripted transport, for the engine on a copy of a scenario's database.
struct Scripted(deltabadger::venue::http::ScriptedTransport);
impl deltabadger::venue::VenueFactory for Scripted {
    type V = deltabadger::venue::alpaca::AlpacaVenue<deltabadger::venue::http::ScriptedTransport>;
    fn for_bot(&self, _: &str, _: Option<deltabadger::crypto::Credentials>) -> Self::V {
        deltabadger::venue::alpaca::AlpacaVenue::new(self.0.clone(), deltabadger::venue::alpaca::Urls::for_passphrase(Some("paper")))
    }
}
use deltabadger::venue::http::{HttpRequest, HttpResponse, Transport, TransportError};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::time::Duration;

type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// 3.0's headlines for the Active, Inactive and Archived filters, which every publication carries beside 2.x's targets.
const FILTER_HEADLINES: usize = 3;
/// A page's `/cable` connection, as turbo-rails opens it: the page's streams subscribed, the app served on a port of its own.
/// `early`: what arrived before every subscription was confirmed, which `next` gives first.
struct Cable { socket: Socket, streams: HashMap<String, String>, server: tokio::task::JoinHandle<()>, frames: usize, early: std::collections::VecDeque<Value> }
impl Drop for Cable { fn drop(&mut self) { self.server.abort(); } }
impl Cable {
    async fn open(app: &deltabadger::web::App, cookie: &str, streams: &BTreeSet<String>) -> Self {
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let served = app.clone();
        let server = tokio::spawn(async move { let _ = deltabadger::web::server::serve_on(listener, served, Default::default()).await; });
        let mut request = format!("ws://{address}/cable").into_client_request().unwrap();
        request.headers_mut().insert("origin", format!("http://{address}").parse().unwrap());
        request.headers_mut().insert("sec-websocket-protocol", "actioncable-v1-json".parse().unwrap());
        request.headers_mut().insert("cookie", format!("_deltabadger_rust_session={cookie}").parse().unwrap());
        let socket = tokio::time::timeout(Duration::from_secs(5), tokio_tungstenite::connect_async(request)).await.unwrap().unwrap().0;
        let mut cable = Cable { socket, streams: HashMap::new(), server, frames: 0, early: Default::default() };
        for stream in streams {
            let identifier = json!({"channel": "Turbo::StreamsChannel", "signed_stream_name": deltabadger::web::cable::signed_stream_name(&app.keys.streams, stream)}).to_string();
            cable.socket.send(Message::Text(json!({"command": "subscribe", "identifier": identifier}).to_string().into())).await.unwrap();
            cable.streams.insert(identifier, stream.clone());
        }
        let (mut confirmed, mut early) = (0, std::collections::VecDeque::new());
        while confirmed < streams.len() {
            let value = cable.next().await;
            if value["type"] == "confirm_subscription" { confirmed += 1; } else { early.push_back(value); }
        }
        cable.early = early;
        cable
    }

    async fn next(&mut self) -> Value {
        use futures_util::StreamExt;
        if let Some(value) = self.early.pop_front() { return value; }
        let message = self.socket.next().await.expect("the server closed /cable").unwrap();
        serde_json::from_str(message.to_text().unwrap()).unwrap()
    }

    /// What arrives, by (stream, target), until each of `wanted` has: the last payload of each.
    async fn until(&mut self, wanted: &BTreeSet<(String, String)>) -> BTreeMap<(String, String), String> {
        let mut got = BTreeMap::new();
        let _ = tokio::time::timeout(Duration::from_secs(10), async {
            while !wanted.iter().all(|key| got.contains_key(key)) {
                let value = self.next().await;
                let (Some(identifier), Some(html)) = (value["identifier"].as_str(), value["message"].as_str()) else { continue };
                got.insert((self.streams[identifier].clone(), target(html)), html.to_string());
                self.frames += 1;
            }
        }).await;
        got
    }

    /// Everything already sent, counted in `frames`: a marker on `stream` comes after it.
    async fn drain(&mut self, app: &deltabadger::web::App, stream: &str) {
        app.hub.broadcast(stream, "drained");
        loop {
            let value = self.next().await;
            if value["message"] == "drained" { return; }
            if value["message"].is_string() { self.frames += 1; }
        }
    }
}

fn target(html: &str) -> String {
    let document = scraper::Html::parse_fragment(html);
    let selector = scraper::Selector::parse("turbo-stream").unwrap();
    document.select(&selector).next().and_then(|stream| stream.value().attr("target")).unwrap_or_default().to_string()
}

/// Each payload `/cable` delivered is the one 2.x broadcast to that stream and target.
fn delivered(name: &str, when: &str, got: &BTreeMap<(String, String), String>, v2: &BTreeMap<(String, String), String>) {
    let missing: Vec<_> = v2.keys().filter(|key| !got.contains_key(*key)).collect();
    assert!(missing.is_empty(), "{name}: {when}: these broadcasts never arrived: {missing:?}");
    for (key, payload) in v2 {
        assert_eq!(common::html::normalize(&shell(&got[key])), common::html::normalize(&shell(payload)), "{name}: {when}: {key:?}");
    }
}

/// D-CHART-DATA-REQUEST (3.0, Rust only): the bot chart's shell carries no series, which its controller asks for apart
/// (`GET /bots/{id}/chart/data`), and a publication morphs it. Left out of every comparison that sees the bot chart, on
/// both sides: 2.x's seven series attributes, this build's `src` and `rev`, and the chart stream's `method="morph"`.
/// Everything else, the rest of the shell included, is compared as it is.
fn shell(html: &str) -> String {
    static SERIES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r#" data-bot--chart-(?:labels|series|pnl|assets|buys|prices|buy-logos|src|rev)-value="[^"]*""#).unwrap());
    SERIES.replace_all(html, "").replace(" target=\"chart\" method=\"morph\">", " target=\"chart\">")
}

/// The bot page's chart frame: (its `src`, the frame itself).
fn bot_chart(body: &str) -> (Option<String>, Vec<String>) {
    let doc = scraper::Html::parse_document(&shell(body));
    let frame = doc.select(&scraper::Selector::parse("turbo-frame#bot_chart").unwrap()).next().expect("no bot_chart frame");
    (frame.value().attr("src").map(str::to_string), common::html::normalize(&frame.html()))
}

/// The chart frame exactly as the response wrote it, byte for byte.
fn raw_bot_chart(body: &str) -> &str {
    let start = body.find("<turbo-frame id=\"bot_chart\"").expect("no bot_chart frame");
    let end = start + body[start..].find("</turbo-frame>").unwrap() + "</turbo-frame>".len();
    &body[start..end]
}

/// A browser on the bot page, then on its chart frame at the `src` the page gave it, against what 2.x answered in the
/// same `state` (the recorded figures' `pages`). A page whose chart is ready draws it inline, byte for byte
/// as 2.x wrote it, and has no frame to load. Returns the body that holds the chart.
async fn chart_frames(name: &str, state: &str, id: &str, browser: &mut common::web::Browser, app: &deltabadger::web::App, v2: &Value) -> String {
    let mut page = browser.get(app, &format!("/bots/{id}")).await;
    let mut v2_body = v2["page"].as_str().unwrap().to_string();
    if SELL_ONLY_PAIRS.contains(&name) && page.body.contains("data-bot--chart-src-value") {
        assert!(page.body.contains("data-bot--chart-received-value=\"unknown\""), "{name} {state}: D-SELL-ONLY-CHART: {}", page.body);
        (page.body, v2_body) = (sell_only_chart(&page.body), sell_only_chart(&v2_body));
    }
    let v2_page = bot_chart(&v2_body);
    assert_eq!(page.status, 200, "{name} {state}: {}", page.body);
    let ours = bot_chart(&page.body);
    assert_eq!(ours, v2_page, "{name} {state}: the page's chart frame");
    let Some(src) = ours.0 else {
        assert_eq!(shell(raw_bot_chart(&page.body)), shell(raw_bot_chart(&v2_body)), "{name} {state}: the inline chart, byte for byte");
        assert!(v2["chart"].is_null(), "{name} {state}: 2.x loaded a frame for an inline chart");
        return page.body;
    };
    let chart = browser.get(app, &src).await;
    assert_eq!(chart.status, 200, "{name} {state}");
    assert_eq!(bot_chart(&chart.body).1, bot_chart(v2["chart"].as_str().unwrap()).1, "{name} {state}: the chart frame");
    chart.body
}

/// What the dashboard asks for once its streams are connected: the attributes of its headline and of its tiles.
async fn dashboard(name: &str, state: &str, browser: &mut common::web::Browser, app: &deltabadger::web::App, v2: &Value) {
    let Some(v2) = v2.as_str() else { return }; // one bot: 2.x sends its dashboard to the bot's page
    let asks = |body: &str| -> Vec<Vec<(String, String)>> {
        let doc = scraper::Html::parse_document(body);
        ["section.dash-intro", "div.itiles"].iter().map(|css| {
            let element = doc.select(&scraper::Selector::parse(css).unwrap()).next().unwrap_or_else(|| panic!("{name} {state}: no {css}"));
            let mut attrs: Vec<(String, String)> = element.value().attrs().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            attrs.sort();
            attrs
        }).collect()
    };
    let page = browser.get(app, "/bots").await;
    assert_eq!(page.status, 200, "{name} {state}: {}", page.body);
    // D-BOTS-TABLE: the list's layout class is not an ask.
    assert_eq!(asks(&common::html::bots_table_as_v2(&page.body)), asks(v2), "{name} {state}: the dashboard's asks");
}

/// A connection that subscribes again is sent the account's last publication only while nothing the figures read has
/// changed (`loading::resubscribed`): a ticker disabled, a split's ratio corrected, a ledger row resolved to another
/// asset, a listing on a venue the bot left corrected, an asset only an order or a bot's settings name changed, a
/// composition ticker on another venue resized, or an operation flag set or cleared refuse the replay; a sync that
/// rewrites a row's timestamps (and the reference data the figures never read) and other transient bookkeeping keep it. On a copy of the scenario's install, so that the rest of the scenario reads the one 2.x recorded.
async fn replays_follow_what_the_figures_read(env: &impl Fn(&str) -> Option<String>, dir: &Path, sc: &Value, user: i64, stream: &str) {
    use deltabadger::web::{App,Config,figure::loading::{self,Source}};
    let at = sc["at"].as_str().unwrap();
    let ccc: i64 = rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap()
        .query_row("SELECT base_asset_id FROM tickers WHERE ticker='CCC'", [], |r| r.get(0)).unwrap();
    // A venue and a listing on it, copied from AAA's, for the cases below that read another venue.
    let venue = |id: i64| format!("INSERT INTO exchanges(id,name,type,created_at,updated_at) VALUES ({id},'Old {id}','Exchanges::Kraken','2020-01-01','2020-01-01');");
    let listing = |id: i64, exchange: i64, base: &str, asset: i64| format!("INSERT INTO tickers(id,base,base_asset_id,base_decimals,created_at,exchange_id,minimum_base_size,minimum_quote_size,price_decimals,quote,quote_asset_id,quote_decimals,ticker,updated_at) \
        SELECT {id},'{base}',{asset},base_decimals,created_at,{exchange},minimum_base_size,minimum_quote_size,price_decimals,quote,quote_asset_id,quote_decimals,'{base}/USD',updated_at FROM tickers WHERE ticker='AAA';");
    let asset = |id: i64, symbol: &str| format!("INSERT INTO assets(id,category,created_at,external_id,name,symbol,updated_at) VALUES ({id},'Stock','2020-01-01','{symbol}','{symbol} Inc','{symbol}','2020-01-01');");
    let aaa: i64 = rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap()
        .query_row("SELECT base_asset_id FROM tickers WHERE ticker='AAA'", [], |r| r.get(0)).unwrap();
    let alpaca: i64 = rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap()
        .query_row("SELECT exchange_id FROM tickers WHERE ticker='AAA'", [], |r| r.get(0)).unwrap();
    // (what, the state the figures are published in, the edit after, whether the publication is still replayed)
    let mut cases: Vec<(String, String, String, bool)> = [
        ("a sync that rewrites timestamps and reference data the figures never read", String::new(),
         "UPDATE tickers SET updated_at='2030-01-01 00:00:00', ath=1234.5, ath_updated_at='2030-01-01 00:00:00'; UPDATE assets SET updated_at='2030-01-01 00:00:00', market_cap=coalesce(market_cap,0)+1, market_cap_rank=7; \
          UPDATE account_transactions SET updated_at='2030-01-01 00:00:00'".to_string(), true),
        ("a held ticker disabled", String::new(), "UPDATE tickers SET available=0 WHERE ticker='AAA'".to_string(), false),
        ("a held asset recategorised", String::new(), "UPDATE assets SET category='Cryptocurrency' WHERE id=(SELECT base_asset_id FROM tickers WHERE ticker='BBB')".to_string(), false),
        ("a split's ratio corrected in place", String::new(), "UPDATE account_transactions SET raw_data='{\"corporate_action\":\"split\",\"split_ratio\":\"2:1\"}' WHERE entry_type=15".to_string(), false),
        ("a ledger row resolved to another asset", String::new(), format!("UPDATE account_transactions SET base_asset_id={ccc} WHERE entry_type=15"), false),
        // The bot traded AAA on a venue it left, as OLD there; the split reported there names no asset, so its venue's
        // listing decides which holding it is.
        ("the asset a left venue lists a split's name under corrected",
         format!("{}{}UPDATE transactions SET exchange_id=2, base='OLD' WHERE id=(SELECT min(id) FROM transactions WHERE base='AAA'); \
                  INSERT INTO account_transactions(user_id,exchange_id,entry_type,base_currency,base_asset_id,base_amount,raw_data,transacted_at,created_at,updated_at) \
                  VALUES ({user},2,15,'OLD',NULL,0,'{{\"corporate_action\":\"split\",\"split_ratio\":\"3:1\"}}','2021-01-01 00:00:00','{at}','{at}');", venue(2), listing(100,2,"OLD",ccc)),
         format!("UPDATE tickers SET base_asset_id={aaa} WHERE id=100"), false),
        ("other transient bookkeeping", String::new(), "UPDATE bots SET transient_data=json_set(transient_data,'$.missed_quote_amount',5)".to_string(), true),
        // What the rebalance rule's drift readout reads beyond the figures.
        ("the rebalance below-minimum flag set", String::new(), "UPDATE bots SET transient_data=json_set(transient_data,'$.rebalance_below_minimum_at','2026-01-01T00:00:00Z')".to_string(), false),
        ("a member's target allocation changed", String::new(), "UPDATE bot_index_assets SET target_allocation=0.123 WHERE id=(SELECT min(id) FROM bot_index_assets)".to_string(), false),
        // Read by no listing: an asset only an order names, and one only a bot's settings name.
        ("an asset only an order names renamed",
         format!("{}UPDATE transactions SET base='ZZZ', base_asset_id=20 WHERE id=(SELECT min(id) FROM transactions WHERE base='BBB');", asset(20,"ZZZ")),
         "UPDATE assets SET name='Zed Holdings' WHERE id=20".to_string(), false),
        ("an asset only a bot's settings name removed",
         format!("{}UPDATE bots SET settings=json_set(settings,'$.allocations',json('{{\"21\":1.0}}')) WHERE id=(SELECT bot_id FROM bot_index_assets GROUP BY bot_id HAVING count(*)=1);", asset(21,"YYY")),
         "DELETE FROM assets WHERE id=21".to_string(), false),
        // A composition member's ticker is read by its id, whichever venue lists it.
        ("a composition ticker on another venue resized",
         format!("{}{}UPDATE bot_index_assets SET ticker_id=101 WHERE bot_id=(SELECT bot_id FROM bot_index_assets GROUP BY bot_id HAVING count(*)=1);", venue(3), listing(101,3,"AAA",aaa)),
         "UPDATE tickers SET minimum_quote_size=7 WHERE id=101".to_string(), false),
        // A listing of the bots' venue that no bot trades, no order names and no split's name resolves to; delisted, so
        // that no bot prices it.
        ("an unrelated listing on the bots' venue resized",
         format!("{}{}UPDATE tickers SET available=0 WHERE id=102;", asset(30,"UNR"), listing(102,alpaca,"UNR",30)),
         "UPDATE tickers SET minimum_quote_size=7, minimum_base_size=3 WHERE id=102".to_string(), true),
        // The index reads every tradable listing of its venue in its quote: the coarsest quote precision among them rounds
        // its chart (chart::quote_decimals). One the account never held, re-precisioned, is read; one on another venue is not.
        ("a never-held tradable listing in the index's venue and quote re-precisioned",
         format!("{}{}", asset(31,"NVR"), listing(103,alpaca,"NVR",31)),
         "UPDATE tickers SET quote_decimals=0 WHERE id=103".to_string(), false),
        ("a never-held tradable listing in the index's venue and quote renamed",
         format!("{}{}", asset(33,"NVS"), listing(105,alpaca,"NVS",33)),
         "UPDATE tickers SET ticker='NVS2' WHERE id=105".to_string(), false),
        ("a listing on a venue the account never used re-precisioned",
         format!("{}{}{}", venue(4), asset(32,"OTH"), listing(104,4,"OTH",32)),
         "UPDATE tickers SET quote_decimals=0 WHERE id=104".to_string(), true),
    ].into_iter().map(|(what, prep, sql, kept)| (what.to_string(), prep, sql, kept)).collect();
    // What hides the Sell and Redeploy controls while an operation runs.
    for flag in ["rebalance_pending", "liquidation_pending", "liquidation_selling_since", "redeploy_pending", "rust_redeploy_request"] {
        let set = format!("UPDATE bots SET transient_data=json_set(transient_data,'$.{flag}','2026-01-01T00:00:00Z')");
        cases.push((format!("{flag} set"), String::new(), set.clone(), false));
        cases.push((format!("{flag} cleared"), set, format!("UPDATE bots SET transient_data=json_remove(transient_data,'$.{flag}')"), false));
    }
    let mut wrong = vec![];
    // Each edit on a fresh copy, so that one edit's refusal leaves the next its own warm publication.
    for (what, prep, sql, kept) in cases {
        let copy = tempfile::tempdir().unwrap();
        let file = copy.path().join("production.sqlite3");
        std::fs::copy(dir.join("production.sqlite3"), &file).unwrap();
        let c = rusqlite::Connection::open(&file).unwrap();
        deltabadger::sync::balance_store::fallback(&c).unwrap();
        // A split already in the ledger, for the edits below to correct.
        c.execute("INSERT INTO account_transactions(user_id,exchange_id,entry_type,base_currency,base_asset_id,base_amount,raw_data,transacted_at,created_at,updated_at) \
                   SELECT ?1,exchange_id,15,'AAA',base_asset_id,0,'{\"corporate_action\":\"split\",\"split_ratio\":\"10:1\"}','2020-01-01 00:00:00',?2,?2 FROM tickers WHERE ticker='AAA'", rusqlite::params![user, at]).unwrap();
        c.execute_batch(&prep).unwrap();
        let app = App::new(Config::from_env(env).unwrap(), env, rusqlite::Connection::open(&file).unwrap(), common::web::TestClock::at(at)).unwrap()
            .with_figure_source(Source::Script(sc["script"].clone())).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !matches!(loading::prepare(&app, user).await.unwrap(), loading::Snapshot::Ready(..)) { tokio::time::sleep(Duration::from_millis(20)).await; }
        }).await.expect("the figures never became ready");
        loading::publish(&app, user).await.unwrap();
        assert!(!loading::resubscribed(&app, user, stream).await.is_empty(), "a fresh publication is replayed");
        c.execute_batch(&sql).unwrap();
        if loading::resubscribed(&app, user, stream).await.is_empty() == kept { wrong.push(format!("{what}: replayed {}", if kept { "nothing" } else { "the old figures" })); }
    }
    // The fingerprint reads the account's rows, not its venues' whole listings: 10,000 more listings on the bots' venue,
    // tradable in the bots' quote, of assets nothing in the account names, add no row to it.
    let copy = tempfile::tempdir().unwrap();
    let file = copy.path().join("production.sqlite3");
    std::fs::copy(dir.join("production.sqlite3"), &file).unwrap();
    let c = rusqlite::Connection::open(&file).unwrap();
    deltabadger::sync::balance_store::fallback(&c).unwrap();
    c.execute("INSERT INTO account_transactions(user_id,exchange_id,entry_type,base_currency,base_asset_id,base_amount,raw_data,transacted_at,created_at,updated_at) \
               SELECT ?1,exchange_id,15,'AAA',base_asset_id,0,'{\"corporate_action\":\"split\",\"split_ratio\":\"10:1\"}','2020-01-01 00:00:00',?2,?2 FROM tickers WHERE ticker='AAA'", rusqlite::params![user, at]).unwrap();
    let read = |c: &rusqlite::Connection| { let started = std::time::Instant::now(); let (_, rows) = loading::revision(c, user, chrono::Utc::now()).unwrap(); (rows, started.elapsed()) };
    let (alone, _) = read(&c);
    c.execute_batch("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<10000) \
        INSERT INTO assets(id,category,created_at,external_id,name,symbol,updated_at) SELECT 200000+i,'Stock','2020-01-01','U'||i,'U'||i||' Inc','U'||i,'2020-01-01' FROM n; \
        WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<10000) \
        INSERT INTO tickers(id,base,base_asset_id,base_decimals,created_at,exchange_id,minimum_base_size,minimum_quote_size,price_decimals,quote,quote_asset_id,quote_decimals,ticker,updated_at) \
        SELECT 200000+i,'U'||i,200000+i,t.base_decimals,t.created_at,t.exchange_id,t.minimum_base_size,t.minimum_quote_size,t.price_decimals,t.quote,t.quote_asset_id,t.quote_decimals,'U'||i||'/USD',t.updated_at \
        FROM n, (SELECT * FROM tickers WHERE ticker='AAA') t;").unwrap();
    let (crowded, took) = read(&c);
    eprintln!("revision beside 10,000 unrelated listings: {took:?}, {crowded} rows read ({alone} without them)");
    if crowded != alone { wrong.push(format!("the fingerprint read {} rows beside 10,000 unrelated listings, {alone} without them", crowded)); }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

struct Wire { script: Value, calls: RefCell<Vec<String>> }
impl Transport for Wire {
    async fn send(&self, r: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let picked: Vec<_> = r.query.iter().filter(|(k,_)| r.path.ends_with("/bars") && (*k == "adjustment" || *k == "symbols")).collect();
        let suffix = if picked.is_empty() { String::new() } else { format!("?{}", picked.iter().map(|(k,v)| format!("{k}={v}")).collect::<Vec<_>>().join("&")) };
        let key = format!("GET data.alpaca.markets{}{suffix}", r.path);
        self.calls.borrow_mut().push(key.clone());
        let reply = self.script.get(&key).unwrap_or_else(|| panic!("unscripted {key}"));
        Ok(HttpResponse { status: reply["status"].as_u64().unwrap_or(200) as u16, body: reply["body"].as_str().map(str::to_string).unwrap_or_else(|| reply["body"].to_string()) })
    }
}
/// The recording harness's answer to `<command> <scratch>`, frozen (common::freeze::step).
fn record(scratch: &tempfile::TempDir, command: &str) {
    common::freeze::step(&[command, scratch.path().to_str().unwrap()]);
}
#[tokio::test]
async fn figures_fragments_match_the_v2_page_partials() {
    let scratch = tempfile::tempdir().unwrap();
    record(&scratch, "figures");
    let (mut currencies, mut pairs) = (0, 0);
    let mut noted = BTreeSet::new();
    for entry in std::fs::read_dir(scratch.path()).unwrap() {
        let dir = entry.unwrap().path();
        let name = dir.file_name().unwrap().to_str().unwrap();
        if name == "boundaries" { boundaries(&dir); currencies += 100; continue; }
        let sc: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("scenario.json")).unwrap()).unwrap();
        let mut expected: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("expected.json")).unwrap()).unwrap();
        // D-REBALANCE-REALISES: the realised P/L tile counts rebalance sales, so its note drops 2.x's "Rebalancing is not
        // counted."; every other byte of these fragments and broadcasts stays 2.x's.
        if realised_note(&mut expected) > 0 { noted.insert(name.to_string()); }
        if name == "index_specials" {
            // D-REBALANCE-REALISES: its rebalance sale realises a gain, and DDD, bought with the proceeds, costs what they
            // fetched. 2.x's cells as evidence, in the metrics fragment and its broadcast, then this build's.
            let cells = [("<div class=\"data-grid__item__value text-success\">\n              +0.13 <small>", "+0.13", "+0.30"),
                ("<td>0.278957</td>\n        <td>90.08 <small>", "90.08", "90.69"), ("<b>+1.8%</b>", "+1.8%", "+1.1%")];
            for path in ["/bots/1/metrics", "/broadcasts/1/1"] {
                let html = expected.pointer_mut(path).unwrap();
                let mut text = html.as_str().unwrap().to_string();
                for (cell, v2, rust) in cells {
                    assert_eq!(text.matches(cell).count(), 1, "{name}: 2.x's {v2}");
                    text = text.replace(cell, &cell.replace(v2, rust));
                }
                *html = json!(text);
            }
        }
        if name == "crypto_security_split_nameonly" {
            // D-SPLIT-NEVER-A-COIN: 2.x's name fallback restates the coin by the security's split; this page is 2.x's own
            // rendering of the twin whose report recorded the security.
            let twin: Value = serde_json::from_str(&std::fs::read_to_string(dir.with_file_name("crypto_security_split").join("expected.json")).unwrap()).unwrap();
            assert_ne!(expected["bots"], twin["bots"], "{name}: 2.x no longer restates the coin: drop the divergence");
            expected = twin;
        }
        if ["pair_row_zero_proceeds", "pair_row_open_partial"].contains(&name) {
            // D-PAIR-FILL-VALUE: keep 2.x's omitted holding as evidence, then compare every rendered fragment and
            // broadcast against 2.x's own rendering with the executed value supplied by the counterfactual reader.
            let quantity = |v: &Value| {
                let doc = scraper::Html::parse_fragment(v["bots"]["1"]["metrics"].as_str().unwrap());
                doc.select(&scraper::Selector::parse("tr[data-symbol] td:nth-child(3)").unwrap())
                    .map(|e| deltabadger::figures::dec::Dec::parse(e.text().collect::<String>().trim()).unwrap().to_s_f()).collect::<Vec<_>>()
            };
            assert_eq!(quantity(&expected), vec!["1.0"], "{name}: 2.x no longer omits the partial fill");
            let normalized: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("normalized.json")).unwrap()).unwrap();
            assert_eq!(quantity(&normalized), vec![if name == "pair_row_open_partial" { "1.4" } else { "1.3" }]);
            expected = normalized;
        }
        if name.starts_with("fx_") { display_currency(name, &dir, &sc, &expected).await; currencies += 1; continue; }
        let c = rusqlite::Connection::open_with_flags(dir.join("production.sqlite3"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        deltabadger::sync::balance_store::fallback(&c).unwrap();
        let now = At::from_utc(chrono::DateTime::parse_from_rfc3339(sc["at"].as_str().unwrap()).unwrap().to_utc()).unwrap();
        let wire = Wire { script: sc["script"].clone(), calls: RefCell::default() };
        let mut cache = Cache::default();
        for _ in 0..4 {
            let reader = Reader::new(&cache, now.utc().timestamp());
            let _ = deltabadger::web::figure::account(&c, sc["user_id"].as_i64().unwrap(), &reader, now, "en", "token", "");
            let demands = reader.demands();
            if demands.is_empty() { break; }
            cache.fill(&wire, demands, now.utc().timestamp()).await;
        }
        if ["row_readings","tax_lots"].contains(&name) {
            // RULING-R2: 2.x publishes a number after skipping an executed, unpriced fill.
            let reader=Reader::new(&cache,now.utc().timestamp());
            let err=deltabadger::web::figure::account(&c,sc["user_id"].as_i64().unwrap(),&reader,now,"en","token","").unwrap_err();
            assert!(matches!(err,deltabadger::figures::FiguresError::NotComputed(ref why) if why=="executed fill value unavailable"));
            assert!(!expected["bots"]["1"]["tile"].as_str().unwrap().contains("no-value"),"2.x recorded its skipped-row figure");
            use deltabadger::web::{App,Config,figure::loading::{self,Snapshot,Source}};
            // The fill fails, and keeps why with the failure: the page reads no order to say it.
            let env=common::web::env(common::web::SECRET);
            let app=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap(),common::web::TestClock::at(sc["at"].as_str().unwrap())).unwrap().with_figure_source(Source::Script(sc["script"].clone())).unwrap();
            let user=sc["user_id"].as_i64().unwrap();
            let failed=tokio::time::timeout(std::time::Duration::from_secs(10),async { loop {
                match loading::prepare(&app,user).await.unwrap() { Snapshot::Cold=>tokio::time::sleep(std::time::Duration::from_millis(20)).await, other=>break other }
            }}).await.unwrap();
            assert!(matches!(failed,Snapshot::Failed(Some("executed fill value unavailable"))),"{name}: the fill keeps its reason");
            let rendered=loading::render(&c,user,&failed,"en","token","",&*app.clock).unwrap().unwrap();
            // The reason stays with the failure; the page shows nothing for it: no widget, no dash, no message.
            assert_eq!(rendered,serde_json::json!({"bots":{"1":{"tile":"<div id=\"pnl_bots_dca_multi_asset_1\"></div>","metrics":"<div id=\"metrics\"></div>","chart":"<div id=\"chart\" hidden=\"hidden\">\n</div>\n"}},
                "account":"<div id=\"global-pnl\"></div>","scopes":common::absent_scopes()}));
            let streams=deltabadger::web::figure::streams(&c,sc["user_id"].as_i64().unwrap(),&rendered).unwrap();
            assert_eq!(streams.len(),7);
            for (_,payload) in streams {no_widget(&payload,None);assert!(!payload.contains("Figures unavailable"));}
            continue; // Exact unavailable output above replaces the named 2.x money defect.
        }
        if std::env::var("FIGURE_ROUTES").as_deref() != Ok("0") && name == "no_orders" {
            // A bot with no orders has no chart point, and 2.x writes no figures to its cache for it
            // (Measurable#metrics_with_current_prices returns first): its page, cold or after a fill, keeps the frame that
            // asks, and draws nothing inline. After the fill only the page's frame is compared, not what the frame then
            // loads: the fill of an account with no market demand leaves its figures unavailable, where 2.x shows the
            // empty chart.
            use deltabadger::web::{App,Config,session::{self,SessionData},figure::loading::{self,Source}};
            let env=common::web::env(common::web::SECRET);
            let app=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap(),common::web::TestClock::at(sc["at"].as_str().unwrap())).unwrap().with_figure_source(Source::Script(sc["script"].clone())).unwrap();
            let user=sc["user_id"].as_i64().unwrap();
            let password:String=c.query_row("SELECT encrypted_password FROM users WHERE id=?1",[user],|r|r.get(0)).unwrap();
            let signed=SessionData { user:Some((user,password.chars().take(29).collect())),..SessionData::default() };
            let mut browser=common::web::Browser { cookie:Some(session::seal(&app.keys.session,&signed,now.utc())),page:None };
            let ids:Vec<String>=sc["bot_ids"].as_array().unwrap().iter().map(|id|id.to_string()).collect();
            // The page's read starts a fill, and with no market to ask it needs nothing but the figures' compute permit
            // to finish: held here, the frame the page sends is read while the figures are still cold, as 2.x's was.
            let held=app.figure_service.compute().acquire_owned().await.unwrap();
            for id in &ids { chart_frames(name,"cold",id,&mut browser,&app,&expected["cold"]["bots"][id]).await; }
            drop(held);
            loading::publish(&app,user).await.unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5),async {
                while !matches!(loading::prepare(&app,user).await.unwrap(),loading::Snapshot::Ready(..)) { tokio::task::yield_now().await; }
            }).await.unwrap();
            for id in &ids {
                let page=browser.get(&app,&format!("/bots/{id}")).await;
                assert_eq!(page.status,200,"{name} warm: {}",page.body);
                assert_eq!(bot_chart(&page.body),bot_chart(expected["warm"]["bots"][id]["page"].as_str().unwrap()),"{name} warm: the page's chart frame");
            }
        }
        if std::env::var("FIGURE_ROUTES").as_deref() != Ok("0") && ["basket_buys", "hidden", "owner_account", "owner_candles_failed"].contains(&name) {
            use deltabadger::web::{App,Config,session::{self,SessionData},figure::loading::{self,Source}};
            let env=common::web::env(common::web::SECRET);
            let clock=common::web::TestClock::at(sc["at"].as_str().unwrap());
            // Every stock snapshot answers after 300 ms, so that a fill is still in flight when the page asks.
            let mut held=sc["script"].clone();
            for (key,reply) in held.as_object_mut().unwrap() { if key.contains("/snapshots") { reply["delay_ms"]=json!(300); } }
            let app=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap(),clock).unwrap().with_figure_source(Source::Script(held.clone())).unwrap();
            let user=sc["user_id"].as_i64().unwrap();
            let password:String=c.query_row("SELECT encrypted_password FROM users WHERE id=?1",[user],|r|r.get(0)).unwrap();
            let signed=SessionData { user:Some((user,password.chars().take(29).collect())),..SessionData::default() };
            let cookie=session::seal(&app.keys.session,&signed,now.utc());
            let mut browser=common::web::Browser { cookie:Some(cookie.clone()),page:None };
            // Cold: before any figure is known, the page sends its chart frame for them, and the frame asks.
            let cold=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap(),common::web::TestClock::at(sc["at"].as_str().unwrap())).unwrap().with_figure_source(Source::Script(held.clone())).unwrap();
            for id in sc["bot_ids"].as_array().unwrap().iter().map(|id|id.to_string()) { chart_frames(name,"cold",&id,&mut browser,&cold,&expected["cold"]["bots"][&id]).await; }
            dashboard(name,"cold",&mut browser,&cold,&expected["cold"]["dashboard"]).await;
            drop(cold);
            // What 2.x broadcast for every figure of the account, by (stream, target), and the streams a page subscribes.
            let v2:BTreeMap<(String,String),String>=expected["broadcasts"].as_array().unwrap().iter()
                .map(|entry|((entry[0].as_str().unwrap().to_string(),target(entry[1].as_str().unwrap())),entry[1].as_str().unwrap().to_string())).collect();
            let wanted:BTreeSet<(String,String)>=v2.keys().cloned().collect();
            let streams:BTreeSet<String>=wanted.iter().map(|(stream,_)|stream.clone()).collect();
            let user_stream=format!("user_{user}:bot_updates");
            if name == "owner_account" { replays_follow_what_the_figures_read(&env,&dir,&sc,user,&user_stream).await; }
            // Cold to warm: the page's streams are connected before any figure is known, the page asks while the fill is in
            // flight (its first market answer is held back), and the end of the fill replaces every spinner.
            let mut cable=Cable::open(&app,&cookie,&streams).await;
            assert!(matches!(loading::prepare(&app,user).await.unwrap(),loading::Snapshot::Cold));
            loading::publish(&app,user).await.unwrap();
            delivered(name,"the end of the fill",&cable.until(&wanted).await,&v2);
            tokio::time::timeout(std::time::Duration::from_secs(5),async {
                loop {
                    match loading::prepare(&app,user).await.unwrap() {
                        loading::Snapshot::Ready(..)=>break,
                        loading::Snapshot::Failed(_)=>panic!("fill failed"),
                        _=>tokio::task::yield_now().await,
                    }
                }
            }).await.unwrap();
            for id in sc["bot_ids"].as_array().unwrap().iter().map(|id|id.to_string()) {
            let page=browser.get(&app,&format!("/bots/{id}")).await;
            assert_eq!(page.status,200,"{name}: {}",page.body);
            let selector=scraper::Selector::parse("#metrics").unwrap();
            let doc=scraper::Html::parse_document(&page.body);
            let got=doc.select(&selector).next().unwrap().html();
            let want=scraper::Html::parse_fragment(expected["bots"][&id]["metrics"].as_str().unwrap());
            let want=want.select(&selector).next().unwrap().html();
            assert_eq!(common::html::normalize(&got),common::html::normalize(&want),"warm route {name}");
            // Warm: the chart is drawn with the page, and asks for nothing. Where a market read failed, 2.x's own frame is
            // what `chart_frames` compared: a bot without candles or prices has no cached chart to draw.
            let chart=chart_frames(name,"warm",&id,&mut browser,&app,&expected["warm"]["bots"][&id]).await;
            if !name.ends_with("_failed") { assert!(chart.contains("data-controller=\"bot--chart\"")); }
            }
            dashboard(name,"warm",&mut browser,&app,&expected["warm"]["dashboard"]).await;
            // The scheduler records each job's run (an app_configs row) and its syncs touch the reference data, from a
            // connection of their own, all the time: neither is this account's figures, and the warm pages stay warm.
            let other=rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
            other.execute("INSERT INTO app_configs(key,value,created_at,updated_at) VALUES('rust_job.parity','{}',?1,?1)",[sc["at"].as_str().unwrap()]).unwrap();
            other.execute("UPDATE assets SET updated_at=?1",[sc["at"].as_str().unwrap()]).unwrap();
            drop(other);
            for id in sc["bot_ids"].as_array().unwrap().iter().map(|id|id.to_string()) { chart_frames(name,"warm",&id,&mut browser,&app,&expected["warm"]["bots"][&id]).await; }
            dashboard(name,"warm",&mut browser,&app,&expected["warm"]["dashboard"]).await;
            // Warm: a page that connected after the fill asks, and the answer is published at once.
            let first=sc["bot_ids"][0].as_i64().unwrap();
            for (path,body) in [("/en/broadcasts/metrics_update",json!({"bot_id":first})),("/en/broadcasts/pnl_update",json!({"bot_ids":sc["bot_ids"]})),
                                ("/en/broadcasts/global_pnl_update",json!({}))] {
                cable.drain(&app,&user_stream).await;
                let answer=browser.send_body(&app,"POST",path,Some(body.to_string()),common::web::Csrf::Header,&[("content-type","application/json")]).await;
                assert_eq!(answer.status,200,"{name} {path}");
                delivered(name,path,&cable.until(&wanted).await,&v2);
            }
            if name == "owner_account" {
            let index=browser.get(&app,"/bots").await;
            assert_eq!(index.status,200);
            let doc=scraper::Html::parse_document(&index.body);
            let global=scraper::Selector::parse("#global-pnl").unwrap();
            assert_eq!(common::html::normalize(&doc.select(&global).next().unwrap().html()),common::html::normalize(expected["account"].as_str().unwrap()),"warm account {name}");
            }
            assert_eq!(browser.get(&app,"/bots/999/chart").await.status,404);
            assert_eq!(common::web::Browser::default().get(&app,"/bots/1").await.status,302);
            if name == "owner_account" {
                let prepared=loading::prepare(&app,user).await.unwrap();
                let loading::Snapshot::Ready(mut refused,at,revision,_,until)=prepared.clone() else { panic!("not warm") };
                // A missing cache entry must never expose the core's successful ledger fallback.
                let pending=loading::Snapshot::Ready(Cache::default(),at,revision,None,until);
                let pending=app.db(move|c| loading::render(c,user,&pending,"en","token","",&deltabadger::engine::FixedClock(at.utc()))).await.unwrap().unwrap();
                let failed=app.db(move|c| loading::render(c,user,&loading::Snapshot::Failed(None),"en","token","",&deltabadger::engine::FixedClock(at.utc()))).await.unwrap().unwrap();
                assert_eq!(pending,failed,"pending demands published a ledger figure or account total");
                // Cache a refused price demand and require the same honest unavailable result.
                let names=app.db(move|c| Ok(loading::symbols(c,user).unwrap())).await.unwrap();
                let empty=Cache::default();
                let reader=Reader::new(&empty,at.utc().timestamp()).with_symbols(names.clone());
                use deltabadger::figures::market::{MarketData,Venue};
                let venue=Venue{exchange_id:1,exchange_type:"Exchanges::Alpaca".into()};
                assert!(reader.prices(&venue,&names).is_err());
                let demands=reader.demands();
                let wire=Wire{script:serde_json::json!({"GET data.alpaca.markets/v2/stocks/snapshots":{"status":503,"body":{}},"GET data.alpaca.markets/v1beta3/crypto/us/latest/trades":{"status":503,"body":{}}}),calls:RefCell::default()};
                refused.fill(&wire,demands,at.utc().timestamp()).await;
                let reader=Reader::new(&refused,at.utc().timestamp()).with_symbols(names.clone());
                assert!(reader.prices(&venue,&names).is_err());
                assert!(!reader.pending(),"a refused price answer is settled");
                assert!(reader.demands().is_empty());
                let refused=loading::Snapshot::Ready(refused,at,revision,None,until);
                let refused=app.db(move|c| loading::render(c,user,&refused,"en","token","",&deltabadger::engine::FixedClock(at.utc()))).await.unwrap().unwrap();
                assert_eq!(refused,failed,"failed demand published a ledger figure or account total");
                // Keep successful prices, but replace every candle response with a failure or unreadable bar.
                for body in [serde_json::json!({"status":503,"body":{}}),
                             serde_json::json!({"body":"not JSON"}),
                             serde_json::json!({"body":{"bars":[{"t":"2026-03-02T00:00:00Z","o":null}]}})] {
                    let mut script = sc["script"].clone();
                    for (key, reply) in script.as_object_mut().unwrap() {
                        if key.contains("/bars") { *reply = body.clone(); }
                    }
                    let wire = Wire { script, calls: RefCell::default() };
                    let names = loading::symbols(&c,user).unwrap();
                    let mut cache = Cache::default();
                    for _ in 0..4 {
                        let reader = Reader::new(&cache, at.utc().timestamp()).with_symbols(names.clone());
                        let _ = deltabadger::web::figure::account(&c,user,&reader,at,"en","token","");
                        let demands = reader.demands();
                        if demands.is_empty() { break; }
                        cache.fill(&wire,demands,at.utc().timestamp()).await;
                    }
                    assert!(wire.calls.borrow().iter().any(|key| key.contains("/bars")));
                    let reader = Reader::new(&cache, at.utc().timestamp()).with_symbols(names);
                    let _ = deltabadger::web::figure::account(&c,user,&reader,at,"en","token","");
                    assert!(!reader.pending(), "a cached candle failure is settled, not a pending read");
                    let snapshot = loading::Snapshot::Ready(cache,at,revision,None,until);
                    let rendered = app.db(move|c| loading::render(c,user,&snapshot,"en","token","",&deltabadger::engine::FixedClock(at.utc()))).await.unwrap().unwrap();
                    assert_eq!(rendered,failed,"failed candles published a chart or account sparkline");
                }
                // Index tickers use the venue's entire symbol union. Synchronization inserts
                // another listing after prepare; all dependent targets must lose their numbers. Whether the page's own
                // connection writes it or the sync's.
                let insert="INSERT INTO tickers (base,base_asset_id,base_decimals,created_at,exchange_id,minimum_base_size,minimum_quote_size,price_decimals,quote,quote_asset_id,quote_decimals,ticker,updated_at) SELECT 'USD_TEST',quote_asset_id,base_decimals,created_at,exchange_id,minimum_base_size,minimum_quote_size,price_decimals,quote,quote_asset_id,quote_decimals,'USD_TEST',updated_at FROM tickers WHERE ticker='AAA' LIMIT 1";
                for own in [true,false] {
                    let prepared=loading::prepare(&app,user).await.unwrap();
                    assert!(matches!(prepared,loading::Snapshot::Ready(..)));
                    if own { app.db(move|c| { c.execute(insert,[])?; Ok(()) }).await.unwrap(); }
                    else { rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap().execute(insert,[]).unwrap(); }
                    let changed=app.db(move|c| {
                        assert!(loading::symbols(c,user).unwrap().iter().any(|s|s=="USD_TEST"));
                        loading::render(c,user,&prepared,"en","token","",&deltabadger::engine::FixedClock(at.utc()))
                    }).await.unwrap().unwrap();
                    assert_eq!(changed,failed,"new ticker published a ledger figure or account total (written by the page's connection: {own})");
                    app.db(|c| { c.execute("DELETE FROM tickers WHERE ticker='USD_TEST'",[])?; Ok(()) }).await.unwrap();
                }
                // Kept figures are what a computation gives: rendered again under another form token, they equal a fresh
                // computation under it. Stored text that holds what a kept page once used as its token's placeholder is
                // text: it reaches the page as stored and never carries the request's token (an image URL would send it
                // to the image's host).
                let marker="https://images.example/figuresFormTokenPlaceholder7f3a9c.png";
                let aaa="UPDATE assets SET image_url=?1 WHERE id=(SELECT base_asset_id FROM tickers WHERE ticker='AAA')";
                let original:Option<String>=c.query_row("SELECT image_url FROM assets WHERE id=(SELECT base_asset_id FROM tickers WHERE ticker='AAA')",[],|r|r.get(0)).unwrap();
                app.db(move|c| { c.execute(aaa,[marker])?; Ok(()) }).await.unwrap();
                let warm=|app:App|async move { tokio::time::timeout(Duration::from_secs(10),async { loop {
                    match loading::prepare(&app,user).await.unwrap() { ready@loading::Snapshot::Ready(..)=>break ready, _=>tokio::time::sleep(Duration::from_millis(20)).await }
                } }).await.expect("the figures never became ready again") };
                let prepared=warm(app.clone()).await;
                let loading::Snapshot::Ready(cache,at,..)=prepared.clone() else { panic!("not warm") };
                for token in ["first-token","second-token"] {
                    let snapshot=prepared.clone();
                    let kept=app.db(move|c| loading::render(c,user,&snapshot,"en",token,"",&deltabadger::engine::FixedClock(at.utc()))).await.unwrap().unwrap();
                    let reader=Reader::new(&cache,at.utc().timestamp()).with_current(&c).with_symbols(loading::symbols(&c,user).unwrap());
                    assert_eq!(kept,deltabadger::web::figure::account(&c,user,&reader,at,"en",token,"").unwrap(),"kept figures under {token}");
                    assert!(kept.to_string().contains(marker) && !kept.to_string().contains(&format!("images.example/{token}")),"the stored image URL is shown as stored");
                }
                app.db(move|c| { c.execute(aaa,[original])?; Ok(()) }).await.unwrap();
                warm(app.clone()).await;
            }
            if name == "owner_account" {
                // A large account's publication does not outrun the hub: 600 payloads, two hundred bots' worth, all reach
                // an open connection, which stays open.
                let many:Vec<(String,String)>=(0..600).map(|i|(user_stream.clone(),format!("<turbo-stream action=\"replace\" target=\"many-{i}\"><template></template></turbo-stream>"))).collect();
                let keys:BTreeSet<(String,String)>=many.iter().map(|(stream,html)|(stream.clone(),target(html))).collect();
                cable.drain(&app,&user_stream).await;
                loading::deliver(&app,many).await;
                assert_eq!(cable.until(&keys).await.len(),600,"a connection fell behind the hub");
                cable.drain(&app,&user_stream).await;
                // Market data that fails after the failure window has run out: the wait ends. Each bot shows its prices as
                // stale (the note, what is known without a price, a single unknown value as its dash), never a chart or a P/L
                // drawn from prices it does not have.
                let mut failing=sc["script"].clone();
                for (key,reply) in failing.as_object_mut().unwrap() { if key.contains("/snapshots") { *reply=json!({"status":503,"body":{},"delay_ms":300}); } }
                let late=common::web::TestClock::at(sc["at"].as_str().unwrap());
                let broken=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap(),late.clone()).unwrap().with_figure_source(Source::Script(failing)).unwrap();
                let mut watching=Cable::open(&broken,&cookie,&streams).await;
                assert!(matches!(loading::prepare(&broken,user).await.unwrap(),loading::Snapshot::Cold));
                loading::publish(&broken,user).await.unwrap();
                late.set(now.utc()+chrono::Duration::seconds(120)); // the fill ends two minutes after it began
                let ended=watching.until(&wanted).await;
                assert_eq!(ended.len(),wanted.len(),"{name}: a fill that failed late never ended the wait");
                for html in ended.values() { assert!(!html.contains("widget--chart") && !html.contains("pnl-percent"), "{name}: a figure drawn from failed prices: {html}"); }
                // A page that stays mounted while its connection drops the final publication: its mailbox is past its
                // bounds, so the publication is dropped and the connection closed. The page reconnects and subscribes
                // again, asks nothing (`broadcast--on-connect` asks once), and ends with the current figures: replayed
                // while they are fresh, and refreshed once they expired, after a restart, after any replay miss.
                // Market answers are held back 300 ms, so the fill its first subscription asks for is still running when
                // its mailbox overflows.
                let open_app=|clock:std::sync::Arc<common::web::TestClock>| App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap(),clock).unwrap().with_figure_source(Source::Script(held.clone())).unwrap();
                let clock=common::web::TestClock::at(sc["at"].as_str().unwrap());
                let mounted_app=open_app(clock.clone());
                let mut mounted=Cable::open(&mounted_app,&cookie,&streams).await;
                mounted_app.hub.broadcast(&user_stream,&"x".repeat(deltabadger::web::cable::MAILBOX_BYTES+1));
                tokio::time::timeout(Duration::from_secs(5),async {
                    while !matches!(loading::prepare(&mounted_app,user).await.unwrap(),loading::Snapshot::Ready(..)) { tokio::time::sleep(Duration::from_millis(20)).await; }
                }).await.unwrap();
                loading::publish(&mounted_app,user).await.unwrap(); // the final publication, which the full mailbox drops
                let closed=tokio::time::timeout(Duration::from_secs(5),async {
                    use futures_util::StreamExt;
                    while let Some(Ok(message))=mounted.socket.next().await { assert!(!message.to_text().unwrap_or_default().contains("turbo-stream"),"{name}: a dropped publication arrived"); }
                }).await;
                assert!(closed.is_ok(),"{name}: a connection past its mailbox's bounds stayed open");
                drop(mounted);
                let kept=mounted_app.figure_service.settled(user);
                let mut again=Cable::open(&mounted_app,&cookie,&streams).await;
                let replayed=again.until(&wanted).await;
                delivered(name,"a reconnect after a dropped publication",&replayed,&v2);
                assert_eq!(mounted_app.figure_service.settled(user),kept,"{name}: fresh figures were refilled, not sent again");
                drop(again);
                // Idle past the cache's five minutes: nothing stale is sent; a refresh is filled and published, every target
                // of it, and the charts now end five minutes later than the replayed ones (2.x recorded neither).
                clock.set(now.utc()+chrono::Duration::seconds(301));
                let mut later=Cable::open(&mounted_app,&cookie,&streams).await;
                let refreshed=later.until(&wanted).await;
                assert_eq!(refreshed.keys().collect::<Vec<_>>(),wanted.iter().collect::<Vec<_>>(),"{name}: a reconnect after the figures expired");
                assert_ne!(mounted_app.figure_service.settled(user),kept,"{name}: expired figures were sent again, not refreshed");
                assert_ne!(refreshed,replayed,"{name}: the expired figures were sent again");
                // A publication held at the database while its figures expire delivers nothing: it asks for a refresh,
                // whose figures arrive instead.
                later.drain(&mounted_app,&user_stream).await;
                let held_serial=mounted_app.figure_service.settled(user);
                // The database is held first (the hold says so from inside it), so the publication always waits at it
                // whatever the scheduler does; the expiry passes while it waits, then the hold is released.
                let (holding,held)=std::sync::mpsc::channel::<()>();
                let (release,released)=std::sync::mpsc::channel::<()>();
                let busy=mounted_app.clone();
                let hold=tokio::spawn(async move { busy.db(move |_| { holding.send(()).ok(); released.recv().ok(); Ok(()) }).await });
                tokio::task::spawn_blocking(move || held.recv()).await.unwrap().unwrap();
                let publishing={ let app=mounted_app.clone(); tokio::spawn(async move { loading::publish(&app,user).await }) };
                tokio::time::sleep(Duration::from_millis(200)).await; // the publication reaches the held database
                clock.set(now.utc()+chrono::Duration::seconds(602));
                release.send(()).unwrap();
                hold.await.unwrap().unwrap();
                publishing.await.unwrap().unwrap();
                let renewed=later.until(&wanted).await;
                assert_eq!(renewed.len(),wanted.len(),"{name}: no figures after a publication its expiry overtook");
                assert_ne!(renewed,refreshed,"{name}: a publication delivered figures that expired while it was held");
                assert_ne!(mounted_app.figure_service.settled(user),held_serial,"{name}: no refresh after an expired publication");
                drop(later);
                // A restart (an eviction leaves the service the same way): nothing is kept, and the subscription asks.
                let restarted=open_app(common::web::TestClock::at(sc["at"].as_str().unwrap()));
                let mut after=Cable::open(&restarted,&cookie,&streams).await;
                delivered(name,"a reconnect after a restart",&after.until(&wanted).await,&v2);
            }
            // An order the engine wrote publishes its owner's figures again, from a fill of their own: the write moved the
            // revision (here it is written and put back, so the figures are 2.x's again), and the event alone is the trigger.
            if name == "owner_account" {
                let (events, heard) = tokio::sync::mpsc::unbounded_channel();
                let (stopper, stop) = tokio::sync::watch::channel(false);
                let follower = tokio::spawn(loading::follow(app.clone(), heard, stop));
                app.db(|c| { c.execute("UPDATE transactions SET quote_amount_exec=quote_amount_exec+1 WHERE id=(SELECT min(id) FROM transactions)",[])?;
                             c.execute("UPDATE transactions SET quote_amount_exec=quote_amount_exec-1 WHERE id=(SELECT min(id) FROM transactions)",[])?; Ok(()) }).await.unwrap();
                cable.drain(&app,&user_stream).await;
                events.send(EngineEvent::OrderUpdated { bot_id: sc["bot_ids"][0].as_i64().unwrap() }).unwrap();
                delivered(name,"an order the engine wrote",&cable.until(&wanted).await,&v2);
                // A burst of orders is one publication per account, not one per order.
                cable.drain(&app,&user_stream).await;
                let before=cable.frames;
                for bot in sc["bot_ids"].as_array().unwrap().iter().cycle().take(60) {
                    events.send(EngineEvent::OrderRecorded { bot_id: bot.as_i64().unwrap(), transaction_id: 1 }).unwrap();
                }
                delivered(name,"a burst of orders",&cable.until(&wanted).await,&v2);
                tokio::time::sleep(Duration::from_secs(1)).await;
                cable.drain(&app,&user_stream).await;
                assert_eq!(cable.frames-before,wanted.len()+FILTER_HEADLINES,"{name}: sixty orders published more than once");
                // Orders keep coming while a publication is held up (the web connection busy for 1.5 s): they are
                // marked as they come, one mark per bot, and the account publishes once more afterwards.
                let before=cable.frames;
                let busy=app.clone();
                let hold=tokio::spawn(async move { busy.db(|_| { std::thread::sleep(std::time::Duration::from_millis(1500)); Ok(()) }).await });
                let bots:Vec<i64>=sc["bot_ids"].as_array().unwrap().iter().map(|bot|bot.as_i64().unwrap()).collect();
                events.send(EngineEvent::OrderRecorded { bot_id: bots[0], transaction_id: 1 }).unwrap();
                tokio::time::sleep(Duration::from_millis(700)).await; // that burst is publishing now, held at the database
                for bot in bots.iter().cycle().take(3000) {
                    events.send(EngineEvent::OrderRecorded { bot_id: *bot, transaction_id: 1 }).unwrap();
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                assert_eq!(app.figure_service.marked(),bots.len(),"{name}: orders waited behind a publication instead of being marked");
                hold.await.unwrap().unwrap();
                delivered(name,"orders during a publication",&cable.until(&wanted).await,&v2);
                tokio::time::sleep(Duration::from_millis(1500)).await;
                cable.drain(&app,&user_stream).await;
                assert_eq!(cable.frames-before,2*(wanted.len()+FILTER_HEADLINES),"{name}: the held publication and one more for the orders behind it");
                // A publication that fails on a transient database error keeps its demand: here the bots table is away
                // while the order's mark is published, and back a moment later. The page receives the figures with no
                // other trigger, once a retry finds the database whole again.
                cable.drain(&app,&user_stream).await;
                app.db(|c| { c.execute_batch("ALTER TABLE bots RENAME TO bots_away")?; Ok(()) }).await.unwrap();
                events.send(EngineEvent::OrderUpdated { bot_id: sc["bot_ids"][0].as_i64().unwrap() }).unwrap();
                tokio::time::sleep(Duration::from_millis(1200)).await; // its first publication has failed
                app.db(|c| { c.execute_batch("ALTER TABLE bots_away RENAME TO bots")?; Ok(()) }).await.unwrap();
                delivered(name,"a publication retried after a database error",&cable.until(&wanted).await,&v2);
                // A publication that fails at the end of the fill it waited for (the user's locale column is away for a
                // moment: the fill never reads it, the publication does) is handed back to this service and retried: the
                // page receives the figures with no other trigger.
                cable.drain(&app,&user_stream).await;
                app.db(|c| { c.execute("UPDATE transactions SET quote_amount_exec=quote_amount_exec+1 WHERE id=(SELECT min(id) FROM transactions)",[])?;
                             c.execute("UPDATE transactions SET quote_amount_exec=quote_amount_exec-1 WHERE id=(SELECT min(id) FROM transactions)",[])?;
                             c.execute_batch("ALTER TABLE users RENAME COLUMN locale TO locale_away")?; Ok(()) }).await.unwrap();
                events.send(EngineEvent::OrderUpdated { bot_id: sc["bot_ids"][0].as_i64().unwrap() }).unwrap();
                tokio::time::sleep(Duration::from_millis(1500)).await; // the write's fill has ended, and its publication failed
                app.db(|c| { c.execute_batch("ALTER TABLE users RENAME COLUMN locale_away TO locale")?; Ok(()) }).await.unwrap();
                delivered(name,"a publication retried after the end of its fill",&cable.until(&wanted).await,&v2);
                // A publication whose reads of the bots fail once (the table is away while a page asks; the render's fallback
                // fails first, and stream construction would): nothing is recorded or delivered, the demand is kept and
                // retried, and once the table is back the mounted page and a page that connects afresh both end with every
                // figure; nothing complete and empty was kept to replay.
                cable.drain(&app,&user_stream).await;
                app.db(|c| { c.execute_batch("ALTER TABLE bots RENAME TO bots_away")?; Ok(()) }).await.unwrap();
                let asked=browser.send_body(&app,"POST","/en/broadcasts/global_pnl_update",Some(json!({}).to_string()),common::web::Csrf::Header,&[("content-type","application/json")]).await;
                assert_eq!(asked.status,200,"{name}: the request is answered whatever its publication does");
                tokio::time::sleep(Duration::from_millis(1200)).await; // its publication has failed, and a retry with it
                app.db(|c| { c.execute_batch("ALTER TABLE bots_away RENAME TO bots")?; Ok(()) }).await.unwrap();
                delivered(name,"a publication retried after its streams failed",&cable.until(&wanted).await,&v2);
                let mut afresh=Cable::open(&app,&cookie,&streams).await;
                delivered(name,"a reconnect after a publication whose streams failed",&afresh.until(&wanted).await,&v2);
                drop(afresh);
                // A subscription after a missed fill, while the key's credentials cannot be read (their column is away): the
                // read fails rather than meaning "no figures", the demand is kept and retried, and once the column is back the
                // page that subscribed ends with every figure, with no other request or event.
                app.db(|c| { c.execute("UPDATE transactions SET quote_amount_exec=quote_amount_exec+1 WHERE id=(SELECT min(id) FROM transactions)",[])?;
                             c.execute("UPDATE transactions SET quote_amount_exec=quote_amount_exec-1 WHERE id=(SELECT min(id) FROM transactions)",[])?;
                             c.execute_batch("ALTER TABLE api_keys RENAME COLUMN passphrase TO passphrase_away")?; Ok(()) }).await.unwrap();
                let mut missed=Cable::open(&app,&cookie,&streams).await;
                tokio::time::sleep(Duration::from_millis(1200)).await; // its subscription's read has failed, and a retry with it
                app.db(|c| { c.execute_batch("ALTER TABLE api_keys RENAME COLUMN passphrase_away TO passphrase")?; Ok(()) }).await.unwrap();
                delivered(name,"a subscription retried after its credentials could not be read",&missed.until(&wanted).await,&v2);
                drop(missed);
                // A fallback render (its fill failed) whose read of the account's bots fails once: no publication of the
                // headline alone is accepted, the demand is kept and retried, and once the bots are back the page ends with
                // every target's no-value markup.
                let mut failing=sc["script"].clone();
                for (key,reply) in failing.as_object_mut().unwrap() { if key.contains("/snapshots") { *reply=json!({"status":503,"body":{},"delay_ms":300}); } }
                let late=common::web::TestClock::at(sc["at"].as_str().unwrap());
                let broken=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap(),late.clone()).unwrap().with_figure_source(Source::Script(failing)).unwrap();
                let (_quiet,no_events)=tokio::sync::mpsc::unbounded_channel(); // held, so its `figures` service keeps running
                let (stop_broken,broken_stop)=tokio::sync::watch::channel(false);
                let broken_follower=tokio::spawn(loading::follow(broken.clone(),no_events,broken_stop));
                let mut watching=Cable::open(&broken,&cookie,&streams).await; // its subscription asks; the fill fails
                app.db(|c| { c.execute_batch("ALTER TABLE bots RENAME TO bots_away")?; Ok(()) }).await.unwrap();
                // Check the fallback's own boundary: the later stream lookup can also fail and mask a swallowed read.
                app.db(move |c| {
                    assert!(loading::render(c,user,&loading::Snapshot::Failed(None),"en","","",&deltabadger::engine::FixedClock(chrono::Utc::now())).is_err(),
                        "a fallback whose bots cannot be read must fail before constructing a partial page");
                    Ok(())
                }).await.unwrap();
                late.set(now.utc()+chrono::Duration::seconds(120)); // the fill ends two minutes after it began
                tokio::time::sleep(Duration::from_millis(1200)).await; // its publication's fallback has failed, and a retry with it
                app.db(|c| { c.execute_batch("ALTER TABLE bots_away RENAME TO bots")?; Ok(()) }).await.unwrap();
                let ended=watching.until(&wanted).await;
                assert_eq!(ended.len(),wanted.len(),"{name}: a fallback whose bots could not be read published part of the page");
                for html in ended.values() { no_widget(html,None); }
                drop(watching);
                stop_broken.send(true).unwrap();
                assert_eq!(tokio::time::timeout(Duration::from_secs(5),broken_follower).await.unwrap().unwrap(),Ok(()));
                // The engine's own path, on a copy of this database (Decision 9): a publication has read, rendered and
                // checked the account and is held just before it delivers while a real follow-up poll commits a terminal fill
                // of a stopped bot, whose row carries a malformed `updated_at`. The poll announces the bot unconditionally,
                // its mark brings a later publication, and the page ends on the figures after the fill with no request of
                // its own. The copy's
                // bots are stopped and its other open orders closed, so the engine polls that order only: a basket's, as the
                // engine takes outstanding work only from a bot it can run (a regular basket, no rebalance or liquidation).
                let copy=tempfile::tempdir().unwrap();
                let primary=copy.path().join("production.sqlite3");
                app.db({ let primary=primary.to_string_lossy().to_string(); move|c| { c.execute("VACUUM INTO ?1",[primary])?; Ok(()) } }).await.unwrap();
                rusqlite::Connection::open(dir.join("production_queue.sqlite3")).unwrap()
                    .execute("VACUUM INTO ?1",[copy.path().join("production_queue.sqlite3").to_string_lossy().to_string()]).unwrap();
                let (tx,ext,symbol,notional,qty,price):(i64,String,String,String,String,String)={
                    let c=rusqlite::Connection::open(&primary).unwrap();
                    deltabadger::sync::balance_store::fallback(&c).unwrap();
                    c.execute("UPDATE bots SET status=2",[]).unwrap();
                    c.execute("UPDATE transactions SET external_status=2 WHERE status=0 AND external_status IN (0,1)",[]).unwrap();
                    let order=c.query_row("SELECT t.id,t.external_id,coalesce(t.base,''),coalesce(CAST(t.quote_amount AS TEXT),''),CAST(t.amount_exec AS TEXT),CAST(t.price AS TEXT) \
                        FROM transactions t JOIN bots b ON b.id=t.bot_id WHERE b.user_id=?1 AND b.type='Bots::DcaMultiAsset' AND t.transaction_type='REGULAR' \
                        AND NOT EXISTS (SELECT 1 FROM transactions o WHERE o.bot_id=b.id AND o.transaction_type!='REGULAR') AND t.status=0 AND t.external_status=2 AND t.amount_exec>0 AND t.price>0 \
                        AND t.external_id IS NOT NULL ORDER BY t.id DESC LIMIT 1",[user],|r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).unwrap();
                    c.execute("UPDATE transactions SET external_status=1,amount_exec=NULL,quote_amount_exec=NULL WHERE id=?1",[order.0]).unwrap();
                    // A malformed `updated_at` (an integer, not a time) is there before the poll: nothing the engine reads to
                    // announce may stand between the poll's write and the bot's announcement.
                    c.execute("UPDATE transactions SET updated_at=0 WHERE id=?1",[order.0]).unwrap();
                    order
                };
                let mut script=serde_json::Map::new();
                script.insert(format!("GET /v2/orders/{ext}"),json!([{ "status": 200, "body": { "id": ext, "status": "filled", "symbol": symbol, "type": "market", "side": "buy",
                    "notional": (!notional.is_empty()).then_some(notional), "qty": null, "filled_qty": qty, "filled_avg_price": price, "limit_price": null } }]));
                let at:chrono::DateTime<chrono::Utc>=sc["at"].as_str().unwrap().parse().unwrap();
                let cipher=deltabadger::crypto::Cipher::new(&deltabadger::crypto::EncryptionKeys::resolve(&env,common::web::SECRET).unwrap());
                // The barrier: the armed clock holds the publication's second reading, taken after it rendered and checked
                // the account and just before it delivers, until the engine, on a thread of its own, has committed the
                // fill. Nothing the publication does can see the fill: only the engine's announcement brings the page to it.
                let gate=std::sync::Arc::new(Gate { clock: common::web::TestClock::at(sc["at"].as_str().unwrap()), armed: Default::default() });
                let (read,arrived)=std::sync::mpsc::channel::<()>();
                let (resume,go)=std::sync::mpsc::channel::<()>();
                let (receiver,events_from_engine)=std::sync::mpsc::channel();
                // The engine lives until the test is done with it: its events' channel closing would end `follow`'s reading.
                let (done,engine_done)=std::sync::mpsc::channel::<bool>();
                let (finish,finished)=std::sync::mpsc::channel::<()>();
                let copy_dir=copy.path().to_path_buf();
                let engine=std::thread::spawn(move || {
                    let rt=tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                    rt.block_on(async move {
                        let paths=deltabadger::store::Paths::from_env(&|_| None,&copy_dir);
                        let primary=deltabadger::store::open(&paths).unwrap().primary; deltabadger::store::test_support::migrate(&primary).unwrap(); // as run/serve do
                        let mut engine=deltabadger::engine::run::Engine::new(primary,
                            Scripted(deltabadger::venue::http::ScriptedTransport::from_script(&Value::Object(script))),cipher,deltabadger::lease::lock(&paths,at).unwrap());
                        receiver.send(engine.subscribe_to(EngineEvent::is_order)).unwrap();
                        arrived.recv().unwrap(); // the publication has rendered and checked the account, and waits at the clock
                        // The engine's first step takes over the install; a later one polls every outstanding order.
                        let filled=|engine:&deltabadger::engine::run::Engine<Scripted>| engine.primary.query_row("SELECT external_status FROM transactions WHERE id=?1",[tx],|r| r.get::<_,i64>(0)).unwrap()==2;
                        for step in 0..6 {
                            if filled(&engine) { break; }
                            deltabadger::engine::run::step(&mut engine,&deltabadger::engine::FixedClock(at+chrono::Duration::seconds(60+10*step))).await.unwrap();
                        }
                        done.send(filled(&engine)).unwrap();
                        resume.send(()).unwrap();
                        let _ = finished.recv();
                    })
                });
                // No ping or recheck reads the clock while the gate is armed: only the publication does.
                let copy_app=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(&primary).unwrap(),gate.clone()).unwrap()
                    .with_figure_source(Source::Script(held.clone())).unwrap().with_cable_timing(Duration::from_secs(3600),Duration::from_secs(3600)).unwrap();
                let (stop_copy,copy_stop)=tokio::sync::watch::channel(false);
                let copy_follower=tokio::spawn(loading::follow(copy_app.clone(),events_from_engine.recv().unwrap(),copy_stop));
                let mut page=Cable::open(&copy_app,&cookie,&streams).await;
                let before=page.until(&wanted).await; // its subscription asked: the figures before the fill
                assert_eq!(before.len(),wanted.len(),"{name}: the copy's figures before the fill");
                *gate.armed.lock().unwrap()=Some((1,read,go));
                loading::publish(&copy_app,user).await.unwrap(); // reads, renders and checks; waits while the engine commits; delivers
                assert!(gate.armed.lock().unwrap().is_none(),"{name}: the publication never reached the barrier");
                assert!(engine_done.recv().unwrap(),"{name}: the engine's poll committed the fill");
                let truth_app=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(&primary).unwrap(),common::web::TestClock::at(sc["at"].as_str().unwrap())).unwrap().with_figure_source(Source::Script(held.clone())).unwrap();
                let truth=Cable::open(&truth_app,&cookie,&streams).await.until(&wanted).await;
                assert_eq!(truth.len(),wanted.len(),"{name}: a fresh process published the figures after the fill");
                assert_ne!(truth,before,"{name}: the fill changed no figure");
                let mut seen=BTreeMap::new();
                let converged=tokio::time::timeout(Duration::from_secs(10),async {
                    while !wanted.iter().all(|key| seen.get(key)==truth.get(key)) {
                        let value=page.next().await;
                        let (Some(identifier),Some(html))=(value["identifier"].as_str(),value["message"].as_str()) else { continue };
                        seen.insert((page.streams[identifier].clone(),target(html)),html.to_string());
                    }
                }).await;
                assert!(converged.is_ok(),"{name}: the page did not end on the figures after the fill");
                tokio::time::sleep(Duration::from_secs(1)).await;
                copy_app.hub.broadcast(&user_stream,"settled");
                loop {
                    let value=page.next().await;
                    if value["message"]=="settled" { break; }
                    let (Some(identifier),Some(html))=(value["identifier"].as_str(),value["message"].as_str()) else { continue };
                    seen.insert((page.streams[identifier].clone(),target(html)),html.to_string());
                }
                assert!(wanted.iter().all(|key| seen.get(key)==truth.get(key)),"{name}: an older publication came after the figures of the fill");
                finish.send(()).unwrap();
                engine.join().unwrap();
                stop_copy.send(true).unwrap();
                assert_eq!(tokio::time::timeout(Duration::from_secs(5),copy_follower).await.unwrap().unwrap(),Ok(()));
                stopper.send(true).unwrap();
                assert_eq!(tokio::time::timeout(Duration::from_secs(5),follower).await.unwrap().unwrap(),Ok(()));
            }
            // A correction to an existing fill must invalidate without a new transaction id.
            if name == "owner_account" {
                let original=app.db(|c| Ok(c.query_row("SELECT quote_amount_exec FROM transactions ORDER BY id LIMIT 1",[],|r|r.get::<_,rusqlite::types::Value>(0))?)).await.unwrap();
                app.db(|c| { c.execute("UPDATE transactions SET quote_amount_exec=quote_amount_exec+1 WHERE id=(SELECT min(id) FROM transactions)",[])?; Ok(()) }).await.unwrap();
                // Never served as current: a refill runs, and what was kept shows meanwhile, as 2.x's cache does until its recompute.
                assert!(matches!(loading::prepare(&app,user).await.unwrap(),loading::Snapshot::Stale(..)));
                tokio::time::timeout(std::time::Duration::from_secs(5),async {
                    loop {
                        match loading::prepare(&app,user).await.unwrap() {
                            loading::Snapshot::Ready(..)=>break,
                            loading::Snapshot::Failed(_)=>panic!("corrected fill failed"),
                            _=>tokio::task::yield_now().await,
                        }
                    }
                }).await.unwrap();
                app.db(move|c| { c.execute("UPDATE transactions SET quote_amount_exec=?1 WHERE id=(SELECT min(id) FROM transactions)",[original])?; Ok(()) }).await.unwrap();
            }

        }
        if name == "split_fresh" {
            unreadable_split_report(&dir, &sc, &expected, now, name).await;
            let later = now.plus_seconds(3 * 86_400).unwrap();
            let mut after = sc.clone();
            after["at"] = json!(later.utc().to_rfc3339());
            unreadable_split_report(&dir, &after, &expected, later, "split_quarantine_over").await;
        }
        let reader = Reader::new(&cache, now.utc().timestamp());
        let actual = deltabadger::web::figure::account(&c, sc["user_id"].as_i64().unwrap(), &reader, now, "en", "token", "").unwrap();
        if FRAMED_SIGNALS.contains(&name) && std::env::var("FIGURE_ROUTES").as_deref() != Ok("0") { signal_pages(name, &dir, &sc, &expected, &actual, now).await; }
        if name.starts_with("framed_rebalance_") && !name.starts_with("framed_rebalance_halt") && std::env::var("FIGURE_ROUTES").as_deref() != Ok("0") { rebalance_pages(name, &dir, &sc, &expected, now).await; }
        if ["framed_rebalance_drift_under", "owner_account"].contains(&name) && std::env::var("FIGURE_ROUTES").as_deref() != Ok("0") { rule_saves(name, &dir, &sc, now).await; }
        if name.starts_with("pair_") || name.starts_with("signal_") || name.starts_with("framed_signal_") || name == "account_pair_bot" { pairs += 1; }
        // Which caches 2.x writes for a pair (Measurable's three layers), as the page reads them.
        let flags = |id: &str| (actual["bots"][id]["cached"].as_bool().unwrap(), actual["bots"][id]["chart_cached"].as_bool().unwrap());
        match name {
            "pair_buys" | "pair_crypto" | "signal_first_sell" | "pair_restating" | "pair_display_raised" => assert_eq!(flags("1"), (true, true), "{name}"),
            "pair_no_orders" | "pair_submitted_unfilled" | "pair_no_ticker" | "pair_tickerless_two_spellings" => assert_eq!(flags("1"), (false, false), "{name}"),
            "pair_candles_failed" => {
                assert_eq!(flags("1"), (true, false), "{name}: the live figures cached, the marked chart not");
                assert_eq!(actual["history_loading"], true, "{name}: a cached bot without a marked chart: the page's history waits");
            }
            _ => {}
        }
        if STALE_PAIRS.contains(&name) {
            // D3 (3.0, Rust only): a pair whose prices are stale states nothing priced, as a stale basket does: no tile figure,
            // no portfolio value, no row value or P/L, no chart and no headline. 2.x draws each from the last fill's price
            // (its broadcast and chart frame draw the stale chart). The notice says the prices could not be read.
            for (id, parts) in expected["bots"].as_object().unwrap() {
                assert!(parts["chart"].as_str().unwrap().contains("data-bot--chart-series"), "{name}: 2.x draws the stale chart");
                let ours = &actual["bots"][id];
                assert_eq!(ours["cached"], false, "{name}: 2.x never caches stale figures");
                no_widget(ours["tile"].as_str().unwrap(), Some("pnl_bots_"));
                assert_eq!(ours["chart"].as_str().unwrap(), deltabadger::web::figure::NOT_CHARTED, "{name}: chart");
                let metrics = ours["metrics"].as_str().unwrap();
                assert!(metrics.contains("<div class=\"widget notice\" role=\"status\">\n    <p class=\"notice__line\">Prices could not be read from the exchange."), "{name}: {metrics}");
                assert_eq!(metrics.matches("no-value").count(), 3, "{name}: the portfolio value, the row's value and its P/L: {metrics}");
                let v2 = parts["metrics"].as_str().unwrap();
                let table = |html: &str| { let doc = scraper::Html::parse_fragment(html); doc.select(&scraper::Selector::parse("tr[data-symbol] td:nth-child(3)").unwrap()).map(|e| e.text().collect::<String>()).collect::<Vec<_>>() };
                assert_eq!(table(metrics), table(v2), "{name}: the amount held is known without a price");
            }
            assert_eq!(actual["account"].as_str().unwrap(), "<div id=\"global-pnl\"></div>", "{name}: account");
            continue;
        }
        // What 2.x would hold cached, which decides whether its bot page draws the chart inline: never for a bot with no
        // chart point (no_orders), always for a priced one (basket_buys).
        if ["no_orders", "basket_buys"].contains(&name) {
            for parts in actual["bots"].as_object().unwrap().values() { assert_eq!(parts["cached"].as_bool(), Some(name == "basket_buys"), "{name}: cached"); }
        }
        if ["split_fresh", "split_unsized"].contains(&name) {
            for parts in actual["bots"].as_object().unwrap().values() {
                for part in ["tile", "metrics", "chart"] {
                    let html = parts[part].as_str().unwrap();
                    assert!(!html.contains("data-bot--chart-series") && !html.contains("data-bot--chart-src"));
                    assert!(!html.contains("rbutton--success"));
                }
                // The tile and the chart cannot be stated: neither is shown, and their targets stay.
                no_widget(parts["tile"].as_str().unwrap(), Some("pnl_bots_"));
                assert_eq!(parts["chart"].as_str().unwrap(), "<div id=\"chart\" hidden=\"hidden\">\n</div>\n", "{name}: chart");
            }
            // Live updates replace the same targets with the same nothing.
            for (_, payload) in deltabadger::web::figure::streams(&c, sc["user_id"].as_i64().unwrap(), &actual).unwrap() {
                if !payload.contains("target=\"metrics\"") { no_widget(&payload, None); }
            }
            let metrics = scraper::Html::parse_fragment(actual["bots"]["1"]["metrics"].as_str().unwrap());
            let rows = metrics.select(&scraper::Selector::parse("tr[data-symbol]").unwrap()).collect::<Vec<_>>();
            assert!(!rows.is_empty(), "{name}: known quantities disappeared");
            for row in rows {
                assert_eq!(row.select(&scraper::Selector::parse(".no-value").unwrap()).count(), 2, "{name}: stale holding value or P/L published");
            }
            assert_eq!(actual["account"].as_str().unwrap(), "<div id=\"global-pnl\"></div>", "{name}: stale account published");
            assert!(!actual["account"].as_str().unwrap().contains("<svg"), "{name}: stale sparkline published");
            continue; // Deliberate unavailable state; 2.x retains stale ledger figures here.
        }
        if name.starts_with("locked_") {
            assert!(expected["bots"]["1"]["metrics"].as_str().unwrap().contains("wash_sale_table"), "{name}: 2.x did not record a lock");
        }
        if name == "index_specials" {
            // The bot page of an index bot with liquidation, redeploy and rebalance legs, once its figures are filled: served,
            // with the metrics 2.x rendered (less the redeploy refusal this build adds, as for the fragments below).
            use deltabadger::web::{App,Config,session::{self,SessionData},figure::loading::{self,Source}};
            let env=common::web::env(common::web::SECRET);
            let app=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap(),common::web::TestClock::at(sc["at"].as_str().unwrap()))
                .unwrap().with_figure_source(Source::Script(sc["script"].clone())).unwrap();
            let user=sc["user_id"].as_i64().unwrap();
            let password:String=c.query_row("SELECT encrypted_password FROM users WHERE id=?1",[user],|r|r.get(0)).unwrap();
            let signed=SessionData { user:Some((user,password.chars().take(29).collect())),..SessionData::default() };
            let mut browser=common::web::Browser { cookie:Some(session::seal(&app.keys.session,&signed,now.utc())),page:None };
            loading::publish(&app,user).await.unwrap();
            tokio::time::timeout(Duration::from_secs(10),async { loop {
                match loading::prepare(&app,user).await.unwrap() {
                    loading::Snapshot::Ready(..)=>break,
                    loading::Snapshot::Failed(why)=>panic!("{name}: fill failed: {why:?}"),
                    _=>tokio::task::yield_now().await,
                }
            } }).await.unwrap();
            let id=sc["bot_ids"][0].to_string();
            let page=browser.get(&app,&format!("/bots/{id}")).await;
            assert_eq!(page.status,200,"{name}: {}",page.body);
            let selector=scraper::Selector::parse("#metrics").unwrap();
            let got=scraper::Html::parse_document(&page.body).select(&selector).next().unwrap().html();
            let want=scraper::Html::parse_fragment(expected["bots"][&id]["metrics"].as_str().unwrap());
            let want=want.select(&selector).next().unwrap().html();
            assert_eq!(common::html::normalize(&got),common::html::normalize(&want),"{name}: GET /bots/{id}");
        }
        if name == "price_untraded" {
            let document=scraper::Html::parse_fragment(actual["bots"]["1"]["metrics"].as_str().unwrap());
            let row=document.select(&scraper::Selector::parse("tr[data-symbol=BBB]").unwrap()).next().unwrap();
            assert_eq!(row.select(&scraper::Selector::parse(".no-value").unwrap()).count(),2);
            assert_eq!(row.select(&scraper::Selector::parse(".rbutton--success").unwrap()).count(),0);
            assert!(row.text().collect::<String>().contains("1.464973"));
            assert!(!row.text().collect::<String>().contains("-100"));
            assert!(!actual["bots"]["1"]["chart"].as_str().unwrap().contains("data-bot--chart-src"));
        }
        if std::env::var("FIGURE_BROADCASTS").as_deref() != Ok("0") {
            let streams=deltabadger::web::figure::streams(&c,sc["user_id"].as_i64().unwrap(),&actual).unwrap();
            for (stream,payload) in streams {
                let document=scraper::Html::parse_fragment(&payload);
                let selector=scraper::Selector::parse("turbo-stream").unwrap();
                let target=document.select(&selector).next().unwrap().value().attr("target").unwrap();
                // D-REB-DRIFT-LATE: 2.x never broadcasts the drift readout; it renders it with the page, cold or warm.
                if target == "settings-rebalance-info" {
                    rebalance_broadcast(name, &payload, &expected, scratch.path());
                    continue;
                }
                // 3.0's headline per filter of the bot list, each on its own target: 2.x broadcasts one.
                if target.starts_with("global-pnl-") {
                    assert!(payload.contains(&format!("<div id=\"{target}\"")), "{name}: the replacement keeps its target: {payload}");
                    continue;
                }
                let wanted=expected["broadcasts"].as_array().unwrap().iter().find(|entry| {
                    entry[0]==stream && entry[1].as_str().is_some_and(|s| s.contains(&format!("target=\"{target}\"")))
                }).unwrap_or_else(||panic!("{name}: no 2.x broadcast to {stream} {target}"));
                if ["price_untraded", "index_rotation", "old_rows"].contains(&name) { continue; }
                // This grid renders `actual` with a page's token ("token"); a real broadcast has none, as 2.x's has none.
                let payload = if name == "redeploy_halt" || name.starts_with("framed_rebalance_halt") { payload.replace(GRID_TOKEN_FIELD, "") } else { payload };
                let payload=common::html::without_rebalance_attestation(&payload,&c);
                if SELL_ONLY_PAIRS.contains(&name) && target == "metrics" { assert_eq!(sell_only_table(&payload, false), sell_only_table(wanted[1].as_str().unwrap(), true), "{name} broadcast metrics"); continue; }
                // D-SELL-ONLY-TILE: no percentage of nothing. D-SELL-ONLY-CHART: the series are this build's own.
                if SELL_ONLY_PAIRS.contains(&name) && target.starts_with("pnl_bots_") {
                    let tile = sell_only_tile(target.trim_start_matches("pnl_bots_signal_"));
                    assert_eq!(payload, deltabadger::web::turbo::stream("replace", target, &tile), "{name} broadcast tile");
                    continue;
                }
                if SELL_ONLY_PAIRS.contains(&name) && target == "chart" { assert_eq!(common::html::normalize(&sell_only_chart(&shell(&payload))), common::html::normalize(&sell_only_chart(&shell(wanted[1].as_str().unwrap()))), "{name} broadcast chart"); continue; }
                assert_eq!(common::html::normalize(&shell(&payload)),common::html::normalize(&shell(wanted[1].as_str().unwrap())),"{name} broadcast {stream} {target}");
            }
        }
        let components = std::env::var("FIGURE_PARTS").unwrap_or_else(|_| "tile,metrics,chart,account".into());
        if components.split(',').any(|p| p == "account") {
            let got = actual["account"].as_str().unwrap();
            if ["price_untraded", "index_rotation", "old_rows"].contains(&name) { assert_eq!(got, "<div id=\"global-pnl\"></div>", "{name} account"); }
            else { assert_eq!(common::html::normalize(got),common::html::normalize(expected["account"].as_str().unwrap()),"{name} account"); }
        }
        for (id, parts) in expected["bots"].as_object().unwrap() {
            for part in components.split(',').filter(|p| *p != "account") {
                let got = &actual["bots"][id][part];
                if name == "price_untraded" || name == "index_rotation" || name == "old_rows" {
                    // Missing prices: the holdings keep a dash per unknown value; the tile and chart are not shown at all.
                    let got = got.as_str().unwrap();
                    match part { "metrics" => assert!(got.contains("no-value"), "{name} {part}"), "chart" => assert_eq!(got, "<div id=\"chart\" hidden=\"hidden\">\n</div>\n", "{name} chart"), _ => no_widget(got, Some("pnl_bots_")) }
                    continue;
                }
                let got = got.as_str().unwrap().to_string();
                // 2.x records these fragments without a request, so its Clear has no token field; this grid's has "token".
                let got = if name == "redeploy_halt" || name.starts_with("framed_rebalance_halt") { got.replace(GRID_TOKEN_FIELD, "") } else { got };
                let got=common::html::without_rebalance_attestation(&got,&c);
                if SELL_ONLY_PAIRS.contains(&name) && part == "metrics" {
                    // D4 (3.0, Rust only): a pair that only sells states what it sold and what that brought in, where 2.x states an
                    // investment; its row and totals are 2.x's.
                    assert!(got.contains("Sold") && got.contains("Received") && !got.contains("Invested"), "{name}: {got}");
                    assert!(parts[part].as_str().unwrap().contains("Invested"), "{name}: 2.x states an investment");
                    assert_eq!(sell_only_table(&got, false), sell_only_table(parts[part].as_str().unwrap(), true), "{name} bot {id} metrics");
                    continue;
                }
                // D-SELL-ONLY-TILE: its tile states no percentage of nothing, where 2.x states 0.00%.
                if SELL_ONLY_PAIRS.contains(&name) && part == "tile" { assert_eq!(got, sell_only_tile(id), "{name} bot {id} tile"); continue; }
                // D-SELL-ONLY-CHART: its chart draws what it received; the rest is 2.x's.
                if SELL_ONLY_PAIRS.contains(&name) && part == "chart" {
                    assert!(got.contains("data-bot--chart-received-value=\"unknown\""), "{name}: {got}");
                    assert_eq!(common::html::normalize(&sell_only_chart(&shell(&got))), common::html::normalize(&sell_only_chart(&shell(parts[part].as_str().unwrap()))), "{name} bot {id} chart");
                    continue;
                }
                if name == "stranded_offset" && part == "metrics" {
                    // D-6C-9: 2.x's clamp to zero, and a read never rewrites the saved decline.
                    assert_eq!(expected["offset"][0], expected["offset"][1], "{name}: a 2.x read keeps the saved decline");
                }
                assert_eq!(common::html::normalize(&shell(&got)), common::html::normalize(&shell(parts[part].as_str().unwrap())), "{name} bot {id} {part}");
            }
        }
    }
    assert_eq!(noted, ["index_specials", "liquidations", "locked_sold", "locked_sold_gb", "old_rows", "redeploy_halt", "sold_out", "tax_lots"].map(String::from).into(),
               "the scenarios whose realised P/L note 2.x rendered");
    assert_eq!(currencies, 109, "the display-currency scenarios and the sign boundaries (page_figures.rb)");
    assert_eq!(pairs, 28, "the pair scenarios (page_figures.rb PAIRS and its variants)");
}

/// D-REBALANCE-REALISES: 2.x's realised P/L note in every rendered text, rewritten to this build's; how many it rewrote.
fn realised_note(v: &mut Value) -> usize {
    const V2: &str = "From selling assets. Rebalancing is not counted.";
    match v {
        Value::String(s) if s.contains(V2) => { let n = s.matches(V2).count(); *s = s.replace(V2, "From selling assets."); n }
        Value::Array(a) => a.iter_mut().map(realised_note).sum(),
        Value::Object(o) => o.values_mut().map(realised_note).sum(),
        _ => 0,
    }
}

/// Pair scenarios whose prices are stale (D3), and those whose every order is a sell (D4).
const STALE_PAIRS: [&str; 4] = ["pair_price_refused", "pair_split_quarantine", "pair_unresolved_split", "framed_signal_price_refused"];
const SELL_ONLY_PAIRS: [&str; 1] = ["signal_sell_only"];
/// The pair scenarios recorded as signal bots, whose pages this build serves (the recorded FRAMED).
const FRAMED_SIGNALS: [&str; 4] = ["signal_sell_only", "framed_signal_buys", "framed_signal_candles_failed", "framed_signal_price_refused"];

/// A pair panel's holdings table, which D4 leaves as 2.x renders it.
const GRID_TOKEN_FIELD: &str = "<input type=\"hidden\" name=\"authenticity_token\" value=\"token\" autocomplete=\"off\" />";

/// D-SELL-ONLY-CHART: a sell-only pair's chart draws what it received (and that cost, when known), not 2.x's investment,
/// and its value mode is named for it: the series, the P/L curve, the marker and the mode switch are this build's own; the
/// rest of the chart (labels, marks, logos, layout) is compared as 2.x wrote it.
fn sell_only_chart(html: &str) -> String {
    let attributes = regex::Regex::new(r#" data-bot--chart-(series|pnl|received)-value="[^"]*""#).unwrap();
    let modes = regex::Regex::new(r#"bot--chart#mode">[\s\S]*?</div>\s*<div class="widget--chart__summary""#).unwrap();
    modes.replace_all(&attributes.replace_all(html, ""), r#"bot--chart#mode"></div><div class="widget--chart__summary""#).into_owned()
}

/// D-SELL-ONLY-TILE: the tile this build writes for a sell-only signal bot whose cost is not known, byte for byte: its
/// target with no figure, where 2.x states 0.00% of nothing.
fn sell_only_tile(id: &str) -> String { format!("<div id=\"pnl_bots_signal_{id}\">\n</div>\n") }

/// A sell-only pair's holdings table, compared with 2.x's but for D-SELL-ONLY-ROW: its row states no P/L of its orders
/// ("—"), where 2.x states the +0.0% its orders book (each sale bought at its own price). Mapped on 2.x's side only: this
/// build's table holds no percent there, so a figure it printed would fail the comparison. `recorded`: 2.x's html.
fn sell_only_table(html: &str, recorded: bool) -> Vec<String> {
    let doc = scraper::Html::parse_fragment(html);
    let table = doc.select(&scraper::Selector::parse("#assets_metrics_table").unwrap()).next().expect("no holdings table").html();
    common::html::normalize(&if recorded { table.replace("<b>+0.0%</b>", "<span class=\"no-value\">—</span>") } else { table })
}

/// A signal bot's page and its chart frame, cold and then warm, against 2.x's (the recorded `pages`): cold, the loading
/// panel 2.x sends and the frame that asks; warm, the panel and the chart as 2.x caches them, apart from D3 (a stale pair's
/// panel is this build's, and its frame answers no chart) and D4 (a sell-only pair's grid).
async fn signal_pages(name: &str, dir: &Path, sc: &Value, expected: &Value, actual: &Value, now: At) {
    use deltabadger::web::{App,Config,session::{self,SessionData},figure::loading::{self,Source}};
    let env=common::web::env(common::web::SECRET);
    let app=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap(),common::web::TestClock::at(sc["at"].as_str().unwrap()))
        .unwrap().with_figure_source(Source::Script(sc["script"].clone())).unwrap();
    let user=sc["user_id"].as_i64().unwrap();
    let password:String=rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap().query_row("SELECT encrypted_password FROM users WHERE id=?1",[user],|r|r.get(0)).unwrap();
    let signed=SessionData { user:Some((user,password.chars().take(29).collect())),..SessionData::default() };
    let mut browser=common::web::Browser { cookie:Some(session::seal(&app.keys.session,&signed,now.utc())),page:None };
    let metrics=|body: &str| { let doc=scraper::Html::parse_document(body); common::html::normalize(&doc.select(&scraper::Selector::parse("#metrics").unwrap()).next().unwrap_or_else(|| panic!("{name}: no #metrics in {}", &body[body.len().saturating_sub(3000)..])).html()) };
    let ids:Vec<String>=sc["bot_ids"].as_array().unwrap().iter().map(|id|id.to_string()).collect();
    // Cold: the figures' compute permit held, so the page is read while nothing is known.
    let held=app.figure_service.compute().acquire_owned().await.unwrap();
    for id in &ids {
        chart_frames(name,"cold",id,&mut browser,&app,&expected["cold"]["bots"][id]).await;
        let page=browser.get(&app,&format!("/bots/{id}")).await.body;
        assert_eq!(metrics(&page),metrics(expected["cold"]["bots"][id]["page"].as_str().unwrap()),"{name} cold: the loading panel");
    }
    drop(held);
    loading::publish(&app,user).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10),async { loop {
        match loading::prepare(&app,user).await.unwrap() { loading::Snapshot::Ready(..)=>break, loading::Snapshot::Failed(why)=>panic!("{name}: fill failed: {why:?}"), _=>tokio::time::sleep(Duration::from_millis(20)).await }
    } }).await.unwrap();
    for id in &ids {
        let v2=&expected["warm"]["bots"][id];
        if STALE_PAIRS.contains(&name) {
            // 2.x caches nothing stale: its page still loads, and its frame draws the stale chart (D3: this build's draws none).
            let page=browser.get(&app,&format!("/bots/{id}")).await;
            assert_eq!(page.status,200,"{name}: {}",page.body);
            assert_eq!(bot_chart(&page.body),bot_chart(v2["page"].as_str().unwrap()),"{name} warm: the page's chart frame");
            assert_eq!(metrics(&page.body),metrics(actual["bots"][id]["metrics"].as_str().unwrap()),"{name} warm: the stale panel");
            let src=bot_chart(&page.body).0.expect("a frame that asks");
            let frame=browser.get(&app,&src).await;
            assert!(frame.body.contains("<div id=\"chart\" hidden=\"hidden\">"),"{name}: D3, no stale chart: {}",frame.body);
            assert!(v2["chart"].as_str().unwrap().contains("data-bot--chart-series"),"{name}: 2.x's frame draws the stale chart");
            continue;
        }
        chart_frames(name,"warm",id,&mut browser,&app,v2).await;
        let page=browser.get(&app,&format!("/bots/{id}")).await.body;
        if SELL_ONLY_PAIRS.contains(&name) { assert_eq!(sell_only_table(&page, false),sell_only_table(v2["page"].as_str().unwrap(), true),"{name} warm: the holdings"); }
        else { assert_eq!(metrics(&page),metrics(v2["page"].as_str().unwrap()),"{name} warm: the panel"); }
    }
}

/// Normalized, without the form token field: 2.x's recorded pages run without forgery protection (the test environment).
fn tokenless(html: &str) -> Vec<String> {
    let mut out = vec![];
    let mut skip = false;
    for line in common::html::normalize(html) {
        if skip { skip = false; if line.trim() == "</input>" { continue; } }
        if line.contains("name=\"authenticity_token\"") { skip = true; continue; }
        out.push(line);
    }
    out
}
/// `#settings-rebalance-info` and the rule's whole form (the one holding the rebalance toggle), as served.
fn rebalance_rule(body: &str) -> (String, String) {
    let doc = scraper::Html::parse_document(body);
    let info = doc.select(&scraper::Selector::parse("#settings-rebalance-info").unwrap()).next().map(|e| e.html()).unwrap_or_default();
    let toggle = doc.select(&scraper::Selector::parse("input[type=checkbox][name$=\"[rebalance_enabled]\"]").unwrap()).next().expect("no rebalance rule");
    let form = toggle.ancestors().filter_map(scraper::ElementRef::wrap).find(|e| e.value().name() == "form").expect("the rule's form");
    (info, form.html())
}
/// D-REB-DRIFT-LATE, the one place it shows: the note alone where 2.x's page also has the drift readout under it (the
/// fragment with its readout, the second <div>, left out).
fn note_only(v2: &str) -> String {
    let doc = scraper::Html::parse_fragment(v2);
    let note = doc.select(&scraper::Selector::parse("#settings-rebalance-info > div").unwrap()).next().expect("2.x's note").html();
    format!("<small id=\"settings-rebalance-info\" class=\"small-info\">\n    {note}\n    \n  </small>")
}
/// D-REB-DRIFT-LATE on the figures' stream: what follows the page is the readout 2.x rendered with its cold page.
fn drift_late(name: &str, payload: &str, expected: &Value) {
    let v2 = expected["cold"]["bots"]["1"]["page"].as_str().unwrap_or_else(|| panic!("{name}: a drift readout on a page the grid does not frame"));
    let document = scraper::Html::parse_document(v2);
    let info = document.select(&scraper::Selector::parse("#settings-rebalance-info").unwrap()).next()
        .unwrap_or_else(|| panic!("{name}: no 2.x rebalance note")).html();
    assert_eq!(info.contains("off its target split"), !name.starts_with("framed_rebalance_halt"),
        "{name}: 2.x reads drift only when the swap is not halted");
    let streamed = scraper::Html::parse_fragment(payload);
    let template = streamed.select(&scraper::Selector::parse("template").unwrap()).next().unwrap().inner_html();
    assert_eq!(common::html::normalize(template.trim_end()), common::html::normalize(&info), "{name}: the streamed drift readout");
}

/// A selling basket hides the rule. Its streamed note targets no element; compare the fragment
/// with 2.x's halted buying twin, which renders that same note, instead of requiring a form.
fn rebalance_broadcast(name: &str, payload: &str, expected: &Value, root: &Path) {
    if name == "framed_rebalance_halt_selling" {
        let page = expected["cold"]["bots"]["1"]["page"].as_str().unwrap();
        assert!(!page.contains("id=\"settings-rebalance-info\""));
        let twin: Value = serde_json::from_slice(&std::fs::read(root.join("framed_rebalance_halt/expected.json")).unwrap()).unwrap();
        drift_late("framed_rebalance_halt", payload, &twin);
    } else { drift_late(name, payload, expected); }
}

/// The rebalance rule on a held basket's page (the recorded framed_rebalance_*): cold, the note alone (D-REB-DRIFT-LATE)
/// and the rest of the rule as 2.x renders it; the end of the fill streams 2.x's readout to the page; warm, the rule and
/// the panel exactly as 2.x's warm page.
async fn rebalance_pages(name: &str, dir: &Path, sc: &Value, expected: &Value, now: At) {
    use deltabadger::web::{App,Config,session::{self,SessionData},figure::loading::{self,Source}};
    let env=common::web::env(common::web::SECRET);
    let app=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap(),common::web::TestClock::at(sc["at"].as_str().unwrap()))
        .unwrap().with_figure_source(Source::Script(sc["script"].clone())).unwrap();
    let user=sc["user_id"].as_i64().unwrap();
    let password:String=rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap().query_row("SELECT encrypted_password FROM users WHERE id=?1",[user],|r|r.get(0)).unwrap();
    let signed=SessionData { user:Some((user,password.chars().take(29).collect())),..SessionData::default() };
    let cookie=session::seal(&app.keys.session,&signed,now.utc());
    let mut browser=common::web::Browser { cookie:Some(cookie.clone()),page:None };
    let page_stream=format!("{}:bot_updates",base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD,"gid://deltabadger/Bots::DcaMultiAsset/1"));
    let mut cable=Cable::open(&app,&cookie,&[page_stream.clone()].into()).await;
    let held=app.figure_service.compute().acquire_owned().await.unwrap();
    let cold=browser.get(&app,"/bots/1").await;
    assert_eq!(cold.status,200,"{name} cold: {}",cold.body);
    let v2_cold=expected["cold"]["bots"]["1"]["page"].as_str().unwrap();
    let ((ours_info,ours_form),(v2_info,v2_form))=(rebalance_rule(&cold.body),rebalance_rule(v2_cold));
    assert_eq!(common::html::normalize(&ours_info),common::html::normalize(&note_only(&v2_info)),"{name} cold: D-REB-DRIFT-LATE, the note alone");
    assert_eq!(tokenless(&ours_form.replace(&ours_info,"")),tokenless(&v2_form.replace(&v2_info,"")),"{name} cold: the rule");
    drop(held);
    let wanted:BTreeSet<(String,String)>=[(page_stream.clone(),"settings-rebalance-info".to_string())].into();
    let got=cable.until(&wanted).await;
    let streamed=got.get(&(page_stream.clone(),"settings-rebalance-info".to_string())).unwrap_or_else(|| panic!("{name}: the drift readout never followed the cold page"));
    drift_late(name,streamed,expected);
    tokio::time::timeout(Duration::from_secs(10),async { loop {
        match loading::prepare(&app,user).await.unwrap() { loading::Snapshot::Ready(..)=>break, loading::Snapshot::Failed(why)=>panic!("{name}: fill failed: {why:?}"), _=>tokio::time::sleep(Duration::from_millis(20)).await }
    } }).await.unwrap();
    let warm=browser.get(&app,"/bots/1").await;
    assert_eq!(warm.status,200,"{name} warm: {}",warm.body);
    let v2_warm=expected["warm"]["bots"]["1"]["page"].as_str().unwrap();
    assert_eq!(tokenless(&rebalance_rule(&warm.body).1),tokenless(&rebalance_rule(v2_warm).1),"{name} warm: the rule and its readout");
    let panel=|body:&str| { let doc=scraper::Html::parse_document(body); tokenless(&doc.select(&scraper::Selector::parse("#metrics").unwrap()).next().expect("no panel").html()) };
    assert_eq!(panel(&warm.body),panel(v2_warm),"{name} warm: the panel");
    if name != "framed_rebalance_drift_over" { return; }
    // A green readout, then figures that raise (a transient price read) or fail: each replaces it with the note alone, and
    // recovered figures bring it back. What a page applies is the streamed replacement of its target.
    use deltabadger::figures::scripted::Scripted;
    let c=rusqlite::Connection::open_with_flags(dir.join("production.sqlite3"),rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    deltabadger::sync::balance_store::fallback(&c).unwrap();
    let streamed=|rendered:&Value|->String {
        let streams=deltabadger::web::figure::streams(&c,user,rendered).unwrap();
        let (_,payload)=streams.into_iter().find(|(stream,payload)|*stream==page_stream && target(payload)=="settings-rebalance-info").unwrap_or_else(|| panic!("{name}: no readout streamed"));
        payload
    };
    let fresh=|script:&Value| deltabadger::web::figure::account(&c,user,&Scripted::new(script,None),now,"en","token","").unwrap();
    let warm=streamed(&fresh(&sc["script"]));
    assert!(warm.contains("text-success"),"{name}: the readout is green: {warm}");
    let mut raising=sc["script"].clone();
    for (key,reply) in raising.as_object_mut().unwrap() { if key.contains("/snapshots") { *reply=json!({"network":"transient","message":"down"}); } }
    let raised=fresh(&raising);
    assert_eq!(raised["raised"],json!([1]),"{name}: the figures raised");
    let failed=loading::render(&c,user,&loading::Snapshot::Failed(None),"en","token","",&deltabadger::engine::FixedClock(now.utc())).unwrap().unwrap();
    for (what,rendered) in [("raised",&raised),("failed",&failed)] {
        let payload=streamed(rendered);
        assert!(payload.contains("settings-rebalance-info") && !payload.contains("off its target split"),"{name} {what}: the note alone replaces the readout: {payload}");
    }
    assert_eq!(streamed(&fresh(&sc["script"])),warm,"{name}: recovered figures stream the readout again");
}

/// §9 of the rebalance pages plan, on a copy of the install: a save that turns the rule on or moves its threshold redraws
/// the readout at once from kept figures, green exactly when the drift is over the new threshold, with no navigation and
/// no fill; on a cold cache it answers the note alone and the readout follows on the page stream (D-REB-DRIFT-LATE, after
/// a settings save). For a basket (framed_rebalance_drift_under) and for owner_account's index.
async fn rule_saves(name: &str, dir: &Path, sc: &Value, now: At) {
    use deltabadger::web::{App,Config,session::{self,SessionData},figure::loading::{self,Source}};
    let copy=tempfile::tempdir().unwrap();
    let file=copy.path().join("production.sqlite3");
    std::fs::copy(dir.join("production.sqlite3"),&file).unwrap();
    let user=sc["user_id"].as_i64().unwrap();
    let (id,class,key):(i64,String,&str)=if name=="owner_account" {
        let id=rusqlite::Connection::open(&file).unwrap().query_row("SELECT id FROM bots WHERE user_id=?1 AND type='Bots::DcaIndex'",[user],|r|r.get(0)).unwrap();
        // The account's other bots left out: the engine's guard refuses every write of an account with rows it does not read.
        rusqlite::Connection::open(&file).unwrap().execute_batch(&format!("DELETE FROM transactions WHERE bot_id<>{id}; DELETE FROM bot_index_assets WHERE bot_id<>{id}; \
            DELETE FROM bot_activity_logs WHERE bot_id<>{id}; DELETE FROM bots WHERE id<>{id};")).unwrap();
        (id,"DcaIndex".into(),"bots_dca_index")
    } else {
        // Stopped, so that its weights may be saved.
        rusqlite::Connection::open(&file).unwrap().execute("UPDATE bots SET status=2 WHERE id=1",[]).unwrap();
        (1,"DcaMultiAsset".into(),"bots_dca_multi_asset")
    };
    let env=common::web::env(common::web::SECRET);
    let open=||App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(&file).unwrap(),common::web::TestClock::at(sc["at"].as_str().unwrap()))
        .unwrap().with_figure_source(Source::Script(sc["script"].clone())).unwrap();
    let password:String=rusqlite::Connection::open(&file).unwrap().query_row("SELECT encrypted_password FROM users WHERE id=?1",[user],|r|r.get(0)).unwrap();
    let signed=SessionData { user:Some((user,password.chars().take(29).collect())),..SessionData::default() };
    let page_stream=format!("{}:bot_updates",base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD,format!("gid://deltabadger/Bots::{class}/{id}")));
    // The readout a save answers with: its class and its words.
    let readout=|body:&str|->Option<(bool,String)> {
        let doc=scraper::Html::parse_fragment(body);
        let div=doc.select(&scraper::Selector::parse("#settings-rebalance-info > div + div").unwrap()).next()?;
        Some((div.value().attr("class")==Some("text-success"),div.text().collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ")))
    };
    // Warm: the page read once its figures are ready.
    let app=open();
    let mut browser=common::web::Browser { cookie:Some(session::seal(&app.keys.session,&signed,now.utc())),page:None };
    tokio::time::timeout(Duration::from_secs(10),async { loop {
        match loading::prepare(&app,user).await.unwrap() { loading::Snapshot::Ready(..)=>break, _=>tokio::time::sleep(Duration::from_millis(20)).await }
    } }).await.unwrap();
    assert_eq!(browser.get(&app,&format!("/bots/{id}")).await.status,200);
    let off=save_rule(name,&mut browser,&app,id,key,"rebalance_enabled","0").await;
    assert!(!off.contains("settings-rebalance-info"),"{name}: the rule off reads no drift");
    let on=save_rule(name,&mut browser,&app,id,key,"rebalance_enabled","1").await;
    let (_,mut words)=readout(&on).unwrap_or_else(|| panic!("{name}: turning the rule on on a warm page shows no drift: {on}"));
    let high=save_rule(name,&mut browser,&app,id,key,"rebalance_threshold","100").await;
    assert_eq!(readout(&high),Some((false,words.clone())),"{name}: a threshold above the drift");
    let low=save_rule(name,&mut browser,&app,id,key,"rebalance_threshold","0.01").await;
    assert_eq!(readout(&low),Some((true,words.clone())),"{name}: a threshold under the drift");
    if name != "owner_account" {
        // The composition moved while the figures stay kept: a threshold saved before another fill reads no drift kept for
        // the old weights; it answers the note, and the readout of the new weights follows.
        let keys:Vec<String>=rusqlite::Connection::open(&file).unwrap().query_row("SELECT settings FROM bots WHERE id=?1",[id],|r|r.get::<_,String>(0))
            .map(|settings|serde_json::from_str::<Value>(&settings).unwrap()["allocations"].as_object().unwrap().keys().cloned().collect()).unwrap();
        let (first,second)=(format!("allocations][{}",keys[0]),format!("allocations][{}",keys[1]));
        save_fields(name,&mut browser,&app,id,key,&[(first.as_str(),"50"),(second.as_str(),"50")]).await;
        tokio::time::timeout(Duration::from_secs(30),async { while app.figure_service.panels_pending()>0 { tokio::time::sleep(Duration::from_millis(5)).await; } }).await.unwrap();
        let mut cable=Cable::open(&app,browser.cookie.as_deref().unwrap(),&[page_stream.clone()].into()).await;
        let moved=save_rule(name,&mut browser,&app,id,key,"rebalance_threshold","100").await;
        assert!(moved.contains("settings-rebalance-info") && readout(&moved).is_none(),"{name}: a drift kept for the old weights is shown: {moved}");
        let wanted:BTreeSet<(String,String)>=[(page_stream.clone(),"settings-rebalance-info".to_string())].into();
        let got=cable.until(&wanted).await;
        let (_,now_words)=readout(got.get(&(page_stream.clone(),"settings-rebalance-info".to_string())).expect("no readout followed")).expect("a readout");
        assert_ne!(now_words,words,"{name}: the readout that follows reads the new weights");
        words=now_words;
    }
    drop(app);
    // Cold: nothing kept; the answer is the note, and the readout follows with the new threshold.
    let app=open();
    let mut browser=common::web::Browser { cookie:Some(session::seal(&app.keys.session,&signed,now.utc())),page:None };
    let held=app.figure_service.compute().acquire_owned().await.unwrap();
    assert_eq!(browser.get(&app,&format!("/bots/{id}")).await.status,200);
    let mut cable=Cable::open(&app,browser.cookie.as_deref().unwrap(),&[page_stream.clone()].into()).await;
    let cold=save_rule(name,&mut browser,&app,id,key,"rebalance_threshold","100").await;
    assert!(cold.contains("settings-rebalance-info") && readout(&cold).is_none(),"{name}: D-REB-DRIFT-LATE after a save on a cold cache: the note alone: {cold}");
    drop(held);
    let wanted:BTreeSet<(String,String)>=[(page_stream.clone(),"settings-rebalance-info".to_string())].into();
    let got=cable.until(&wanted).await;
    let streamed=got.get(&(page_stream,"settings-rebalance-info".to_string())).unwrap_or_else(|| panic!("{name}: no readout followed the cold save"));
    assert_eq!(readout(streamed),Some((false,words)),"{name}: the readout that follows the cold save, under its new threshold");
}

/// One rule field saved as the page's form submits it (Turbo, the page's token), answered 200.
async fn save_rule(name: &str, browser: &mut common::web::Browser, app: &deltabadger::web::App, id: i64, key: &str, field: &str, value: &str) -> String {
    save_fields(name, browser, app, id, key, &[(field, value)]).await
}
async fn save_fields(name: &str, browser: &mut common::web::Browser, app: &deltabadger::web::App, id: i64, key: &str, fields: &[(&str, &str)]) -> String {
    let (field, value) = (fields[0].0, fields[0].1);
    let names: Vec<String> = fields.iter().map(|(field, _)| format!("{key}[{field}]")).collect();
    let mut form = vec![("_method", "patch")];
    form.extend(names.iter().zip(fields).map(|(name, (_, value))| (name.as_str(), *value)));
    let answer = browser.send(app, "POST", &format!("/bots/{id}"), Some(&form), common::web::Csrf::Header,
                              &[("accept", "text/vnd.turbo-stream.html, text/html, application/xhtml+xml")]).await;
    assert_eq!(answer.status, 200, "{name}: {field}={value}: {}", &answer.body[answer.body.len().saturating_sub(1500)..]);
    answer.body
}

/// Denomination#format at the edges of its sign, as 2.x wrote each (the recorded `boundaries`).
fn boundaries(dir: &Path) {
    let cases: Vec<(String, String, String, usize, String)> = serde_json::from_str(&std::fs::read_to_string(dir.join("expected.json")).unwrap()).unwrap();
    assert!(cases.len() > 100);
    let wrong: Vec<String> = cases.iter().filter_map(|(currency, rate, usd, digits, v2)| {
        let ours = deltabadger::web::figure::denominated(currency, rate, usd, *digits).unwrap();
        (&ours != v2).then(|| format!("{currency} {usd} at {digits}: 2.x {v2}, ours {ours}"))
    }).collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The account's figures in the currency it is shown in, as the server keeps and publishes them: filled through the
/// figures service, with every conversion fetched from the scripted provider by the fill (none by the page), against
/// what 2.x rendered and broadcast for the same install. 2.x converts the tiles and the headline; the bot pages'
/// panels stay in each bot's quote currency, so they are compared as they are.
async fn display_currency(name: &str, dir: &Path, sc: &Value, expected: &Value) {
    use deltabadger::web::{App, Config, figure::loading::{self, Snapshot, Source}};
    let env = common::web::env(common::web::SECRET);
    let at = sc["at"].as_str().unwrap();
    let app = App::new(Config::from_env(&env).unwrap(), &env, rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap(), common::web::TestClock::at(at)).unwrap()
        .with_figure_source(Source::Script(sc["script"].clone())).unwrap();
    let user = sc["user_id"].as_i64().unwrap();
    let (locale, prefix) = if name == "fx_de" { ("de", "/de") } else { ("en", "") };
    let filled = async || {
        let snapshot = tokio::time::timeout(Duration::from_secs(20), async { loop {
            match loading::prepare(&app, user).await.unwrap() { Snapshot::Ready(..) => break loading::prepare(&app, user).await.unwrap(), Snapshot::Failed(why) => panic!("{name}: the fill failed: {why:?}"), _ => tokio::time::sleep(Duration::from_millis(20)).await }
        }}).await.unwrap_or_else(|_| panic!("{name}: the figures never became ready"));
        let clock = app.clock.clone();
        app.db(move |c| loading::render(c, user, &snapshot, locale, "token", prefix, &*clock)).await.unwrap().unwrap_or_else(|| panic!("{name}: nothing kept for the account's own key"))
    };
    let mut actual = filled().await;
    // 2.x's headline counts archived bots; 3.0's is of the bots the list shows. The headline is compared with the archived
    // basket stopped, so the total still answers to 2.x's.
    let archived = app.db(|c| Ok(c.execute("UPDATE bots SET status=2 WHERE status=7", [])?)).await.unwrap();
    if archived > 0 { actual["account"] = filled().await["account"].take(); }
    // The panels 2.x renders in the user's locale only where a broadcast does; the fragments are in English.
    let parts: &[&str] = if name == "fx_de" { &["tile"] } else { &["tile", "metrics", "chart"] };
    let ours = actual["bots"].as_object().unwrap();
    assert!(!ours.is_empty(), "{name}: no bots");
    for (id, figures) in ours {
        for part in parts {
            let v2 = expected["bots"][id][*part].as_str().unwrap_or_else(|| panic!("{name}: 2.x has no {part} for bot {id}"));
            assert_eq!(common::html::normalize(&shell(figures[*part].as_str().unwrap())), common::html::normalize(&shell(v2)), "{name} bot {id} {part}");
        }
    }
    assert_eq!(common::html::normalize(actual["account"].as_str().unwrap()), common::html::normalize(expected["account"].as_str().unwrap()), "{name} account");
    let c = rusqlite::Connection::open_with_flags(dir.join("production.sqlite3"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    deltabadger::sync::balance_store::fallback(&c).unwrap();
    // The cable bytes of every tile and of the headline: what 2.x's broadcast_pnl_update and broadcast_global_pnl_update sent.
    for (stream, payload) in deltabadger::web::figure::streams(&c, user, &actual).unwrap() {
        let target = target(&payload);
        if !(target == "global-pnl" || target.starts_with("pnl_bots_")) { continue; }
        let wanted = expected["broadcasts"].as_array().unwrap().iter().find(|entry| entry[0] == stream && entry[1].as_str().is_some_and(|s| s.contains(&format!("target=\"{target}\""))))
            .unwrap_or_else(|| panic!("{name}: no 2.x broadcast to {stream} {target}"));
        assert_eq!(common::html::normalize(&payload), common::html::normalize(wanted[1].as_str().unwrap()), "{name} broadcast {stream} {target}");
    }
    let headline = actual["account"].as_str().unwrap();
    let tiles: String = ours.values().map(|bot| bot["tile"].as_str().unwrap()).collect();
    match name {
        "fx_chf" => assert!(headline.contains("<small>Fr.</small>") && headline.contains("data-pnl-spark-suffixed-value=\"true\""), "{name}: {headline}"),
        "fx_de" => assert!(headline.contains("data-pnl-spark-delimiter-value=\",\""), "{name}: {headline}"),
        // The USD, USDT and archived baskets have traded; the empty one has no amount.
        "fx_usdt_usd" => assert_eq!(tiles.matches("pnl-amount").count(), 3, "{name}: every traded bot carries its amount: {tiles}"),
        "fx_hidden_eur" => assert!(!tiles.contains("pnl-amount") && !headline.contains("pnl-amount") && !headline.contains("profit-value"), "{name}"),
        "fx_rates_down" => assert!(!actual.to_string().contains("Currency conversion unavailable"), "{name}: amounts are absent, never the page"),
        "fx_display_down" => assert!(headline.contains("data-pnl-spark-rate-value=\"1.0\"") && headline.contains("<small>$</small>"), "{name}: {headline}"),
        _ => {}
    }
}

/// The review's conflicting reports: SQLite accepts both, serde_json cannot decode the second's metadata.
/// Exercise both clocks through the core, pages, and the actual socket, using an isolated copy of the 2.x fixture.
async fn unreadable_split_report(dir: &Path, sc: &Value, expected: &Value, now: At, name: &str) {
    use deltabadger::{figures::{db, walk, FiguresError}, web::{App, Config, figure::loading::{self, Source}, session::{self, SessionData}}};
    let copy = tempfile::tempdir().unwrap();
    let database = copy.path().join("production.sqlite3");
    std::fs::copy(dir.join("production.sqlite3"), &database).unwrap();
    let c = rusqlite::Connection::open(&database).unwrap();
    deltabadger::sync::balance_store::fallback(&c).unwrap();
    let user = sc["user_id"].as_i64().unwrap();
    let bot = sc["bot_ids"][0].as_i64().unwrap();
    c.execute("UPDATE bots SET status=2", []).unwrap(); // stopped, with shares already held
    assert_eq!(c.execute("UPDATE account_transactions SET raw_data=?1 WHERE entry_type=15", [r#"{"corporate_action":"split","split_ratio":"2:1"}"#]).unwrap(), 1);
    let raw = format!(r#"{{"corporate_action":"split","split_ratio":"3:1","metadata":{}}}"#, "9".repeat(400));
    assert!(serde_json::from_str::<Value>(&raw).is_err());
    assert_eq!(c.query_row("SELECT json_valid(?1)", [&raw], |r| r.get::<_, i64>(0)).unwrap(), 1);
    c.execute("INSERT INTO account_transactions (user_id,exchange_id,entry_type,base_currency,base_amount,transacted_at,created_at,updated_at,raw_data) SELECT user_id,exchange_id,entry_type,base_currency,base_amount,transacted_at,created_at,updated_at,?1 FROM account_transactions WHERE entry_type=15", [&raw]).unwrap();
    assert_eq!(c.query_row("SELECT count(*) FROM account_transactions WHERE entry_type=15", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
    let subject = db::Subject::load(&c, bot).unwrap();
    let split_at: String = c.query_row("SELECT min(transacted_at) FROM account_transactions WHERE entry_type=15", [], |r| r.get(0)).unwrap();
    let expires = db_time(&split_at) + chrono::Duration::seconds(deltabadger::figures::splits::QUARANTINE_SECONDS);
    assert_eq!(now.utc() < expires, name == "split_fresh", "both sides of quarantine must be exercised");
    assert!(matches!(db::split_rows(&c, user, "1", &[subject.bot.exchange_id.unwrap()]), Err(FiguresError::Data(_))), "unreadable split report must fail the whole read");
    assert!(matches!(walk::metrics(&c, &subject, now), Err(FiguresError::Data(_))), "a partial split read must not produce a share count");
    let cache = Cache::default();
    let reader = Reader::new(&cache, now.utc().timestamp());
    assert!(matches!(deltabadger::web::figure::account(&c, user, &reader, now, "en", "", ""), Err(FiguresError::Data(_))));
    let password: String = c.query_row("SELECT encrypted_password FROM users WHERE id=?1", [user], |r| r.get(0)).unwrap();
    let env = common::web::env(common::web::SECRET);
    let app = App::new(Config::from_env(&env).unwrap(), &env, c, common::web::TestClock::at(sc["at"].as_str().unwrap())).unwrap()
        .with_figure_source(Source::Script(sc["script"].clone())).unwrap();
    let signed = SessionData { user: Some((user, password.chars().take(29).collect())), ..SessionData::default() };
    let cookie = session::seal(&app.keys.session, &signed, now.utc());
    let wanted: BTreeSet<(String, String)> = expected["broadcasts"].as_array().unwrap().iter()
        .map(|entry| (entry[0].as_str().unwrap().to_string(), target(entry[1].as_str().unwrap()))).collect();
    assert_eq!(wanted.len(), 4);
    let streams = wanted.iter().map(|(stream, _)| stream.clone()).collect();
    let mut cable = Cable::open(&app, &cookie, &streams).await;
    loading::publish(&app, user).await.unwrap();
    let unavailable = |html: &str| {
        no_widget(html, None);
        assert!(!html.contains("data-symbol="), "{name}: a partial share count escaped");
        assert!(!html.contains("data-bot--chart-series") && !html.contains("data-bot--chart-src"), "{name}: a partial chart escaped");
    };
    let mut got = BTreeSet::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !wanted.iter().all(|key| got.contains(key)) {
            let value = cable.next().await;
            let (Some(identifier), Some(html)) = (value["identifier"].as_str(), value["message"].as_str()) else { continue };
            unavailable(html); // every payload, including one a later replacement might hide
            got.insert((cable.streams[identifier].clone(), target(html)));
        }
    }).await.expect("unavailable publication must replace every target");
    assert_eq!(got, wanted, "{name}: unexpected publication target");
    // Check any additional publications too, not merely the last payload per target.
    app.hub.broadcast(&format!("user_{user}:bot_updates"), "split-checked");
    loop {
        let value = cable.next().await;
        if value["message"] == "split-checked" { break; }
        if let Some(html) = value["message"].as_str() { unavailable(html); }
    }
    let mut browser = common::web::Browser { cookie: Some(cookie), page: None };
    let page = browser.get(&app, &format!("/bots/{bot}")).await;
    assert_eq!(page.status, 200);
    let doc = scraper::Html::parse_document(&page.body);
    unavailable(&doc.select(&scraper::Selector::parse("#metrics").unwrap()).next().unwrap().html());
    let chart = browser.get(&app, &format!("/bots/{bot}/chart")).await;
    assert_eq!(chart.status, 200);
    unavailable(&chart.body);
}

/// A figure this build cannot state is no widget at all: no box, no dash in its place, its target id (or id prefix) kept for
/// the next publication (`target`, when given).
fn no_widget(html: &str, target: Option<&str>) {
    assert!(!html.contains("<span class=\"no-value\">—</span>"), "a dash in place of a widget: {html}");
    assert!(!html.contains("widget--chart") && !html.contains("pnl-percent"), "a widget published: {html}");
    if let Some(target) = target { assert!(html.contains(&format!("id=\"{target}")), "target {target} lost: {html}"); }
}

fn db_time(text: &str) -> chrono::DateTime<chrono::Utc> {
    At::from_sql(text).unwrap().utc()
}

/// 2.x over time (the recorded `chronology`), on the owner's account: warm, a reread with no write, an
/// order filled, a reread, the cut, and the provider failing at the next cut. At each step what this build shows (its
/// kept figures, or the ones its fill published) equals 2.x's figures computed fresh at the moment the shown figures
/// were computed (`t_c`, the chart's last label), never relabelled to the moment of the read (`t_r`). 2.x's own
/// cached read (`actual`) differs from fresh only inside W1 (`Bot::UpdateMetricsJob` refreshes the prices and keeps the
/// chart it cached until the cut) and agrees again at the cut.
#[tokio::test]
async fn chronology_matches_v2_fresh_bytes() {
    use deltabadger::web::{App, Config, figure::loading::{self, Source, Snapshot}};
    let scratch = tempfile::tempdir().unwrap();
    record(&scratch, "chronology");
    // The owner's account (a basket's buy fills) and a signal bot that only sells (a signal call fills).
    for scenario in ["owner_account", "signal_sell_only"] {
    let dir = scratch.path().join(scenario);
    let sc: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("scenario.json")).unwrap()).unwrap();
    let chronology: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("chronology.json")).unwrap()).unwrap();
    let work = tempfile::tempdir().unwrap();
    let file = work.path().join("production.sqlite3");
    std::fs::copy(dir.join("initial.sqlite3"), &file).unwrap();
    let user = sc["user_id"].as_i64().unwrap();
    let env = common::web::env(common::web::SECRET);
    let steps = chronology["steps"].as_array().unwrap();
    let clock = common::web::TestClock::at(steps[0]["t_r"].as_str().unwrap());
    let open = |script: &Value| App::new(Config::from_env(&env).unwrap(), &env, rusqlite::Connection::open(&file).unwrap(), clock.clone()).unwrap().with_figure_source(Source::Script(script.clone())).unwrap();
    let mut app = open(&sc["script"]);
    let w1: Vec<&str> = chronology["w1"].as_array().unwrap().iter().map(|n| n.as_str().unwrap()).collect();
    // The scenario's bots: the one started later has no figures in 2.x's read, and is left out of the comparison.
    let ids: Vec<String> = sc["bot_ids"].as_array().unwrap().iter().map(|id| id.to_string()).collect();
    // `ours`: this build's figures, whose sell-only tile is asserted exactly; 2.x's states 0.00% there (D-SELL-ONLY-TILE).
    let parts = |figures: &Value, ours: bool| -> BTreeMap<String, Vec<String>> {
        let mut out = BTreeMap::new();
        for (id, bot) in figures["bots"].as_object().unwrap().iter().filter(|(id, _)| ids.contains(id)) {
            for part in ["tile", "metrics", "chart"] {
                let html = bot[part].as_str().unwrap();
                // D4: a sell-only pair's grid is this build's own; its holdings are compared.
                // D-SELL-ONLY-CHART: and its chart's series are this build's own.
                out.insert(format!("{id} {part}"), match part {
                    "metrics" if SELL_ONLY_PAIRS.contains(&scenario) => sell_only_table(html, !ours),
                    "chart" if SELL_ONLY_PAIRS.contains(&scenario) => common::html::normalize(&sell_only_chart(&shell(html))),
                    "tile" if SELL_ONLY_PAIRS.contains(&scenario) => {
                        if ours { assert_eq!(html, sell_only_tile(id), "{scenario}: bot {id} tile"); }
                        vec!["D-SELL-ONLY-TILE".into()]
                    }
                    _ => common::html::normalize(&shell(html)),
                });
            }
        }
        out.insert("account".into(), common::html::normalize(figures["account"].as_str().unwrap()));
        out
    };
    for step in steps {
        let name = step["name"].as_str().unwrap();
        // The provider's answers change from this step on: a process with the new market, and nothing kept from the old one.
        if let Some(script) = step.get("script") { app = open(script); }
        clock.set(common::web::at(step["t_r"].as_str().unwrap()));
        let writer = rusqlite::Connection::open(&file).unwrap();
        for write in step["writes"].as_array().into_iter().flatten() {
            let (table, row) = (write[0].as_str().unwrap(), write[1].as_object().unwrap());
            let columns: Vec<&String> = row.keys().collect();
            let sql = format!("INSERT INTO {table}({}) VALUES ({})", columns.iter().map(|c| c.as_str()).collect::<Vec<_>>().join(","), vec!["?"; columns.len()].join(","));
            let values: Vec<rusqlite::types::Value> = row.values().map(|v| match v {
                Value::Null => rusqlite::types::Value::Null,
                Value::Number(n) if n.is_i64() => rusqlite::types::Value::Integer(n.as_i64().unwrap()),
                Value::Number(n) => rusqlite::types::Value::Real(n.as_f64().unwrap()),
                Value::String(s) => rusqlite::types::Value::Text(s.clone()),
                other => rusqlite::types::Value::Text(other.to_string()),
            }).collect();
            writer.execute(&sql, rusqlite::params_from_iter(values)).unwrap();
        }
        drop(writer);
        let reread = name.starts_with("reread");
        let mut snapshot = loading::prepare(&app, user).await.unwrap();
        if reread { assert!(matches!(snapshot, Snapshot::Ready(..)), "{name}: a reread with no write is served what was kept, with no fill"); }
        // Another bot's start: what was kept is shown while the account refills, as 2.x reads each bot's own cache.
        let stale = name == "started";
        if stale { assert!(matches!(snapshot, Snapshot::Stale(..)), "{name}: the kept figures are shown while the refill runs"); }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while matches!(snapshot, Snapshot::Cold) || (!stale && matches!(snapshot, Snapshot::Stale(..))) {
            assert!(std::time::Instant::now() < deadline, "{name}: the fill never ended");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            snapshot = loading::prepare(&app, user).await.unwrap();
        }
        let t_c = common::web::at(step["t_c"].as_str().unwrap());
        if let Snapshot::Ready(_, at, ..) | Snapshot::Stale(_, at, ..) = &snapshot { assert_eq!(at.utc(), t_c, "{name}: the figures shown were computed at t_c, whenever they are read"); }
        let shown = snapshot.clone();
        let read_at = deltabadger::engine::FixedClock(common::web::at(step["t_r"].as_str().unwrap()));
        let rendered = app.db(move |c| loading::render(c, user, &shown, "en", "", "", &read_at)).await.unwrap().expect("figures");
        let (ours, fresh, actual) = (parts(&rendered, true), parts(&step["fresh"], false), parts(&step["actual"], false));
        if matches!(snapshot, Snapshot::Failed(_)) {
            // Nothing was kept: the market refused this fill. What was kept before it is never shown past its cut; the
            // page shows no figures at all, only their targets (2.x shows its stale figures there, a difference older than kept
            // figures, held by the grid's refused-price case).
            assert_eq!(name, "provider_failure", "{name}: the fill failed");
            for (key, html) in rendered["bots"].as_object().unwrap().iter().flat_map(|(id, parts)| parts.as_object().unwrap().iter().map(move |(part, html)| (format!("{id} {part}"), html))) {
                no_widget(html.as_str().unwrap(), Some(if key.ends_with(" chart") { "chart" } else if key.ends_with(" metrics") { "metrics" } else { "pnl_bots_" }));
            }
            no_widget(rendered["account"].as_str().unwrap(), Some("global-pnl"));
        } else if name == "provider_failure" {
            // The market's prices fail; its candles answer. The failure stays with each bot (its prices stale), and the
            // fill is kept. 2.x shows its stale figures here. This build withholds every price-dependent value while a
            // bot's prices are stale (`figure::missing`), a difference older than kept figures: no chart is drawn, and
            // each bot with orders says its prices could not be read.
            assert_eq!(ours.keys().collect::<Vec<_>>(), fresh.keys().collect::<Vec<_>>(), "{name}");
            for (key, html) in rendered["bots"].as_object().unwrap().iter().flat_map(|(id, parts)| ["tile", "metrics", "chart"].map(|part| (format!("{id} {part}"), parts[part].as_str().unwrap().to_string()))) {
                if key.ends_with(" chart") { assert!(html.contains("hidden=\"hidden\"") && !html.contains("widget--chart"), "{name}: {key}: {html}"); }
                let unpriced = rendered["bots"][key.split(' ').next().unwrap()]["missing"].as_array().is_some_and(|missing| !missing.is_empty());
                if key.ends_with(" metrics") && unpriced { assert!(html.contains("<div class=\"widget notice\" role=\"status\">\n    <p class=\"notice__line\">Prices could not be read from the exchange."), "{name}: {key}: {html}"); }
            }
        } else {
            for (key, want) in &fresh { assert_eq!(ours.get(key), Some(want), "{name}: {key}: this build against 2.x computed fresh at t_c"); }
            assert_eq!(ours.len(), fresh.len(), "{name}");
        }
        let differing: Vec<&String> = fresh.keys().filter(|key| actual[*key] != fresh[*key]).collect();
        if w1.contains(&name) { assert!(!differing.is_empty() && differing.iter().all(|key| key.ends_with(" chart") || *key == "account"), "{name}: W1 is the chart 2.x kept: {differing:?}"); }
        else { assert!(differing.is_empty(), "{name}: 2.x's cached read and its fresh computation differ outside W1: {differing:?}"); }
    }
    }
}

/// A page whose figures are not kept (here: ready figures kept in the account's own locale, the page read in another)
/// shows 2.x's loading state at every figure target, exactly as 2.x's cold page shows it, and computes nothing.
#[tokio::test]
async fn cold_pages_match_v2_loading_state() {
    use deltabadger::web::{App, Config, session::{self, SessionData}, figure::loading::{self, Source}};
    let scratch = tempfile::tempdir().unwrap();
    record(&scratch, "figures");
    let element = |body: &str, css: &str| -> Option<Vec<String>> {
        let doc = scraper::Html::parse_document(body);
        doc.select(&scraper::Selector::parse(css).unwrap()).next().map(|e| common::html::normalize(&e.html()))
    };
    for name in ["basket_buys", "hidden", "owner_account"] {
        let dir = scratch.path().join(name);
        let sc: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("scenario.json")).unwrap()).unwrap();
        let expected: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("expected.json")).unwrap()).unwrap();
        let user = sc["user_id"].as_i64().unwrap();
        let work = tempfile::tempdir().unwrap();
        let file = work.path().join("production.sqlite3");
        std::fs::copy(dir.join("production.sqlite3"), &file).unwrap();
        // The account reads its pages in French: what a fill keeps is French.
        rusqlite::Connection::open(&file).unwrap().execute("UPDATE users SET locale='fr' WHERE id=?1", [user]).unwrap();
        let env = common::web::env(common::web::SECRET);
        let app = App::new(Config::from_env(&env).unwrap(), &env, rusqlite::Connection::open(&file).unwrap(), common::web::TestClock::at(sc["at"].as_str().unwrap())).unwrap()
            .with_figure_source(Source::Script(sc["script"].clone())).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !matches!(loading::prepare(&app, user).await.unwrap(), loading::Snapshot::Ready(..)) { tokio::time::sleep(std::time::Duration::from_millis(20)).await; }
        }).await.unwrap();
        let password: String = rusqlite::Connection::open(&file).unwrap().query_row("SELECT encrypted_password FROM users WHERE id=?1", [user], |r| r.get(0)).unwrap();
        let signed = SessionData { user: Some((user, password.chars().take(29).collect())), ..SessionData::default() };
        let mut browser = common::web::Browser { cookie: Some(session::seal(&app.keys.session, &signed, common::web::at(sc["at"].as_str().unwrap()))), page: None };
        for id in sc["bot_ids"].as_array().unwrap().iter().map(|id| id.to_string()) {
            let page = browser.get(&app, &format!("/en/bots/{id}")).await;
            assert_eq!(page.status, 200, "{name}: {}", page.body);
            let v2 = expected["cold"]["bots"][&id]["page"].as_str().unwrap();
            for css in ["#metrics", "turbo-frame#bot_chart"] {
                assert_eq!(element(&page.body, css).map(|lines| lines.into_iter().map(|l| l.replace("/en/bots", "/bots")).collect::<Vec<_>>()), element(v2, css), "{name} bot {id}: {css}");
            }
        }
        if let Some(v2) = expected["cold"]["dashboard"].as_str() {
            let page = browser.get(&app, "/en/bots").await;
            assert_eq!(page.status, 200, "{name}");
            assert_eq!(element(&page.body, "#global-pnl"), element(v2, "#global-pnl"), "{name}: the headline");
            for id in sc["bot_ids"].as_array().unwrap() {
                for kind in ["dca_multi_asset", "dca_index"] {
                    let css = format!("#pnl_bots_{kind}_{id}");
                    assert_eq!(element(&page.body, &css), element(v2, &css), "{name}: {css}");
                }
            }
        }
    }
}

/// AUDIT #6: the halt control is reachable cold and warm, with the rule on/off and while selling.
/// No cable listener is needed to compare the actual HTTP pages and the figure cache's panels.
#[tokio::test]
async fn rebalance_halted_pages_match_v2_cold_and_warm() {
    use deltabadger::web::{App,Config,session::{self,SessionData},figure::loading::{self,Source}};
    let scratch=tempfile::tempdir().unwrap();
    record(&scratch,"figures");
    let mut count=0;
    for name in ["framed_rebalance_halt","framed_rebalance_halt_off","framed_rebalance_halt_selling"] {
        let dir=scratch.path().join(name);
        let sc:Value=serde_json::from_slice(&std::fs::read(dir.join("scenario.json")).unwrap()).unwrap();
        let expected:Value=serde_json::from_slice(&std::fs::read(dir.join("expected.json")).unwrap()).unwrap();
        let env=common::web::env(common::web::SECRET);
        let c=rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
        deltabadger::sync::balance_store::fallback(&c).unwrap();
        let user=sc["user_id"].as_i64().unwrap();
        let password:String=c.query_row("SELECT encrypted_password FROM users WHERE id=?1",[user],|r|r.get(0)).unwrap();
        let now:chrono::DateTime<chrono::Utc>=sc["at"].as_str().unwrap().parse().unwrap();
        let app=App::new(Config::from_env(&env).unwrap(),&env,rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap(),common::web::TestClock::starting(now)).unwrap()
            .with_figure_source(Source::Script(sc["script"].clone())).unwrap();
        let signed=SessionData{user:Some((user,password.chars().take(29).collect())),..SessionData::default()};
        let mut browser=common::web::Browser{cookie:Some(session::seal(&app.keys.session,&signed,now)),page:None};
        let held=app.figure_service.compute().acquire_owned().await.unwrap();
        {
            let when="cold";
            let response=browser.get(&app,"/bots/1").await;
            assert_eq!(response.status,200,"{name} {when}: {}",response.body);
            assert!(response.body.contains("/rebalance_resolutions"),"{name} {when}: Resume must be reachable");
            let got=common::html::without_rebalance_attestation(&response.body,&c);
            let panel=|body:&str| {
                let doc=scraper::Html::parse_document(body);
                tokenless(&doc.select(&scraper::Selector::parse("#metrics").unwrap()).next().expect("metrics panel").html())
            };
            assert_eq!(panel(&got),panel(expected[when]["bots"]["1"]["page"].as_str().unwrap()),"{name} {when}: complete panel");
            count+=1;
        }
        drop(held);
        loading::publish(&app,user).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10),async {loop {
            match loading::prepare(&app,user).await.unwrap() {loading::Snapshot::Ready(..)=>break,loading::Snapshot::Failed(why)=>panic!("{name}: {why:?}"),_=>tokio::task::yield_now().await}
        }}).await.unwrap();
        let response=browser.get(&app,"/bots/1").await;
        assert_eq!(response.status,200,"{name} warm: {}",response.body);
        let got=common::html::without_rebalance_attestation(&response.body,&c);
        let panel=|body:&str| {let doc=scraper::Html::parse_document(body);tokenless(&doc.select(&scraper::Selector::parse("#metrics").unwrap()).next().expect("metrics").html())};
        assert_eq!(panel(&got),panel(expected["warm"]["bots"]["1"]["page"].as_str().unwrap()),"{name} warm: complete panel");
        let market = deltabadger::figures::scripted::Scripted::new(&sc["script"], None);
        let rendered = deltabadger::web::figure::account(&c,user,&market,At::from_utc(now).unwrap(),"en","token","").unwrap();
        let mut notes = 0;
        for (_, payload) in deltabadger::web::figure::streams(&c,user,&rendered).unwrap() {
            if target(&payload) == "settings-rebalance-info" {
                rebalance_broadcast(name,&payload,&expected,scratch.path());
                notes += 1;
            }
        }
        assert_eq!(notes, usize::from(name != "framed_rebalance_halt_off"), "{name}: only an enabled rule streams a note");
        count+=1;
    }
    assert_eq!(count,2+2+2,"three halted states, cold and warm");
}
