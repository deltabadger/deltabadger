//! The same raw HTTP messages and fixed tokens on 2.x-created SQLite databases.
mod common;
use common::web::{self, TestClock};
use axum::{body::{Body, to_bytes}, http::Request};
use serde_json::{json, Value};
use std::path::Path;
use tower::ServiceExt;
use base64::Engine;
const EXPECTED_READS: &[&str] = &["get_exchange_balances","list_open_orders","get_bot_details","get_portfolio_summary"];
const ALL_READS: &[&str] = &["get_exchange_balances","list_open_orders","get_bot_details","get_portfolio_summary"];
const AT: &str = "2026-09-10T12:00:30.123456Z";
/// D-OPEN-ORDERS-UNREAD-NAMED's line for Kraken, after the last bot order the scenario lists there.
const UNREAD_KRAKEN_AFTER_LIMITED: &str = "| Kraken | ext: Limited-1\n! Kraken: not read live on this build — only your bots' orders there are listed";
const HEADERS: [&str; 12] = ["content-type", "www-authenticate", "mcp-session-id", "mcp-protocol-version", "allow", "cache-control", "x-frame-options", "x-xss-protection", "x-content-type-options", "x-permitted-cross-domain-policies", "referrer-policy", "content-security-policy-report-only"];
fn read(p: impl AsRef<Path>) -> Value { serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap() }
fn copy_install(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for f in ["production.sqlite3", "production_queue.sqlite3", "market.json"] { std::fs::copy(from.join(f), to.join(f)).unwrap(); }
}
async fn play(dir: &Path, steps: &[Value], mut session: Option<String>) -> Value {
    let app = web::app(dir, web::SECRET, TestClock::at(AT));
    let script = if dir.join("market.json").is_file() {read(dir.join("market.json"))} else {json!({})};
    let app=app.with_figure_source(deltabadger::web::figure::loading::Source::Script(script)).unwrap();
    let router = deltabadger::web::router(app);
    let mut responses = vec![];
    for step in steps {
        if let Some(sql) = step["sql"].as_array() {
            let c = rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
            for s in sql { c.execute_batch(s.as_str().unwrap()).unwrap(); }
        }
        // Capture every bot column after scenario setup, immediately before this read.
        let before_bots = snapshot(dir)["bots"].clone();
        let mut req = Request::builder().method(step["method"].as_str().unwrap()).uri(step["path"].as_str().unwrap()).header("host", "localhost:3000");
        for (k, v) in step["headers"].as_object().unwrap() {
            let val = v.as_str().and_then(|v| if v == "$session" { session.as_deref() } else { Some(v) });
            if let Some(v) = val { req = req.header(k, v); }
        }
        let r = router.clone().oneshot(req.body(Body::from(step["body"].as_str().unwrap().to_owned())).unwrap()).await.unwrap();
        let hs: serde_json::Map<String, Value> = HEADERS.iter().filter_map(|h| r.headers().get(*h).map(|v| (h.to_string(), json!(v.to_str().unwrap())))).collect();
        if let Some(id) = hs.get("mcp-session-id").and_then(Value::as_str) {
            assert_eq!(id.len(), 32); assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
            session = Some(id.to_string());
        }
        let status = r.status().as_u16();
        let body = String::from_utf8(to_bytes(r.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
        assert_eq!(snapshot(dir)["bots"], before_bots, "MCP reads must leave every bot row byte-identical");
        responses.push(json!({"status":status,"headers":hs,"body":body}));
    }
    json!({"responses":responses,"session":session,"rows":snapshot(dir)})
}
fn snapshot(dir:&Path)->Value {
    let c=rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
    let mut tables=serde_json::Map::new();
    for table in ["action_mcp_sessions","action_mcp_session_messages","action_mcp_session_subscriptions","oauth_access_tokens","connected_clients","bots","transactions","api_keys"] {
        let mut q=c.prepare(&format!("SELECT * FROM {table} ORDER BY id")).unwrap();
        let names:Vec<String>=q.column_names().iter().map(|s|s.to_string()).collect();
        let rows=q.query_map([],|r|{
            let mut row=serde_json::Map::new();
            for (i,n) in names.iter().enumerate(){let value=match r.get_ref(i)? {rusqlite::types::ValueRef::Null=>Value::Null,rusqlite::types::ValueRef::Integer(n)=>json!(n),rusqlite::types::ValueRef::Real(n)=>json!({"float_bits":format!("{:016x}",n.to_bits())}),rusqlite::types::ValueRef::Text(v)=>json!(std::str::from_utf8(v).unwrap()),_=>panic!("unexpected blob")};row.insert(n.clone(),value);}
            Ok(Value::Object(row))
        }).unwrap().collect::<Result<Vec<_>,_>>().unwrap();
        tables.insert(table.to_string(),json!(rows));
    }
    Value::Object(tables)
}
fn comparable(mut transcript: Value) -> Value {
    if let Some(id) = transcript["session"].as_str().map(str::to_string) {
        assert_eq!(id.len(),32); assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
        for table in transcript["rows"].as_object_mut().unwrap().values_mut() {
            for row in table.as_array_mut().unwrap(){for (key,value) in row.as_object_mut().unwrap(){if ["id","session_id"].contains(&key.as_str()) && value==&json!(id){*value=json!("<session>");}}}
        }
        for response in transcript["responses"].as_array_mut().unwrap() {
            if response["headers"].get("mcp-session-id").is_some() { response["headers"]["mcp-session-id"] = json!("<session>"); }
        }
    }
    for response in transcript["responses"].as_array_mut().unwrap(){
        if let Some(policy)=response["headers"]["content-security-policy-report-only"].as_str(){
            let normalized=policy.split(' ').map(|part| if let Some(nonce)=part.strip_prefix("'nonce-"){
                let nonce=nonce.strip_suffix("';").expect("CSP nonce terminates its directive");
                assert_eq!(base64::engine::general_purpose::STANDARD.decode(nonce).unwrap().len(),16);
                "'nonce-<nonce>';"
            }else{part}).collect::<Vec<_>>().join(" ");
            response["headers"]["content-security-policy-report-only"]=json!(normalized);
        }
    }
    transcript.as_object_mut().unwrap().shift_remove("session");
    transcript
}
#[tokio::test(flavor="current_thread")]
async fn four_reads_match_v2() {
    for name in ALL_READS {assert_eq!(deltabadger::web::mcp::tools::NAMES.contains(name),EXPECTED_READS.contains(name),"registry stage: {name}");}
    let root=tempfile::tempdir().unwrap();
    // The grid is 2.x's own (frozen); 2.x plays it in `record` on its own copy, keeping only its answers (expected.json).
    let grid=common::frozen("mcp-reads-grid",common::has_subdirs);
    common::copy_tree(&grid,root.path());
    let mut actual=vec![];
    for e in std::fs::read_dir(root.path()).unwrap() {
        let dir=e.unwrap().path(); if !dir.join("steps.json").is_file(){continue;}
        let copy=tempfile::tempdir().unwrap(); copy_install(&dir,copy.path());
        let steps=read(dir.join("steps.json"));
        if dir.file_name().unwrap()=="m3_owner" { bounds_transport(&dir,&steps).await; }
        let got=play(copy.path(),steps.as_array().unwrap(),None).await;
        if EXPECTED_READS.contains(&"get_bot_details") && ["m3_r3_basket_legacy_buy","m3_r3_index_legacy_buy","m3_r3_basket_partial_sell","m3_r3_index_partial_sell"].iter().any(|n|dir.file_name().unwrap()==*n) {
            use deltabadger::{figures::{at::At,db::Subject,walk,page_market::{Cache,Reader}},web::figure};
            let c=rusqlite::Connection::open(copy.path().join("production.sqlite3")).unwrap();
            let now=At::from_utc(chrono::DateTime::parse_from_rfc3339(AT).unwrap().to_utc()).unwrap();
            let s=Subject::load(&c,1).unwrap();
            assert!(format!("{:?}",walk::metrics(&c,&s,now)).contains("executed fill value unavailable"));
            let cache=Cache::default();let market=Reader::new(&cache,now.utc().timestamp());
            let page=figure::account(&c,1,&market,now,"en","","");
            assert!(format!("{page:?}").contains("executed fill value unavailable"),"pages cannot publish the skipped-fill figure");
            // A fill that fails keeps why with the failure (page_figures_grid's row_readings): the page reads no order.
            let rendered=figure::loading::render(&c,1,&figure::loading::Snapshot::Failed(Some("executed fill value unavailable")),"en","","",&deltabadger::engine::FixedClock(chrono::Utc::now())).unwrap().unwrap();
            // The reason is the queue's; the page shows no figure, no dash and no message, only the targets.
            assert_eq!(rendered,serde_json::json!({"bots":{"1":{"tile":format!("<div id=\"pnl_bots_{}_1\"></div>",if dir.file_name().unwrap().to_str().unwrap().contains("index"){"dca_index"}else{"dca_multi_asset"}),"metrics":"<div id=\"metrics\"></div>","chart":"<div id=\"chart\" hidden=\"hidden\">\n</div>\n"}},"account":"<div id=\"global-pnl\"></div>","scopes":common::absent_scopes()}));
        }
        actual.push((dir,steps,got));
    }
    assert_eq!(actual.len(),104,"all recorded M3 scenarios (3.0 A20c: m3_unread_venue)");
    let recorded=common::frozen("mcp-reads",common::has_subdirs);
    common::copy_tree(&recorded,root.path());
    if let Ok(root)=std::env::var("M3_RECORDINGS"){
        for (dir,_,got) in &actual {
            let destination=std::path::Path::new(&root).join(dir.file_name().unwrap());
            std::fs::create_dir_all(&destination).unwrap();
            std::fs::write(destination.join("rust.json"),serde_json::to_string_pretty(got).unwrap()).unwrap();
            for file in ["expected.json","steps.json"]{std::fs::copy(dir.join(file),destination.join(file)).unwrap();}
        }
    }
    let mut failed=vec![];
    for (dir,steps,got) in actual {
        let name=dir.file_name().unwrap().to_str().unwrap();
        let mut want=read(dir.join("expected.json"));
        if ["m3_priced_fill_control","m3_basket_priced_fill","m3_index_priced_fill"].contains(&name) {
            let texts=want["responses"].as_array().unwrap().iter().map(|r|r["body"].as_str().unwrap()).collect::<Vec<_>>().join(" ");
            assert!(texts.contains("Global P/L: +15.0%") && texts.contains("+$30.0"),"$200 + $30 = $230 priced control");
        }
        if name.ends_with("_liquidated_other") {
            assert!(want["responses"].to_string().contains("Global P/L: +10.0%"));
        }
        let oracle_texts=want["responses"].as_array().unwrap().iter().skip(2).map(|r|{
            let body:Value=serde_json::from_str(r["body"].as_str().unwrap()).unwrap();
            body["result"]["content"][0]["text"].as_str().unwrap_or("").to_string()
        }).collect::<Vec<_>>();
        if name.starts_with("m3_start_") && name!="m3_start_combined" {
            let inactive=name.starts_with("m3_start_index_");
            assert_eq!(oracle_texts[0].contains("Started:"),inactive,"{name}: pending condition");
            assert!(oracle_texts[1].contains(if inactive{"Started: 2026-03-02 15:30 CET"}else{"Started: 2026-09-09 16:00 CEST"}),"{name}: later condition");
            assert!(oracle_texts[2].contains("Started: 2026-03-02 15:30 CET"),"{name}: older condition");
        }
        if ["m3_pair_locked","m3_signal_locked"].contains(&name){assert!(oracle_texts[0].contains("Locked out of buying (wash sale): AAA 10d"));}
        // D-PAIR-FILL-VALUE: pairs and compositions both count a partial execution with a known price.
        if name.ends_with("_known_price") && EXPECTED_READS.len()==4 {
            let texts=got["responses"].to_string();
            assert!(texts.contains("Global P/L: +15.0%") && texts.contains("+$30.0"),"{name}: normalized $230/+15% required");
        }
        if name=="m3_order_identity" {
            let text=got["responses"].to_string();
            assert!(text.contains("known-tombstone") && text.contains("AAA/USD"));
            assert!(!text.contains("wrong-class") && !text.contains("ext: unknown"));
        }
        let replacements=match name {
            // R9 requires the engine's UTC interpretation for stored SQL timestamps.
            // Preserve actual 2.x bytes, changing this one read-only presentation in the comparison copy.
            "m3_start_combined"=>vec![("Started: 2026-09-09 14:00 CEST","Started: 2026-09-09 16:00 CEST")],
            "m3_other_venue_figures"=>vec![("Portfolio Summary\n================\nTotal bots: 3 (3 active, 0 stopped, 0 not started)\n\nGlobal P/L: +1.14%\nProfit (USD): +$9.64\n\n--- Per-Bot Summary ---\n- Basket (ID 1) (AAA+BBB/USD) | scheduled | P/L: +0.08% | Invested: 200.0 USD\n- Limited (ID 2) (AAA/USD) | scheduled | P/L: +3.64% | Invested: 346.99 USD\n- ND100 (ID 3) (N/A) | scheduled | P/L: -1.05% | Invested: 300.0 USD","this build reads Alpaca only")],
            // B-1: the balances 501 names the venues whose balances this build reads (2.x reads every venue; no 501).
            // D-OPEN-ORDERS-UNREAD-NAMED: 2.x drops an exchange whose open orders it cannot list;
            // this build names it on its own line after the orders (and in `unavailable`). Only those lines change.
            "m3_other_venue"=>vec![("Failed to fetch balances from Kraken: EAPI:Invalid key","this build reads balances from Alpaca and Interactive Brokers only"),("| Kraken | ext: Limited-1",UNREAD_KRAKEN_AFTER_LIMITED)],
            "m3_other_venue_missing_key"=>vec![("| Kraken | ext: Limited-1",UNREAD_KRAKEN_AFTER_LIMITED)],
            "m3_unread_venue"=>vec![("| Alpaca | ext: external-limit","| Alpaca | ext: external-limit\n! Kraken: not read live on this build — only your bots' orders there are listed"),
                                    ("No open orders found.","No open orders found on the exchanges that answered.\n! Kraken: not read live on this build — only your bots' orders there are listed")],
            "m3_unpriced"=>vec![("Global P/L: -13.83%\nProfit (USD): $-117.15","Global P/L: Not available (needs market data)")],
            "m3_stored_zero_price"=>vec![("AAA/USD @ 0.0 (Market order)","AAA/USD  (Market order)")], // list_transactions drops a zero price in 2.x too.
            "m3_market_no_price"=>vec![("AAA/USD @ 0 (Market order)","AAA/USD  (Market order)")],
            "m3_limit_no_price"=>vec![("AAA/USD @ 0 (Limit order)","AAA/USD  (Limit order)")],
                        "m3_r3_basket_legacy_buy"=>vec![("Holdings (sellable with liquidate_exited_asset): AAA\n",""),("--- Performance ---\nTotal invested: 200.0 USD\nCurrent value: 200.0 USD\nP/L: +0.0%\nAverage buy price: 100.0 USD\nTotal acquired: 2.0 AAA","Metrics unavailable: executed fill value unavailable"),("Global P/L: +20.0%\nProfit (USD): +$40.0","Global P/L: Not available (executed fill value unavailable)"),("- Basket (ID 1) (AAA/USD) | scheduled | P/L: +0.0% | Invested: 200.0 USD","- Basket (ID 1) (AAA/USD) | scheduled | Metrics unavailable: executed fill value unavailable")],
            "m3_r3_index_legacy_buy"=>vec![("Holdings (sellable with liquidate_exited_asset): AAA\n",""),("--- Performance ---\nTotal invested: 200.0 USD\nCurrent value: 200.0 USD\nP/L: +0.0%","Metrics unavailable: executed fill value unavailable"),("Global P/L: +20.0%\nProfit (USD): +$40.0","Global P/L: Not available (executed fill value unavailable)"),("- Basket (ID 1) (N/A) | scheduled | P/L: +0.0% | Invested: 200.0 USD","- Basket (ID 1) (N/A) | scheduled | Metrics unavailable: executed fill value unavailable")],
            "m3_r3_basket_partial_sell"=>vec![("Holdings (sellable with liquidate_exited_asset): AAA\n",""),("--- Performance ---\nTotal invested: 200.0 USD\nCurrent value: 200.0 USD\nP/L: +0.0%\nAverage buy price: 100.0 USD\nTotal acquired: 1.0 AAA","Metrics unavailable: executed fill value unavailable"),("Global P/L: +10.0%\nProfit (USD): +$20.0","Global P/L: Not available (executed fill value unavailable)"),("- Basket (ID 1) (AAA/USD) | scheduled | P/L: +0.0% | Invested: 200.0 USD","- Basket (ID 1) (AAA/USD) | scheduled | Metrics unavailable: executed fill value unavailable")],
            "m3_r3_index_partial_sell"=>vec![("Holdings (sellable with liquidate_exited_asset): AAA\n",""),("--- Performance ---\nTotal invested: 200.0 USD\nCurrent value: 200.0 USD\nP/L: +0.0%","Metrics unavailable: executed fill value unavailable"),("Global P/L: +10.0%\nProfit (USD): +$20.0","Global P/L: Not available (executed fill value unavailable)"),("- Basket (ID 1) (N/A) | scheduled | P/L: +0.0% | Invested: 200.0 USD","- Basket (ID 1) (N/A) | scheduled | Metrics unavailable: executed fill value unavailable")],
            "m3_null_fill_price"|"m3_basket_null_fill"|"m3_r4_single_known_price"|"m3_r4_signal_known_price"|"m3_pf1_open_partial"|"m3_pf1_zero_quote"=>vec![("Current value: 200.0 USD\nP/L: +0.0%","Current value: 220.0 USD\nP/L: +10.0%"),("Total acquired: 2.0 AAA","Total acquired: 1.0 AAA"),("Global P/L: +20.0%\nProfit (USD): +$40.0","Global P/L: +15.0%\nProfit (USD): +$30.0"),("P/L: +0.0% | Invested: 200.0 USD","P/L: +10.0% | Invested: 200.0 USD")],
            "m3_r3_single_partial_sell"|"m3_r3_signal_partial_sell"=>vec![("--- Performance ---\nTotal invested: 200.0 USD\nCurrent value: 200.0 USD\nP/L: +0.0%\nAverage buy price: 100.0 USD\nTotal acquired: 2.0 AAA","Metrics unavailable: executed fill value unavailable"),("Global P/L: +20.0%\nProfit (USD): +$40.0","Global P/L: Not available (executed fill value unavailable)"),("- Basket (ID 1) (AAA/USD) | scheduled | P/L: +0.0% | Invested: 200.0 USD","- Basket (ID 1) (AAA/USD) | scheduled | Metrics unavailable: executed fill value unavailable")],
            "m3_pf1_nil_amounts"=>vec![("Metrics unavailable: nil can't be coerced into BigDecimal","--- Performance ---\nTotal invested: 200.0 USD\nCurrent value: 220.0 USD\nP/L: +10.0%\nAverage buy price: 100.0 USD\nTotal acquired: 1.0 AAA")],
            "m3_pf1_nil_price_nil_quote"=>vec![("Metrics unavailable: undefined method '*' for nil","Metrics unavailable: executed fill value unavailable")],
            "m3_r4_basket_known_price"=>vec![("Current value: 200.0 USD\nP/L: +0.0%","Current value: 220.0 USD\nP/L: +10.0%"),("Global P/L: +10.0%\nProfit (USD): +$20.0","Global P/L: +15.0%\nProfit (USD): +$30.0"),("P/L: +0.0% | Invested: 200.0 USD","P/L: +10.0% | Invested: 200.0 USD")],
            "m3_r4_index_known_price"=>vec![("Current value: 200.0 USD\nP/L: +0.0%","Current value: 220.0 USD\nP/L: +10.0%"),("Global P/L: +10.0%\nProfit (USD): +$20.0","Global P/L: +15.0%\nProfit (USD): +$30.0"),("P/L: +0.0% | Invested: 200.0 USD","P/L: +10.0% | Invested: 200.0 USD")],
            "m3_index_null_fill"=>vec![("Current value: 200.0 USD\nP/L: +0.0%","Current value: 220.0 USD\nP/L: +10.0%"),("Global P/L: +20.0%\nProfit (USD): +$40.0","Global P/L: +15.0%\nProfit (USD): +$30.0"),("P/L: +0.0% | Invested: 200.0 USD","P/L: +10.0% | Invested: 200.0 USD")],
            "m3_r3_single_held_other"|"m3_r3_signal_held_other"=>vec![("Portfolio Summary\n================\nTotal bots: 1 (1 active, 0 stopped, 0 not started)\n\nGlobal P/L: +10.0%\nProfit (USD): +$20.0\n\n--- Per-Bot Summary ---\n- Basket (ID 1) (AAA/USD) | scheduled | P/L: +10.0% | Invested: 200.0 USD","this build reads Alpaca only")],
            "m3_missing_quote"=>vec![("Global P/L: -25.46%\nProfit (USD): $-164.69","Global P/L: Not available (quote currency unavailable)\nProfit (USD): Not available (quote currency unavailable)")],
            _=>vec![],
        };
        for (from,to) in replacements { assert_eq!(replace_text(&mut want,from,to),2,"one response and its stored message: {name}"); }
        if ["m3_pf1_nil_amounts", "m3_pf1_nil_price_nil_quote"].contains(&name) {
            // D-PAIR-FILL-VALUE: 2.x's summary raises. Rust returns either the priced-fill control's figures or an
            // explicit unavailable result. Only this exact result changes; response metadata and stored rows still compare.
            let summary = if name == "m3_pf1_nil_amounts" {
                "Global P/L: +15.0%\nProfit (USD): +$30.0\n\n--- Per-Bot Summary ---\n- Basket (ID 1) (AAA/USD) | scheduled | P/L: +10.0% | Invested: 200.0 USD"
            } else {
                "Global P/L: Not available (executed fill value unavailable)\n\n--- Per-Bot Summary ---\n- Basket (ID 1) (AAA/USD) | scheduled | Metrics unavailable: executed fill value unavailable"
            };
            let from = json!({"isError":true,"content":[{"type":"text","text":"An unexpected error occurred."}]});
            let to = json!({"content":[{"type":"text","text":format!("Portfolio Summary\n================\nTotal bots: 1 (1 active, 0 stopped, 0 not started)\n\n{summary}")}]});
            assert_eq!(replace_json(&mut want, &from, &to), 2, "{name}: exact 2.x error in response and stored message");
        }
        if name.ends_with("_label") {
            // Both sides name the bot in the response and leave the stored label and updated_at alone.
            let original=if name.ends_with("_null_label"){Value::Null}else{json!("   ")};
            assert_eq!(want["rows"]["bots"][0]["label"],original,"{name}: 2.x read saved no label");
            assert_eq!(got["rows"]["bots"][0]["label"],original,"{name}: stored label unchanged");
        }
        let (got,mut want)=(comparable(got),comparable(want));
        if name=="m3_pf1_quarantine_raised" {
            // 2.x asks the venue before its quarantine check, and a refused read raises out of the summary. Here the
            // fill holds that read as a failed one (a market failure never fails a read, S0): stale, so no headline.
            let text=|t:&Value|t["responses"][3]["body"].as_str().unwrap().to_string();
            assert!(text(&want).contains("\"isError\":true") && text(&want).contains("An unexpected error occurred."),"{}",text(&want));
            assert!(text(&got).contains("Global P/L: Not available (needs market data)"),"{}",text(&got));
            want["responses"][3]=got["responses"][3].clone();
            // And the response as the session stored it.
            let stored=want["rows"]["action_mcp_session_messages"].as_array().unwrap().iter().position(|row|row.to_string().contains("An unexpected error occurred.")).unwrap();
            want["rows"]["action_mcp_session_messages"][stored]=got["rows"]["action_mcp_session_messages"][stored].clone();
        }
        if ["m3_start_index_buying_price", "m3_start_index_buying_price_drop", "m3_start_index_buying_moving_average", "m3_start_index_buying_indicator"].contains(&name) {
            // D-IDX-CONDITIONS: the engine runs an index bot's buy-side trigger rules, so its started_at is decorated as a basket's:
            // unmet (no met_at) it reads nil and no start is shown; met since 2026-09-09 14:00Z it is that. 2.x's DcaIndex
            // ignores the rule. The last read (met before the start) is the plain start on both sides.
            let n=got["responses"].as_array().unwrap().len();
            let text=|t:&Value,i:usize|t["responses"][i]["body"].as_str().unwrap().to_string();
            assert!(!text(&got,n-3).contains("Started:"),"{}",text(&got,n-3));
            assert!(text(&got,n-2).contains("Started: 2026-09-09 16:00 CEST"),"{}",text(&got,n-2));
            assert_eq!(text(&got,n-1),text(&want,n-1));
            for i in [n-3,n-2] { want["responses"][i]=got["responses"][i].clone(); }
            want["rows"]["action_mcp_session_messages"]=got["rows"]["action_mcp_session_messages"].clone();
        }
        if EXPECTED_READS.len()<ALL_READS.len(){
            for (i,step) in steps.as_array().unwrap().iter().enumerate(){
                let call:Value=serde_json::from_str(step["body"].as_str().unwrap()).unwrap();
                let tool=call["params"]["name"].as_str().unwrap_or("");
                if ALL_READS.contains(&tool)&&!EXPECTED_READS.contains(&tool){
                    let body:Value=serde_json::from_str(got["responses"][i]["body"].as_str().unwrap()).unwrap();
                    assert_eq!(body["error"]["code"],-32602,"{name} step {i}: tool not ported yet");
                }else{assert_eq!(got["responses"][i],want["responses"][i],"{name} step {i}");}
            }
        }else if got != want {
            failed.push(name.to_string());

            for (i,(g,w)) in got["responses"].as_array().unwrap().iter().zip(want["responses"].as_array().unwrap()).enumerate(){
                if g!=w {eprintln!("{name} step {i} got {g} want {w}");}
            }
        }
    }
    assert!(failed.is_empty(),"{failed:?}");
}

// Only exact, scenario-specific authorized text divergences change here.
fn replace_json(value: &mut Value, from: &Value, to: &Value) -> usize {
    if value == from { *value = to.clone(); return 1; }
    match value {
        Value::String(text) => {
            if let Ok(mut inner) = serde_json::from_str::<Value>(text) {
                let n = replace_json(&mut inner, from, to);
                if n > 0 { *text = inner.to_string(); }
                n
            } else { 0 }
        }
        Value::Array(a) => a.iter_mut().map(|v| replace_json(v, from, to)).sum(),
        Value::Object(o) => o.values_mut().map(|v| replace_json(v, from, to)).sum(),
        _ => 0,
    }
}

fn replace_text(value:&mut Value,from:&str,to:&str)->usize {
    match value {
        Value::String(text)=>{
            if text.starts_with('{') {if let Ok(mut inner)=serde_json::from_str::<Value>(text){
                let n=replace_text(&mut inner,from,to);if n>0{*text=inner.to_string();}return n;
            }}
            let n=text.matches(from).count();*text=text.replace(from,to);n
        },
        Value::Array(a)=>a.iter_mut().map(|v|replace_text(v,from,to)).sum(),
        Value::Object(o)=>o.values_mut().map(|v|replace_text(v,from,to)).sum(),
        _=>0,
    }
}

// Exercise admission and final rendering through the real MCP transport as each tool enters the registry.
async fn bounds_transport(dir:&Path,steps:&Value){
    if !EXPECTED_READS.contains(&"list_open_orders"){return}
    let ready=&steps.as_array().unwrap()[..2];
    let calls=steps.as_array().unwrap().iter().filter(|s|s["body"].as_str().unwrap().contains("tools/call")).collect::<Vec<_>>();
    let order=(*calls.iter().find(|s|s["body"].as_str().unwrap().contains("list_open_orders")).unwrap()).clone();
    for venue in [false,true]{for n in [if venue{50}else{100},if venue{51}else{101}]{
        let copy=tempfile::tempdir().unwrap();copy_install(dir,copy.path());
        let c=rusqlite::Connection::open(copy.path().join("production.sqlite3")).unwrap();
        if venue{
            c.execute("DELETE FROM transactions",[]).unwrap();
            let mut market=read(copy.path().join("market.json"));
            let value=&mut market["GET paper-api.alpaca.markets/v2/orders?limit=50&status=open"]["body"];
            let raw=value[0].clone();
            *value=json!((0..n).map(|i|{let mut r=raw.clone();r["id"]=json!(format!("venue-{i}"));r}).collect::<Vec<_>>());
            std::fs::write(copy.path().join("market.json"),market.to_string()).unwrap();
        }else{
            c.execute("DELETE FROM transactions WHERE id != (SELECT id FROM transactions WHERE status=0 AND external_status=1 LIMIT 1)",[]).unwrap();
            let columns=c.prepare("PRAGMA table_info(transactions)").unwrap().query_map([],|r|r.get::<_,String>(1)).unwrap().map(Result::unwrap).filter(|n|n!="id").collect::<Vec<_>>().join(",");
            for i in 1..n{let select=columns.split(',').map(|v|if v=="external_id"{format!("external_id||'-{i}'")}else{v.to_string()}).collect::<Vec<_>>().join(",");c.execute(&format!("INSERT INTO transactions({columns}) SELECT {select} FROM transactions LIMIT 1"),[]).unwrap();}
        }
        let got=play(copy.path(),&[ready.to_vec(),vec![order.clone()]].concat(),None).await;
        let body=got["responses"].as_array().unwrap().last().unwrap()["body"].as_str().unwrap();
        assert_eq!(body.contains("Read unavailable: request data exceeds read limits"),n>if venue{50}else{100},"order row cap: venue={venue} n={n} {body}");
    }}
    if EXPECTED_READS.contains(&"get_bot_details"){
        let detail=(*calls.iter().find(|s|s["body"].as_str().unwrap().contains("get_bot_details")).unwrap()).clone();
        for n in [16384,16385]{
            let copy=tempfile::tempdir().unwrap();copy_install(dir,copy.path());
            let c=rusqlite::Connection::open(copy.path().join("production.sqlite3")).unwrap();
            c.execute("UPDATE bots SET label=?1 WHERE id=1",["x".repeat(n)]).unwrap();
            let got=play(copy.path(),&[ready.to_vec(),vec![detail.clone()]].concat(),None).await;
            let body=got["responses"].as_array().unwrap().last().unwrap()["body"].as_str().unwrap();
            assert_eq!(body.contains("Read unavailable: request data exceeds read limits"),n>16384,"stored string cap: n={n}");
        }
    }
    let copy=tempfile::tempdir().unwrap();copy_install(dir,copy.path());
    let c=rusqlite::Connection::open(copy.path().join("production.sqlite3")).unwrap();
    c.execute("DELETE FROM transactions WHERE id != (SELECT id FROM transactions WHERE status=0 AND external_status=1 LIMIT 1)",[]).unwrap();
    c.execute("UPDATE transactions SET external_id=?1",["x".repeat(1000)]).unwrap();
    let columns=c.prepare("PRAGMA table_info(transactions)").unwrap().query_map([],|r|r.get::<_,String>(1)).unwrap().map(Result::unwrap).filter(|n|n!="id").collect::<Vec<_>>().join(",");
    for i in 1..100{let select=columns.split(',').map(|v|if v=="external_id"{format!("external_id||'-{i}'")}else{v.to_string()}).collect::<Vec<_>>().join(",");c.execute(&format!("INSERT INTO transactions({columns}) SELECT {select} FROM transactions LIMIT 1"),[]).unwrap();}
    let got=play(copy.path(),&[ready.to_vec(),vec![order]].concat(),None).await;
    let body=got["responses"].as_array().unwrap().last().unwrap()["body"].as_str().unwrap();
    assert!(body.contains("Read unavailable: response exceeds 65536 bytes"),"final text cap {body}");
}

/// D-SELL-ONLY-ROW: a signal bot whose orders are all sells states no P/L of its orders, in the details and in the
/// summary's line for it, with why; its own page's tile states the cost-based one.
#[tokio::test]
async fn a_sell_only_bot_states_no_pnl_of_its_orders() {
    let grid=common::frozen("mcp-reads-grid",common::has_subdirs);
    let copy=tempfile::tempdir().unwrap(); copy_install(&grid.join("m3_r4_signal_known_price"),copy.path());
    rusqlite::Connection::open(copy.path().join("production.sqlite3")).unwrap().execute_batch("UPDATE transactions SET side=1").unwrap();
    let steps=read(grid.join("m3_r4_signal_known_price").join("steps.json"));
    let got=play(copy.path(),steps.as_array().unwrap(),None).await;
    let bodies=got["responses"].as_array().unwrap().iter().map(|r|r["body"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    let why="P/L: Not available for a bot that only sells (its realised P/L is on the bot's page when its cost is known)";
    assert!(bodies[2].contains(why)&&!bodies[2].contains("P/L: +"),"details {}",bodies[2]);
    assert!(bodies[3].contains(&format!("| {why} | Invested:"))&&bodies[3].contains("Global P/L"),"summary {}",bodies[3]);
}

#[tokio::test(flavor="current_thread")]
async fn polled_open_market_zero_price_uses_the_nil_branch() {
    if !common::v2::enabled() { return; }
    use common::seed::{self,BotSpec,TxSpec};
    use deltabadger::{engine::polling,venue::alpaca::parse_order,web::mcp::{reads,tools::Called}};
    let (dir,o,s)=common::install_alpaca();
    let bot=seed::insert_bot(&o.primary,&s,&BotSpec::weekly(60.0,"2026-09-01 10:00:00"));
    let tx=seed::insert_tx(&o.primary,&s,bot,&TxSpec{status:0,external_status:Some(0),external_id:Some("polled-market".into()),order_type:0,amount:Some("2"),quote_amount:None,price:None,quote_amount_exec:None,amount_exec:None,created_at:"2026-09-10 12:00:00".into()});
    let state=parse_order("polled-market",&json!({"status":"new","side":"buy","type":"market","qty":"2","filled_qty":"0","symbol":"BTC/USD"})).unwrap();
    { let unit=o.primary.unchecked_transaction().unwrap(); let fenced=deltabadger::engine::model::check_credential_result(&unit,&None).unwrap();
    polling::apply_in(&fenced,bot,tx,&state,true,AT.parse().unwrap()).unwrap();
    unit.commit().unwrap(); }
    let stored:(f64,f64,i64)=o.primary.query_row("SELECT price,amount_exec,external_status FROM transactions WHERE id=?1",[tx],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
    assert_eq!(stored,(0.0,0.0,1),"polling persists its unknown sentinel");
    o.primary.execute("DELETE FROM api_keys",[]).unwrap();
    o.primary.execute("UPDATE users SET time_zone='UTC'",[]).unwrap();
    let app=web::app(dir.path(),web::SECRET,TestClock::at(AT));
    let before=snapshot(dir.path())["transactions"].clone();
    let Called::Fetch(fetch)=reads::plan(&o.primary,&app,s.user_id,"list_open_orders",&json!({})).unwrap() else{panic!("orders fetch")};
    let got=reads::finish(&o.primary,reads::fetch(&app,fetch).await).unwrap();
    assert_eq!(got["content"][0]["text"],format!("Open orders (1):\n- [2026-09-10 12:00] #{tx} BUY 2.0 BTC/USD  (Market order) | Alpaca | ext: polled-market"));
    // Read the actual engine-polled database through 2.70.21's own service/presenter (the published image: common::v2).
    o.primary.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap(); // the container reads the file, not this process's WAL
    let boot=tempfile::tempdir().unwrap();
    let oracle=boot.path().join("polled-expected.json");
    let out=common::v2::v2(dir.path(),boot.path(),"engine-test-secret",&["runner",r#"Time.zone='UTC'; order=BotApi::Orders::ListOpen.call(user: User.find(ARGV[0])).data[:orders].sole; presenter=ListOpenOrdersTool.allocate; File.write('/x/polled-expected.json',JSON.generate(zero: presenter.send(:db_line,order),nil: presenter.send(:db_line,order.merge(price: nil))))"#,&s.user_id.to_string()]);
    assert!(out.status.success(),"2.70.21's ListOpen: {}",String::from_utf8_lossy(&out.stderr));
    let v2=read(&oracle);
    let line=got["content"][0]["text"].as_str().unwrap().strip_prefix("Open orders (1):\n").unwrap();
    assert!(v2["zero"].as_str().unwrap().contains("@ 0.0"));
    assert_eq!(line,v2["nil"].as_str().unwrap(),"exact 2.x no-price branch");
    if let Ok(root)=std::env::var("M3_RECORDINGS") {
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(Path::new(&root).join("polled-engine.json"),serde_json::to_string_pretty(&json!({"stored_price":stored.0,"stored_amount_exec":stored.1,"external_status":stored.2,"v2_stored_zero":v2["zero"],"v2_nil_price":v2["nil"],"rust_stored_zero":line})).unwrap()).unwrap();
    }
    assert_eq!(snapshot(dir.path())["transactions"],before,"MCP preserves the persisted zero");
    o.primary.execute("UPDATE transactions SET price=NULL",[]).unwrap();
    let Called::Fetch(fetch)=reads::plan(&o.primary,&app,s.user_id,"list_open_orders",&json!({})).unwrap() else{panic!("orders fetch")};
    assert_eq!(reads::finish(&o.primary,reads::fetch(&app,fetch).await).unwrap(),got);
}

#[test]
fn mcp_transaction_zero_price_uses_the_nil_branch() {
    use common::seed::{self,BotSpec,TxSpec};
    use deltabadger::web::{bearer::Bearer,mcp::tools::{self,Called}};
    let (dir,o,s)=common::install_alpaca();
    let bot=seed::insert_bot(&o.primary,&s,&BotSpec::weekly(60.0,"2026-09-01 10:00:00"));
    seed::insert_tx(&o.primary,&s,bot,&TxSpec{status:0,external_status:Some(2),external_id:Some("filled".into()),order_type:0,amount:Some("2"),quote_amount:None,price:None,quote_amount_exec:Some("200"),amount_exec:Some("2"),created_at:"2026-09-10 12:00:00".into()});
    o.primary.execute("UPDATE users SET time_zone='UTC'",[]).unwrap();
    o.primary.execute("INSERT INTO oauth_applications(name,uid,personal_access_token,personal_owner_id,created_at,updated_at) VALUES('test','test',1,?1,'2026-09-10','2026-09-10')",[s.user_id]).unwrap();
    let who=Bearer{user_id:s.user_id,application_id:o.primary.last_insert_rowid(),token_id:1};
    let app=web::app(dir.path(),web::SECRET,TestClock::at(AT));
    let read=||{
        let Called::Done(result)=tools::call(&o.primary,&app,who,"list_transactions",&json!({})).unwrap() else{panic!("local transaction read")};
        result["content"][0]["text"].as_str().unwrap().to_owned()
    };
    let absent=read();
    assert_eq!(absent,"Transactions (1):\n- [2026-09-10 12:00] BUY 2.0 BTC  (200.0 USD) | submitted");
    for zero in ["0","0.0","'0.000'","'-0.0'"] {
        o.primary.execute_batch(&format!("UPDATE transactions SET price={zero}")).unwrap();
        assert_eq!(read(),absent,"stored {zero} is unknown");
    }
    o.primary.execute_batch("UPDATE transactions SET quote_amount_exec=NULL").unwrap();
    assert_eq!(read(),"Transactions (1):\n- [2026-09-10 12:00] BUY 2.0 BTC   | submitted");
    o.primary.execute_batch("UPDATE transactions SET price=100.5").unwrap();
    assert!(read().contains("@ 100.5 USD"));
}

#[tokio::test(flavor="current_thread")]
async fn collision_mcp_identity_precedes_parsing() {
    use deltabadger::web::mcp::{reads,tools::Called};
    for identified in [false,true] {
        for defect in ["status","number","missing","bare_number"] {
            let (dir,o,s)=common::install_alpaca();
            let mut bad=json!({"id":"bad","symbol":if identified {"BTC/USD"} else {"UNKNOWN"},"asset_class":"crypto","status":"new","filled_qty":"0","qty":"2","side":"buy","type":"market"});
            match defect {
                "status" => bad["status"]=json!("future_status"),
                "number" => bad["filled_qty"]=json!("unreadable"),
                "missing" => {bad.as_object_mut().unwrap().remove("filled_qty");},
                _ => {},
            }
            let good=json!({"id":"good","symbol":"BTC/USD","asset_class":"crypto","status":"new","filled_qty":"0","qty":"2","side":"buy","type":"market"});
            let body=json!([bad,good]);
            let body=if defect=="bare_number" {json!(body.to_string().replacen("\"filled_qty\":\"0\"", "\"filled_qty\":1e-350",1))} else {body};
            let script=json!({"GET paper-api.alpaca.markets/v2/orders?limit=50&status=open":{"status":200,"body":body}});
            let app=web::app(dir.path(),"engine-test-secret",TestClock::at(AT)).with_figure_source(deltabadger::web::figure::loading::Source::Script(script)).unwrap();
            let Called::Fetch(fetch)=reads::plan(&o.primary,&app,s.user_id,"list_open_orders",&json!({})).unwrap() else{panic!("orders fetch")};
            let result=reads::finish(&o.primary,reads::fetch(&app,fetch).await);
            if identified && defect!="status" {
                assert!(result.is_err(),"identified {defect}: {result:?}");
            } else {
                let result=result.unwrap();
                let text=result["content"][0]["text"].as_str().unwrap();
                assert!(text.contains("ext: good"),"{text}");
                assert_eq!(text.contains("ext: bad"),identified,"{text}");
            }
        }
    }
}

/// MCP's live reads ask the key's own mode's trading host, as 2.x's set_client: a live key `api.alpaca.markets`, a paper
/// key `paper-api.alpaca.markets`, never the other (the scripted wire answers by host, so a crossed read is unscripted).
#[tokio::test(flavor="current_thread")]
async fn mcp_reads_ask_the_keys_own_modes_host() {
    use deltabadger::web::mcp::{reads,tools::Called};
    for (mode,host) in [("paper","paper-api.alpaca.markets"),("live","api.alpaca.markets")] {
        let (dir,o,s)=common::install_alpaca();
        o.primary.execute("UPDATE api_keys SET passphrase=?1",[common::seed::cipher().encrypt(mode)]).unwrap();
        let script=json!({
            format!("GET {host}/v2/orders?limit=50&status=open"):{"status":200,"body":[]},
            format!("GET {host}/v2/account"):{"status":200,"body":{"cash":"10"}},
            format!("GET {host}/v2/positions"):{"status":200,"body":[]},
        });
        let log=std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let app=web::app(dir.path(),"engine-test-secret",TestClock::at(AT)).with_figure_source(deltabadger::web::figure::loading::Source::Counted(script,log.clone())).unwrap();
        for (tool,args) in [("list_open_orders",json!({})),("get_exchange_balances",json!({"exchange_name":"Alpaca"}))] {
            let Called::Fetch(fetch)=reads::plan(&o.primary,&app,s.user_id,tool,&args).unwrap() else{panic!("{tool}: a fetch")};
            let result=reads::finish(&o.primary,reads::fetch(&app,fetch).await).unwrap();
            assert_ne!(result["isError"],true,"{mode} {tool}: {result}");
        }
        let asked=log.lock().unwrap().clone();
        assert!(!asked.is_empty() && asked.iter().all(|k|k.starts_with(&format!("GET {host}/"))),"{mode}: {asked:?}");
    }
}

/// D-REBALANCE-REALISES: a one-asset basket's average buy price (MCP's get_bot_details, REST's bot details) is what its
/// holding cost: bought in a swap for 80, not the 100 the sold asset had cost (2.x carried that over).
#[test]
fn a_one_asset_baskets_average_price_is_what_the_swap_paid() {
    use common::seed::{self,BotSpec};
    use deltabadger::web::{bearer::Bearer,mcp::tools::{self,Called}};
    let (dir,o,s)=common::install_alpaca();
    let c=&o.primary;
    let (eth,_)=seed::add_eth_sol(c,&s);
    let bot=seed::insert_bot(c,&s,&BotSpec::weekly(60.0,"2026-09-01 10:00:00"));
    for (n,asset,side,kind,amount,quote,price) in [(1,eth,0,"REGULAR","1","100","100"),(2,eth,1,"REBALANCE","1","80","80"),(3,s.btc,0,"REBALANCE","2","80","40")] {
        let tx=seed::insert_row(c,&s,bot,asset,&json!({"external_status":2,"external_id":format!("O-{n}"),"side":side,"amount":amount,"amount_exec":amount,
            "quote_amount":quote,"quote_amount_exec":quote,"price":price,"created_at":format!("2026-09-10 12:00:0{n}")}));
        c.execute("UPDATE transactions SET transaction_type=?1 WHERE id=?2",rusqlite::params![kind,tx]).unwrap();
    }
    c.execute("UPDATE users SET time_zone='UTC'",[]).unwrap();
    c.execute("INSERT INTO oauth_applications(name,uid,personal_access_token,personal_owner_id,created_at,updated_at) VALUES('test','test',1,?1,'2026-09-10','2026-09-10')",[s.user_id]).unwrap();
    let who=Bearer{user_id:s.user_id,application_id:c.last_insert_rowid(),token_id:1};
    let app=web::app(dir.path(),web::SECRET,TestClock::at(AT));
    let Called::Done(result)=tools::call(c,&app,who,"get_bot_details",&json!({"bot_id":bot})).unwrap() else{panic!("local details read")};
    let text=result["content"][0]["text"].as_str().unwrap();
    assert!(text.ends_with("Total invested: 100.0 USD\nCurrent value: 80.0 USD\nP/L: -20.0%\nAverage buy price: 40.0 USD\nTotal acquired: 2.0 BTC"),"{text}");
}
