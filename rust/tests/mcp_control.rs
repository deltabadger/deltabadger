//! The same raw HTTP messages and fixed tokens on 2.x-created SQLite databases.
mod common;
use common::web::{self, TestClock};
use axum::{body::{Body, to_bytes}, http::Request};
use serde_json::{json, Value};
use std::path::Path;
use tower::ServiceExt;
use base64::Engine;
const AT: &str = "2026-09-10T12:00:30.123456Z";
const HEADERS: [&str; 12] = ["content-type", "www-authenticate", "mcp-session-id", "mcp-protocol-version", "allow", "cache-control", "x-frame-options", "x-xss-protection", "x-content-type-options", "x-permitted-cross-domain-policies", "referrer-policy", "content-security-policy-report-only"];
fn read(p: impl AsRef<Path>) -> Value { serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap() }
fn copy_install(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for f in ["production.sqlite3", "production_queue.sqlite3", "secret_key_base"] { std::fs::copy(from.join(f), to.join(f)).unwrap(); }
    // The tax report fixtures (the recorded tax_install), under the instance's tmp/ as APP_TMP_DIR names it.
    if from.join("tmp").is_dir() { common::copy_tree(&from.join("tmp"), &to.join("tmp")); }
}
/// PLAN-A12 A12-1: a tax_ scenario's install as `serve` opens it (this build's migrations applied), with the report
/// The recording holds as generating (an unfinished Solid Queue job) held as this build's request row (the A12-1 contract).
fn tax_install(dir: &Path, steps: &Value) {
    let c = rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
    deltabadger::store::test_support::migrate(&c).expect("this build's Rust migrations apply");
    if steps[0]["tax_generating"] == true {
        c.execute("INSERT INTO rust_tax_reports(request, user_id, scope, country, year, stablecoin_as_fiat, locale, state, created_at) \
                   VALUES ('00000000000000000000000000000001', (SELECT id FROM users WHERE email = 'owner@example.com'), 'crypto', 'US', 2025, 0, 'en', 'queued', '2026-09-10 12:00:00')", []).unwrap();
    }
}
async fn play(dir: &Path, steps: &[Value], mut session: Option<String>) -> Value {
    let app = web::app(dir, &std::fs::read_to_string(dir.join("secret_key_base")).unwrap(), TestClock::at(AT));
    let router = deltabadger::web::router(app);
    let mut responses = vec![];
    for step in steps {
        if let Some(sql) = step["sql"].as_array() {
            let c = rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
            for s in sql { c.execute_batch(s.as_str().unwrap()).unwrap(); }
        }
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
        responses.push(json!({"status":status,"headers":hs,"body":body}));
    }
    json!({"responses":responses,"session":session,"rows":snapshot(dir)})
}
fn snapshot(dir:&Path)->Value {
    let c=rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
    let mut tables=serde_json::Map::new();
    for table in ["action_mcp_sessions","action_mcp_session_messages","action_mcp_session_subscriptions","oauth_access_tokens","connected_clients","bots","transactions","api_keys","bot_index_assets","bot_activity_logs","users","account_transactions"] {
        let mut q=c.prepare(&format!("SELECT * FROM {table} ORDER BY id")).unwrap();
        let names:Vec<String>=q.column_names().iter().map(|s|s.to_string()).collect();
        let rows=q.query_map([],|r|{
            let mut row=serde_json::Map::new();
            for (i,n) in names.iter().enumerate(){let value=match r.get_ref(i)? {rusqlite::types::ValueRef::Null=>Value::Null,rusqlite::types::ValueRef::Integer(n)=>json!(n),rusqlite::types::ValueRef::Real(n)=>json!({"float_bits":format!("{:016x}",n.to_bits())}),rusqlite::types::ValueRef::Text(v)=>json!(std::str::from_utf8(v).unwrap()),_=>panic!("unexpected blob")};let value = if (table == "bots" && ["settings","transient_data"].contains(&n.as_str()) || table == "bot_activity_logs" && n == "details") && value.is_string() { serde_json::from_str(value.as_str().unwrap()).unwrap() } else { value }; row.insert(n.clone(),value);}
            Ok(Value::Object(row))
        }).unwrap().collect::<Result<Vec<_>,_>>().unwrap();
        tables.insert(table.to_string(),json!(rows));
    }
    // PLAN-A12: the reports asked for, as (user, country, year, stablecoin_as_fiat, scope): this build's request rows (all but
    // the seeded generating one), where 2.x records its enqueued Tax::GenerateReportJob (the recorded snapshot).
    let mut asked:Vec<Value>=vec![];
    // No such table before this build's migrations (every scenario but the tax_ ones): nothing asked.
    if let Ok(mut q)=c.prepare("SELECT user_id, country, year, stablecoin_as_fiat, scope FROM rust_tax_reports WHERE request <> '00000000000000000000000000000001' ORDER BY id") {
        let rows=q.query_map([],|r|Ok(json!([r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?!=0,r.get::<_,String>(4)?]))).unwrap();
        asked=rows.collect::<Result<_,_>>().unwrap();
    }
    asked.sort_by_key(Value::to_string);
    if !asked.is_empty() { tables.insert("tax_jobs".into(),json!(asked)); }
    common::ownership_business_rows(Value::Object(tables))
}
fn comparable(mut transcript: Value) -> Value {
    transcript["rows"] = common::ownership_business_rows(transcript["rows"].take());
    if let Some(id) = transcript["session"].as_str().map(str::to_string) {
        assert_eq!(id.len(),32); assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
        for table in transcript["rows"].as_object_mut().unwrap().values_mut() {
            for row in table.as_array_mut().unwrap(){let Some(row)=row.as_object_mut() else {continue}; for (key,value) in row{if ["id","session_id"].contains(&key.as_str()) && value==&json!(id){*value=json!("<session>");}}}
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
async fn control_transcripts() {
    let root = tempfile::tempdir().unwrap();
    // The grid is 2.x's own (frozen); 2.x plays it in `record` on its own copy, keeping only its answers (expected.json).
    let grid=common::frozen("mcp-control-grid",common::has_subdirs);
    common::copy_tree(&grid,root.path());
    let dirs: Vec<_> = std::fs::read_dir(root.path()).unwrap().map(|e| e.unwrap().path()).filter(|p| p.join("steps.json").is_file()).collect();
    assert!(!dirs.is_empty());
    let mut results = vec![];
    for dir in &dirs {
        let steps = read(dir.join("steps.json"));
        let rust = tempfile::tempdir().unwrap();
        copy_install(dir, rust.path());
        if dir.file_name().unwrap().to_string_lossy().starts_with("tax_") { tax_install(rust.path(), &steps); }
        let unicode_symbol=dir.file_name().unwrap()=="settings_r2_unicode_symbol" || dir.file_name().unwrap().to_string_lossy().ends_with("schedule_bounds") || dir.file_name().unwrap().to_string_lossy().starts_with("settings_form_") || dir.file_name().unwrap().to_string_lossy().starts_with("create_refused_");
        let before=if unicode_symbol {
            let c=rusqlite::Connection::open(rust.path().join("production.sqlite3")).unwrap();
            for step in steps.as_array().unwrap() {if let Some(sql)=step["sql"].as_array() {for command in sql {c.execute_batch(command.as_str().unwrap()).unwrap();}}}
            Some(snapshot(rust.path()))
        } else {None};
        let mut result=play(rust.path(),steps.as_array().unwrap(),None).await;
        if let Some(before)=before {result["before_business"]=before;}
        results.push(result);
    }
    let recorded=common::frozen("mcp-control",common::has_subdirs);
    common::copy_tree(&recorded,root.path());
    let mut failures = vec![];
    // PLAN-A9 O1: a dry run's order id is random on both sides (Exchange::Dryable#create_dry_order).
    let dry=regex::Regex::new(r"dry-order-[0-9a-f-]{26}").unwrap();
    for (dir,got) in dirs.iter().zip(results) {
        let want = read(dir.join("expected.json"));
        let (mut got,want)=(comparable(got),comparable(want));
        // Plan 3c divergence 9: the engine is held for the HTTP snapshot. Assert
        // the exact request, then compare every other primary column and JSON key.
        let name=dir.file_name().unwrap().to_string_lossy();
        let mut requests=0;
        let mut checks=0;
        for (row,v2) in got["rows"]["bots"].as_array_mut().unwrap().iter_mut().zip(want["rows"]["bots"].as_array().unwrap()) {
            // Plan CI T3b: the composition resync 2.x enqueues (Bots::DcaIndex#start, #resync_index_composition) is the
            // engine's marker on the row; tests/web_actions.rs and tests/index_resync.rs pin when it is written.
            if let Some(marker)=row["transient_data"].as_object_mut().unwrap().shift_remove("rust_index_resync") {
                assert_eq!(row["type"],"Bots::DcaIndex","{name}");
                assert!(marker["n"].as_i64().is_some_and(|n| n>0) && marker["at"].is_string(),"{name}: {marker}");
            }
            // D-REBALANCE-ON-START: a save that turned the rule on or moved its threshold asks the engine for an evaluation
            // (2.x has none: its fire comes at the next four-hourly run); tests/rebalance.rs pins when it is written.
            if let Some(request)=row["transient_data"].as_object_mut().unwrap().shift_remove("rust_rebalance_check") {
                assert!(["settings_form_case_rules","settings_form_order","settings_form_rebalance_enabled_1"].contains(&name.as_ref()),"{name}: {request}");
                assert!(request["n"]==1 && request["until"].is_i64(),"{name}: {request}");
                assert!(matches!(&row["settings"]["rebalance_enabled"],Value::Bool(true)) || row["settings"]["rebalance_enabled"]==1 || row["settings"]["rebalance_enabled"]=="true","{name}");
                checks+=1;
            }
            if let Some(request)=row["transient_data"].as_object_mut().unwrap().shift_remove("rust_continue_start") {
                requests+=1;
                assert_eq!(request,json!({"requested_at":AT,"was_stopped":name!="start_continue_created"}));
                assert_eq!(v2["status"],1);
            }
        }
        if name.ends_with("schedule_bounds") {
            let v2:Value=serde_json::from_str(want["responses"][2]["body"].as_str().unwrap()).unwrap();
            assert!(v2["result"]["content"][0]["text"].as_str().unwrap().contains(if name.starts_with("settings_") {"settings updated:"} else {"started successfully."}));
            let response:Value=serde_json::from_str(got["responses"][2]["body"].as_str().unwrap()).unwrap();
            let expected=if name.starts_with("settings_") {"Failed to update bot: Quote amount The invested amount must be greater than 0"} else {"Failed to start bot 'Control': Quote amount The invested amount must be greater than 0"};
            assert_eq!(response["result"]["content"][0]["text"],expected);
            assert_eq!(response["result"]["isError"],true);
            for table in ["bots","transactions","api_keys","bot_index_assets","bot_activity_logs","users"] {
                assert_eq!(got["rows"][table],got["before_business"][table],"schedule refusal rolls back {name}: {table}");
            }
            if let Ok(path)=std::env::var("M4_EVIDENCE") {
                std::fs::write(std::path::Path::new(&path).join(format!("{name}.json")),serde_json::to_vec_pretty(&json!({"expected":want,"rust":got})).unwrap()).unwrap();
            }
            continue;
        }
        if name=="registry" {
            for response in got["responses"].as_array_mut().unwrap() {
                let body=common::recorded_rule_kinds(response["body"].as_str().unwrap());
                response["body"]=json!(body);
            }
            for message in got["rows"]["action_mcp_session_messages"].as_array_mut().unwrap() {
                if let Some(text)=message["message_json"].as_str().map(common::recorded_rule_kinds) { message["message_json"]=json!(text); }
            }
            let body:Value=serde_json::from_str(got["responses"][2]["body"].as_str().unwrap()).unwrap();
            let names:Vec<_>=body["result"]["tools"].as_array().unwrap().iter().map(|t|t["name"].as_str().unwrap()).collect();
            // This recorded grid grants the bot reads, six bot controls and the three creates (A10). Rule tools and later
            // additions are not in this client's grant, even when enabled by the owner's defaults.
            assert_eq!(names,["list_bots","get_bot_details","list_exchanges","get_exchange_balances","get_portfolio_summary","list_transactions","create_bot","start_bot","stop_bot","update_bot_settings","list_open_orders","list_tax_jurisdictions","create_index_bot","create_signal_bot","delete_bot","archive_bot","unarchive_bot"],"complete recorded grant without a cursor");
            assert!(body["result"].get("nextCursor").is_none());
            if let Ok(root)=std::env::var("M4_EVIDENCE") {
                std::fs::write(std::path::Path::new(&root).join("registry-pages.json"),serde_json::to_string_pretty(&json!({"expected":want,"rust":got})).unwrap()).unwrap();
            }
        }
        // D-API-CREATE-REFUSED: a bot 2.x makes and starts that this build's engine does not run is refused, nothing written.
        if name.starts_with("create_refused_") {
            let v2:Value=serde_json::from_str(want["responses"][2]["body"].as_str().unwrap()).unwrap();
            assert!(v2["result"]["content"][0]["text"].as_str().unwrap().contains("created and started"),"2.x creates {name}");
            let response:Value=serde_json::from_str(got["responses"][2]["body"].as_str().unwrap()).unwrap();
            let text=response["result"]["content"][0]["text"].as_str().unwrap();
            assert!(text.starts_with("This app can't run that yet:") && response["result"]["isError"]==true,"{name}: {text}");
            for table in ["bots","transactions","api_keys","bot_index_assets","bot_activity_logs","users"] {
                assert_eq!(got["rows"][table],got["before_business"][table],"{name} refusal writes nothing: {table}");
            }
            continue;
        }
        if name.starts_with("paper_refused_") {
            // ApplicationMCPTool: paper trading refuses start_bot before lookup, validation or any write.
            let v2:Value=serde_json::from_str(want["responses"][2]["body"].as_str().unwrap()).unwrap();
            assert_eq!(v2["result"]["content"][0]["text"],"[DRY RUN] Paper trading is on, so nothing was created or started: 'start_bot' would leave a bot or rule running that moves real money. Turn Paper Trading off in Settings > MCP to use it.","{name}");
            assert_eq!(v2["result"]["isError"],true,"{name}");
        }
        if name.starts_with("start_bot_r1_key_") {
            // #507 rejects missing/pending/incorrect keys in production validation, before arming a tick.
            for transcript in [&want, &got] {
                let response:Value=serde_json::from_str(transcript["responses"][2]["body"].as_str().unwrap()).unwrap();
                assert_eq!(response["result"]["isError"],true,"2.x validation classification {name}");
                assert_eq!(response["result"]["content"][0]["text"],"Failed to start bot 'Control': A valid trading API key is required to start this bot.","{name}");
                assert_eq!(transcript["rows"]["bots"][0]["status"],0,"key refusal does not arm {name}");
            }
            // Fall through to the full transcript/row comparison: no normalization or divergence.
        }
        if name=="settings_r2_unicode_symbol" {
            let v2:Value=serde_json::from_str(want["responses"][2]["body"].as_str().unwrap()).unwrap();
            assert_eq!(v2["result"]["content"][0]["text"],"Bot 'Control' settings updated: allocations.","R2 Unicode 2.x accepts");
            assert_eq!(want["rows"]["bots"][0]["settings"]["allocations"],json!({"16":0.7,"17":0.3}));
            let response:Value=serde_json::from_str(got["responses"][2]["body"].as_str().unwrap()).unwrap();
            assert_eq!(response["result"]["content"][0]["text"],"ſOL is not in this basket; add it with add_asset_id first.","R2 Unicode ASCII-only refusal");
            assert_eq!(response["result"]["isError"],true,"R2 Unicode refusal classification");
            for table in ["oauth_access_tokens","connected_clients","bots","transactions","api_keys","bot_index_assets","bot_activity_logs","users"] {
                assert_eq!(got["rows"][table],got["before_business"][table],"R2 Unicode no commit: {table}");
            }
            if let Ok(path)=std::env::var("M4_EVIDENCE") {
                let path=std::path::Path::new(&path).join("r2-unicode-symbol.json");
                std::fs::write(path,serde_json::to_vec_pretty(&json!({"expected":want,"rust":got})).unwrap()).unwrap();
            }
            continue; // BUILD.md explicitly keeps ASCII lookup; no parity normalization.
        }
        if name.starts_with("settings_r2_negative_carry_") || name=="start_bot_r2_negative_carry" {
            let v2:Value=serde_json::from_str(want["responses"][2]["body"].as_str().unwrap()).unwrap();
            assert!(v2["result"]["content"][0]["text"].as_str().unwrap().contains(if name.starts_with("settings_") {"settings updated:"} else {"started successfully."}),"R2 carry 2.x accepts {name}");
            if let Ok(path)=std::env::var("M4_EVIDENCE") {
                std::fs::write(std::path::Path::new(&path).join(format!("{name}.json")),serde_json::to_vec_pretty(&json!({"expected":want,"rust":got})).unwrap()).unwrap();
            }
        }
        if name.starts_with("settings_form_") {
            // Named divergence: settings that need what this build does not run yet. 2.x saves them; Rust
            // refuses the whole call by its reason and writes nothing. Rebalancing runs here for an Alpaca basket or
            // index bot (6b T8), stopped ones included, so the engine guard refuses it only on a bot otherwise
            // outside the slice: the Index bot (2), whose stock members name no instrument. A market-cap basket's derived
            // composition (Plan CB T5) is compared in full, bot_index_assets included.
            // D-IDX-CONDITIONS / D-IDX-CAP over BotApi: 2.x's index bot (2) has no rules, so it refuses every rule field as a
            // basket's. Here the cap and the buy-side price rule save on it; a flip is refused by name; a rule not built for it
            // yet is the write guard's refusal; its sell side stays refused as in 2.x (compared whole below).
            if let Some((field,(rule,selling)))=name.strip_prefix("settings_form_").and_then(|n|n.strip_suffix("_2")).and_then(|f|deltabadger::web::bot::draft::field_rule(f).map(|r|(f,r))) {
                use deltabadger::engine::conditions::{support,Support};
                let flip=field.ends_with("_mode") && !selling;
                let support=support(deltabadger::web::bot::Kind::Index,rule,selling,if flip {"start_selling"} else {"pause"});
                if !selling {
                    let text=|t:&Value|->String{let r:Value=serde_json::from_str(t["responses"][2]["body"].as_str().unwrap()).unwrap();r["result"]["content"][0]["text"].as_str().unwrap().to_string()};
                    assert_eq!(text(&want),format!("{field} applies to basket bots only."),"2.x refuses {name}");
                    let got_text=text(&got);
                    match support {
                        Support::Implemented => {
                            assert!(got_text.ends_with(&format!("settings updated: {field}.")),"{name}: {got_text}");
                            let bot=got["rows"]["bots"].as_array().unwrap().iter().find(|b|b["id"]==json!(2)).unwrap();
                            assert!(bot["settings"].get(field).is_some(),"{name}: {bot}");
                        }
                        refused => {
                            let expected=if refused==Support::Inapplicable {"flip applies to basket bots only.".to_string()} else {format!("This app can't run that yet: {field} on an index bot")};
                            assert_eq!(got_text,expected,"{name}");
                            for table in ["bots","transactions","api_keys","bot_index_assets","bot_activity_logs","users"] {
                                assert_eq!(got["rows"][table],got["before_business"][table],"{name} refusal writes nothing: {table}");
                            }
                        }
                    }
                    continue;
                }
            }
            let rebalancing=want["rows"]["bots"].as_array().unwrap().iter().any(|b|b["id"]==json!(2)&&b["settings"]["rebalance_enabled"]==json!(true));
            // Plan CB T5: 2.x's save derived the members from the caps (BTC 1.3e12 of 1.7e12), or back from the sliders.
            if name.starts_with("settings_form_case_market_cap_") {
                let derived=want["rows"]["bot_index_assets"].as_array().unwrap().iter()
                    .any(|r|r["bot_id"]==json!(1)&&(r["in_index"]==json!(1)||r["in_index"]==json!(true))&&r["target_allocation"]["float_bits"].as_str().and_then(|b|u64::from_str_radix(b,16).ok()).is_some_and(|b|(f64::from_bits(b)-1.3/1.7).abs()<1e-6));
                assert_eq!(derived,name!="settings_form_case_market_cap_off","{name}: {}",want["rows"]["bot_index_assets"]);
            }
            if rebalancing {
                let v2:Value=serde_json::from_str(want["responses"][2]["body"].as_str().unwrap()).unwrap();
                assert!(v2["result"]["content"][0]["text"].as_str().unwrap().contains("settings updated:"),"2.x saves {name}");
                let response:Value=serde_json::from_str(got["responses"][2]["body"].as_str().unwrap()).unwrap();
                let text=response["result"]["content"][0]["text"].as_str().unwrap();
                assert!(text.starts_with("This app can't run that yet:") && text.contains("has work only the full app handles (rebalancing)"),"{name}: {text}");
                assert_eq!(response["result"]["isError"],true,"{name}");
                for table in ["bots","transactions","api_keys","bot_index_assets","bot_activity_logs","users"] {
                    assert_eq!(got["rows"][table],got["before_business"][table],"{name} refusal writes nothing: {table}");
                }
                continue;
            }
            result_without_before(&mut got);
        }
        let (mut got,mut want)=(got,want);
        // D-NO-USER-NAME: this build has no users.name (an install whose drop is still pending keeps it); user rows are
        // compared without it.
        for v in [&mut got, &mut want] {
            for row in v["rows"]["users"].as_array_mut().into_iter().flatten() { row.as_object_mut().map(|r| r.shift_remove("name")); }
        }
        if name.starts_with("order_") {
            for v in [&mut got,&mut want] { *v=serde_json::from_str(&dry.replace_all(&v.to_string(),"dry-order-<id>")).unwrap(); }
        }
        if name.starts_with("order_dry_cancel") {
            // D-ORDER-DRY-CANCEL: 2.x's Exchange::Dryable#dry_cancel_order raises; this build answers the success text with
            // no venue call, and neither side writes a row.
            let answer=|t:&Value|->Value{serde_json::from_str::<Value>(t["responses"][2]["body"].as_str().unwrap()).unwrap()["result"].clone()};
            assert_eq!(answer(&want)["isError"],true,"2.x raises on {name}: {}",answer(&want));
            let expected=if name=="order_dry_cancel" {"[DRY RUN] Order #1 (BUY QQQM/USD on Alpaca) cancellation submitted."} else {"[DRY RUN] Order venue-9 cancellation submitted on Alpaca."};
            assert_eq!(answer(&got),json!({"content":[{"type":"text","text":expected}]}),"{name}");
            for table in ["bots","transactions","api_keys","users"] { assert_eq!(got["rows"][table],want["rows"][table],"{name}: {table}"); }
            continue;
        }
        if let Err(why)=tracker_difference(&name,&mut want) { failures.push(format!("{name} (listed divergence): {why}")); continue; }
        if let Err(why)=tax_difference(&name,&mut want,&got) { failures.push(format!("{name} (listed divergence): {why}")); continue; }
        let continuation=["start_continue_created","start_continue_empty","start_continue_within"].contains(&name.as_ref());
        assert_eq!(requests,usize::from(continuation),"{name}");
        assert_eq!(checks,usize::from(["settings_form_case_rules","settings_form_order","settings_form_rebalance_enabled_1"].contains(&name.as_ref())),"{name}");
        if got!=want {
            failures.push(dir.file_name().unwrap().to_string_lossy().to_string());
            for (i,(g,w)) in got["responses"].as_array().unwrap().iter().zip(want["responses"].as_array().unwrap()).enumerate() {
                if g!=w { eprintln!("{} step {i} got {} want {}",dir.display(),g["body"],w["body"]); break; }
            }
            for (table,rows) in got["rows"].as_object().unwrap() {
                if rows!=&want["rows"][table] { eprintln!("{} table {table} got {rows} want {}",dir.display(),want["rows"][table]); }
            }
        }
    }
    assert!(failures.is_empty(), "M4 mismatches: {failures:?}");
}

/// The listed tracker divergences (PLAN-A11): the named tool calls' 2.x results become the ones this build owes, in the
/// answer and in the session's stored copy of it, after checking 2.x still answers what the divergence names.
fn tracker_difference(name:&str,want:&mut Value)->Result<(),String> {
    // D-CSV-ACCOUNT-COLUMN: the export's `account` column, 1 on every row of a 2.x install (its answer and its stored copy).
    if name.starts_with("tracker") { common::csv_account::walk(want); }
    use deltabadger::web::{mcp::protocol::tool_text,tracker::api};
    let text=|want:&Value,i:usize|->Result<(Value,String),String>{
        let body:Value=serde_json::from_str(want["responses"][i]["body"].as_str().ok_or("no body")?).map_err(|e|e.to_string())?;
        let text=body["result"]["content"][0]["text"].as_str().ok_or(format!("step {i}: no tool text"))?.to_string();
        Ok((body["result"].clone(),text))
    };
    let (date,_)=text(want,2).unwrap_or_default();
    let steps:Vec<(usize,Value)>=match name {
        // D-API-DATE-STRICT: Date.parse reads a date out of each; this build answers step 2's invalid_date.
        "tracker_d_dates"=>(3..=5).map(|i|(i,date.clone())).collect(),
        "tracker_d_entry_type"=>(2..=3).map(|i|(i,tool_text(api::INVALID_ENTRY_TYPE,true))).collect(),
        "tracker_d_link_kind"=>(2..=3).map(|i|(i,tool_text(api::NOT_TRANSFERABLE,true))).collect(),
        "tracker_d_sync_venue"=>vec![(2,tool_text(&api::sync_unsupported(&["Interactive Brokers"]),true))],
        _=>return Ok(()),
    };
    let mut rewritten:Vec<Value>=vec![];
    for (i,owed) in steps {
        let (old,shown)=text(want,i)?;
        let named=match name {
            "tracker_d_dates"|"tracker_d_entry_type"=>old.get("isError").is_none(),
            "tracker_d_link_kind"=>shown=="No matching transfer within 14 days.",
            _=>shown.starts_with("Sync started for "),
        };
        if !named { return Err(format!("step {i}: 2.x answers {shown:?}")); }
        let mut body:Value=serde_json::from_str(want["responses"][i]["body"].as_str().unwrap()).unwrap();
        body["result"]=owed.clone();
        want["responses"][i]["body"]=json!(serde_json::to_string(&body).unwrap());
        let mut stored=0;
        for message in want["rows"]["action_mcp_session_messages"].as_array_mut().ok_or("no session messages")? {
            let Some(mut json)=message["message_json"].as_str().and_then(|t|serde_json::from_str::<Value>(t).ok()) else {continue};
            if json["result"]!=old {continue}
            json["result"]=owed.clone();
            message["message_json"]=json!(serde_json::to_string(&json).unwrap());
            stored+=1;
        }
        // Two calls 2.x answered alike share their stored copies: the first rewrite took both.
        if stored==0 && !rewritten.contains(&old) { return Err(format!("step {i}: the session holds no copy of 2.x's result")); }
        rewritten.push(old);
    }
    Ok(())
}

/// D-TAX-NOT-PORTED-GATE (PLAN-A12 item 6): a generate_tax_report this build cannot compute
/// yet answers its refusal as an error text, nothing written or queued. Every call 2.x started in a `tax_d_` scenario becomes
/// that answer (in the response and the session's stored copy), after checking 2.x started it; its job and the owner's
/// pending_report are taken back (2.x's users rows become this build's, once they differ in nothing else).
fn tax_difference(name:&str,want:&mut Value,got:&Value)->Result<(),String> {
    use deltabadger::web::mcp::protocol::tool_text;
    if !name.starts_with("tax_d_not_ported") { return Ok(()) }
    let mut gated=0;
    let mut served_last=false;
    for i in 0..want["responses"].as_array().ok_or("no responses")?.len() {
        let Some(mut body)=want["responses"][i]["body"].as_str().and_then(|b|serde_json::from_str::<Value>(b).ok()) else {continue};
        let Some(shown)=body["result"]["content"][0]["text"].as_str().map(str::to_string) else {continue};
        let Some((country,year))=shown.strip_prefix("Tax report generation started for ").and_then(|rest|rest.split_once(" (")) else {continue};
        let year:i64=year.chars().take_while(char::is_ascii_digit).collect::<String>().parse().unwrap_or(0);
        // A jurisdiction this build computes is served, compared whole.
        if deltabadger::tax::jurisdictions::REGISTRY.iter().any(|j|j.name==country && deltabadger::tax::jurisdictions::ported(j.code,year)) {served_last=true;continue}
        served_last=false;
        let owed=tool_text(&deltabadger::tax::api::not_ported_message(country),true);
        let old=std::mem::replace(&mut body["result"],owed.clone());
        want["responses"][i]["body"]=json!(serde_json::to_string(&body).unwrap());
        for message in want["rows"]["action_mcp_session_messages"].as_array_mut().ok_or("no session messages")? {
            let Some(mut json)=message["message_json"].as_str().and_then(|t|serde_json::from_str::<Value>(t).ok()) else {continue};
            if json["result"]!=old {continue}
            json["result"]=owed.clone();
            message["message_json"]=json!(serde_json::to_string(&json).unwrap());
        }
        gated+=1;
    }
    if gated==0 { return Err("2.x started no report: drop or rename this scenario".into()) }
    let jobs=want["rows"].as_object_mut().unwrap().shift_remove("tax_jobs").ok_or("2.x queued no report")?;
    let (served,held):(Vec<Value>,Vec<Value>)=jobs.as_array().into_iter().flatten().cloned()
        .partition(|j|deltabadger::tax::jurisdictions::ported(&j[1].as_str().unwrap_or_default().to_uppercase(),j[2].as_i64().unwrap_or(0)));
    if held.len()!=gated { return Err(format!("2.x queued {jobs} for {gated} started reports")) }
    if !served.is_empty() { want["rows"]["tax_jobs"]=json!(served); }
    if served_last { return Ok(()) }
    let users=want["rows"]["users"].as_array_mut().ok_or("no users")?;
    for (theirs,ours) in users.iter_mut().zip(got["rows"]["users"].as_array().ok_or("no users")?) {
        let mut same=theirs.clone();
        for key in ["tracker_settings","updated_at"] { same[key]=ours[key].clone(); }
        if same!=*ours { return Err(format!("2.x's user differs beyond its pending report: {theirs}")) }
        *theirs=ours.clone();
    }
    Ok(())
}

/// The before-snapshot is evidence for named divergences only, never part of the 2.x comparison.
fn result_without_before(got:&mut Value) { got.as_object_mut().unwrap().shift_remove("before_business"); }

#[derive(Clone)]
struct PriceBarrier {
    transport:deltabadger::venue::http::ScriptedTransport,
    entered:std::rc::Rc<tokio::sync::Notify>, release:std::rc::Rc<tokio::sync::Notify>, held:std::rc::Rc<std::cell::Cell<bool>>,
    sent:std::rc::Rc<std::cell::RefCell<Vec<Value>>>,
}
impl deltabadger::venue::http::Transport for PriceBarrier {
    async fn send(&self,request:&deltabadger::venue::http::HttpRequest)->Result<deltabadger::venue::http::HttpResponse,deltabadger::venue::http::TransportError> {
        if request.path=="/v1beta3/crypto/us/latest/quotes" && !self.held.replace(true) {
            self.entered.notify_one();
            tokio::time::timeout(std::time::Duration::from_secs(20),self.release.notified()).await.map_err(|_|deltabadger::venue::http::TransportError::Permanent("price barrier expired".into()))?;
        }
        if request.method=="POST" {self.sent.borrow_mut().push(request.body.clone().unwrap());}
        self.transport.send(request).await
    }
}
impl deltabadger::venue::VenueFactory for PriceBarrier {
    type V=deltabadger::venue::alpaca::AlpacaVenue<Self>;
    fn for_bot(&self,_:&str,credentials:Option<deltabadger::crypto::Credentials>)->Self::V {
        deltabadger::venue::alpaca::AlpacaVenue::new(self.clone(),deltabadger::venue::alpaca::Urls::for_passphrase(credentials.as_ref().and_then(|c|c.passphrase.as_deref())))
    }
}
fn changes(before:&Value,after:&Value)->Value {
    let before = common::ownership_business_rows(before.clone());
    let after = common::ownership_business_rows(after.clone());
    let mut changes=serde_json::Map::new();
    for table in ["bots","bot_index_assets","bot_activity_logs","transactions","api_keys","users"] {
        let mut rows=vec![];
        for row in after[table].as_array().unwrap() {
            let old=before[table].as_array().unwrap().iter().find(|r|r["id"]==row["id"]);
            let delta:serde_json::Map<String,Value>=row.as_object().unwrap().iter().filter(|(key,value)|old.is_none_or(|r|r[*key]!=**value)).map(|(key,value)|(key.clone(),value.clone())).collect();
            if !delta.is_empty(){rows.push(json!({"id":row["id"],"delta":delta}));}
        }
        if !rows.is_empty(){changes.insert(table.into(),json!(rows));}
    }
    json!(changes)
}
#[tokio::test(flavor="current_thread")]
async fn real_v2_ticks_and_mcp_tools_race_on_identical_files() {
    use deltabadger::{crypto::{Cipher,EncryptionKeys},engine::{model,tick,provider},venue::alpaca::{AlpacaVenue,Urls}};
    use std::rc::Rc;
    // 2.x's races, frozen (common::frozen); every Rust leg works on its own copy.
    let output=common::frozen("mcp-control-races",common::has_subdirs);
    let lost=read(output.join("settings_lost_update/race.json"));
    assert_eq!((lost["read"].as_f64(),lost["committed"].as_f64(),lost["final"].as_f64()),(Some(50.0),Some(20.0),Some(20.0)),"the rename keeps the amount committed after its load");
    // The recording harness records the six lifecycle/settings controls. Liquidation's and redeploy's request/clear races
    // and their real MCP entry points are exercised in liquidation.rs, liquidation_web.rs and redeploy_web.rs.
    for name in deltabadger::web::mcp::control::NAMES.into_iter().filter(|n|!["liquidate_exited_asset","answer_redeploy_offer"].contains(n)) {
        let dir=output.join(name);let v2=read(dir.join("race.json"));
        let rust=tempfile::tempdir().unwrap();
        copy_install(&dir,rust.path());
        std::fs::copy(dir.join("before.sqlite3"),rust.path().join("production.sqlite3")).unwrap();
        let ready:Vec<Value>=vec![
            json!({"method":"POST","path":"/mcp","headers":{"Authorization":"Bearer m2-token","Content-Type":"application/json","Accept":"application/json, text/event-stream"},"body":json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"M4 race","version":"1"}}}).to_string()}),
            json!({"method":"POST","path":"/mcp","headers":{"Authorization":"Bearer m2-token","Content-Type":"application/json","Accept":"application/json, text/event-stream","Mcp-Session-Id":"$session"},"body":json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string()})];
        let init=play(rust.path(),&ready,None).await;
        let c=rusqlite::Connection::open(rust.path().join("production.sqlite3")).unwrap();
        let secret=std::fs::read_to_string(rust.path().join("secret_key_base")).unwrap();
        let cipher=Cipher::new(&EncryptionKeys::resolve(&|_|None,&secret).unwrap());
        provider::bind(&c,&cipher,&|_|None).unwrap();
        let script=PriceBarrier{transport:common::scripted::script(json!({})),entered:Rc::new(tokio::sync::Notify::new()),release:Rc::new(tokio::sync::Notify::new()),held:Rc::new(std::cell::Cell::new(false)),sent:Rc::new(std::cell::RefCell::new(vec![]))};
        let venue=AlpacaVenue::new(script.clone(),Urls::for_passphrase(Some("paper")));
        let clock=TestClock::at(AT);let mut attempts=tick::Attempts::default();
        let future=tick::tick(&c,&venue,1,&*clock,&mut attempts);tokio::pin!(future);
        tokio::select!{_ = script.entered.notified()=>{},result=&mut future=>panic!("{name}: ended before price: {result:?}"),_ = tokio::time::sleep(std::time::Duration::from_secs(20))=>panic!("{name}: no price barrier")}
        let before=snapshot(rust.path());
        let step=read(dir.join("tool.json"));
        let got=play(rust.path(),&[step],Some(init["session"].as_str().unwrap().to_owned())).await;
        assert_eq!(got["responses"][0]["status"],v2["response"]["status"],"{name}");
        assert_eq!(got["responses"][0]["body"],v2["response"]["body"],"{name}: byte-equal racing response");
        assert_eq!(changes(&before,&got["rows"]),changes(&v2["before_tool"],&v2["at_tool"]),"{name}: exact tool write delta");
        script.release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(20),&mut future).await.unwrap().unwrap();
        let safety=["stop_bot","archive_bot","delete_bot"].contains(&name);
        assert_eq!(v2["sent"].as_array().unwrap().len(),if safety {0} else {2},"{name}: 2.x placement fence");
        assert_eq!(script.sent.borrow().len(),if safety {0} else {2},"{name}: placement fence");
        let state=model::load_bot(&c,1).unwrap();
        assert_eq!(state.status as i64,v2["final"]["bots"][0]["status"].as_i64().unwrap(),"{name}: never resurrected");
        if !safety {
            for (got,want) in script.sent.borrow().iter().zip(v2["sent"].as_array().unwrap()) {
                assert_eq!(got["symbol"],want["symbol"]);
                let amount=|v:&Value|{let text=v.as_str().map(str::to_owned).unwrap_or_else(||v.to_string());deltabadger::v2::BigDec::parse(&text).unwrap()};
                assert_eq!(amount(&got["notional"]),amount(&want["notional"]),"{name}: exact scripted contribution");
            }
        }
    }
    // Fresh MCP start: complete HTTP and row parity, actual immediate scheduler,
    // exact first contribution, no second contribution at the same clock.
    let dir=output.join("fresh_start");let v2=read(dir.join("fresh.json"));
    assert_eq!(v2["job_at"],Value::Null);
    let rust=tempfile::tempdir().unwrap();copy_install(&dir,rust.path());
    std::fs::copy(dir.join("before.sqlite3"),rust.path().join("production.sqlite3")).unwrap();
    let steps=read(dir.join("steps.json"));
    let got=play(rust.path(),steps.as_array().unwrap(),None).await;
    assert_eq!(comparable(got),comparable(v2["tool"].clone()),"fresh start: all HTTP bytes and columns");
    let c=rusqlite::Connection::open(rust.path().join("production.sqlite3")).unwrap();
    let secret=std::fs::read_to_string(rust.path().join("secret_key_base")).unwrap();
    let cipher=Cipher::new(&EncryptionKeys::resolve(&|_|None,&secret).unwrap());provider::bind(&c,&cipher,&|_|None).unwrap();
    let mut polls=serde_json::Map::new();
    for (i,order) in v2["sent"].as_array().unwrap().iter().enumerate() {
        polls.insert(format!("GET /v2/orders/OTX-{}",i+1),json!([common::scripted::ok(json!({"id":format!("OTX-{}",i+1),"status":"new","symbol":order["symbol"],"type":"market","side":"buy","notional":order["notional"],"qty":null,"filled_qty":"0","filled_avg_price":null,"limit_price":null}))]));
    }
    let script=PriceBarrier{transport:common::scripted::script(json!(polls)),entered:Rc::new(tokio::sync::Notify::new()),release:Rc::new(tokio::sync::Notify::new()),held:Rc::new(std::cell::Cell::new(true)),sent:Rc::new(std::cell::RefCell::new(vec![]))};
    let clock=TestClock::at("2026-09-10T12:00:30.123457Z");
    let paths=deltabadger::store::Paths::from_env(&|_|None,rust.path());
    let lock=deltabadger::lease::lock(&paths,deltabadger::engine::Clock::now(&*clock)).unwrap();
    deltabadger::store::test_support::migrate(&c).unwrap(); // as run/serve do before the engine starts
    let mut engine=deltabadger::engine::run::Engine::new(c,script.clone(),cipher,lock);
    deltabadger::engine::run::step(&mut engine,&*clock).await.unwrap();
    assert_eq!(script.sent.borrow().len(),2,"fresh start immediately buys both legs");
    for (got,want) in script.sent.borrow().iter().zip(v2["sent"].as_array().unwrap()) {
        assert_eq!(got["symbol"],want["symbol"]);
        let amount=|value:&Value|deltabadger::v2::BigDec::parse(&value.as_str().map(str::to_owned).unwrap_or_else(||value.to_string())).unwrap();
        assert_eq!(amount(&got["notional"]),amount(&want["notional"]),"fresh start exact contribution");
    }
    deltabadger::engine::run::step(&mut engine,&*clock).await.unwrap();
    assert_eq!(script.sent.borrow().len(),2,"fresh start never doubles at the same clock");
}
