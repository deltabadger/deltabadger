//! The wizard's two recorded oracles that are not pages: how 2.x judges a Kraken or Binance key (key_verdicts.json, every
//! case replayed through web::settings::key_check) and which callbacks 2.x runs when the wizard saves a bot
//! (bot_create_callbacks.json and index_create_callbacks.json, each one named in web::wizard::create::CALLBACKS and
//! web::wizard::index_create::CALLBACKS).
use deltabadger::venue::http::{HttpResponse, TransportError};
use deltabadger::web::settings::key_check::{self, Verdict};
use serde_json::{json, Value};

fn fixture(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn kind(key_type: &str) -> i64 { match key_type { "trading" => 0, "withdrawal" => 1, "read_only" => 2, other => panic!("key type {other}") } }

/// A recorded answer as this crate's transport hands it over.
fn answer(recorded: &Value) -> Result<HttpResponse, TransportError> {
    if recorded["timeout"] == true { return Err(TransportError::MaybeSent("Net::ReadTimeout".into())) }
    if recorded["refused"] == true { return Err(TransportError::NotSent("Connection refused".into())) }
    Ok(HttpResponse { status: recorded["status"].as_u64().unwrap() as u16, body: recorded["body"].as_str().unwrap().to_string() })
}

/// 2.x's verdict as `Verdict`: a Failure's text is only logged, so a failure is compared as one.
fn expected(verdict: &Value) -> Verdict {
    match verdict["kind"].as_str().unwrap() {
        "success" => match &verdict["data"] {
            Value::Bool(valid) => Verdict::Valid(*valid),
            data => Verdict::Permissions {
                missing: serde_json::from_value(data["missing_permissions"].clone()).unwrap(),
                forbidden: serde_json::from_value(data["forbidden_permissions"].clone()).unwrap(),
            },
        },
        "failure" => Verdict::Failure(String::new()),
        other => panic!("2.x raised on a key check ({other}): fix 2.x first, then re-record"),
    }
}

fn same(ours: &Verdict, theirs: &Verdict) -> bool {
    matches!((ours, theirs), (Verdict::Failure(_), Verdict::Failure(_))) || ours == theirs
}

#[test]
fn key_verdicts_replay_every_recorded_case() {
    let recorded = fixture("key_verdicts.json");
    let mut replayed = 0;
    for case in recorded["kraken"]["cases"].as_array().unwrap() {
        let (name, kind) = (case["case"].as_str().unwrap(), kind(case["key_type"].as_str().unwrap()));
        let ours = key_check::kraken_verdict(kind, &answer(&case["response"]));
        let theirs = expected(&case["verdict"]);
        assert!(same(&ours, &theirs), "kraken {} {name}: {ours:?}, 2.x {theirs:?}", case["key_type"]);
        // The request: a signed POST with its nonce only, the key in API-Key.
        let request = key_check::kraken_request(deltabadger::venue::kraken::URL);
        assert_eq!((request.method, request.url().host_str().unwrap(), request.path.as_str()),
                   (case["request"]["method"].as_str().unwrap(), case["request"]["host"].as_str().unwrap(), case["request"]["path"].as_str().unwrap()));
        assert_eq!((case["request"]["query"].clone(), case["request"]["form"].clone()), (json!({}), json!({})), "{name}: 2.x sent more than the nonce");
        let headers = deltabadger::venue::kraken::private_headers(&request.path, "nonce=1", "test-key", "dGVzdC1zZWNyZXQ=");
        assert!(headers.iter().any(|(name, value)| name == "API-Key" && json!(value) == case["request"]["key_header"]), "{name}: the key header");
        if let Some(messages) = case["permission_message"].as_object() {
            let Verdict::Permissions { missing, forbidden } = &ours else { panic!("{name}: a message without a permission problem") };
            for (locale, message) in messages {
                assert_eq!(json!(key_check::permission_message(locale, "kraken", "Kraken", kind, missing, forbidden)), *message, "kraken {name} {locale}");
            }
        } else {
            assert!(!matches!(ours, Verdict::Permissions { .. }), "{name}: 2.x named no permissions");
        }
        replayed += 1;
    }
    for case in recorded["binance"]["cases"].as_array().unwrap() {
        let (name, kind) = (case["case"].as_str().unwrap(), kind(case["key_type"].as_str().unwrap()));
        let reading = case["method"] == "get_read_api_key_validity";
        let ours = key_check::binance_verdict(kind, reading, &answer(&case["response"]), "https://api.binance.com/sapi/v1/account/apiRestrictions");
        let theirs = expected(&case["verdict"]);
        assert!(same(&ours, &theirs), "binance {} {} {name}: {ours:?}, 2.x {theirs:?}", case["key_type"], case["method"]);
        assert!(case.get("permission_message").is_none(), "{name}: Binance reports no permissions");
        let transport = deltabadger::venue::http::ScriptedTransport::default();
        let venue = deltabadger::venue::binance::BinanceVenue::new(transport, deltabadger::venue::binance::URL, "test-secret");
        let request = key_check::binance_request(&venue, chrono::Utc::now());
        let query: serde_json::Map<String, Value> = request.query.iter().filter(|(k, _)| !["signature", "timestamp"].contains(k)).map(|(k, v)| (k.to_string(), json!(v))).collect();
        assert_eq!((request.method, request.url().host_str().unwrap(), request.path.as_str(), Value::Object(query)),
                   (case["request"]["method"].as_str().unwrap(), case["request"]["host"].as_str().unwrap(), case["request"]["path"].as_str().unwrap(), case["request"]["query"].clone()));
        assert_eq!(case["request"]["key_header"], "test-key");
        replayed += 1;
    }
    let kucoin = &recorded["kucoin"];
    let listed = |name: &str| -> Vec<String> { serde_json::from_value(kucoin[name].clone()).unwrap() };
    assert_eq!(listed("rejected_codes"), key_check::KUCOIN_REJECTED);
    assert_eq!(listed("inconclusive_codes"), key_check::KUCOIN_INCONCLUSIVE);
    let invalid: Vec<String> = deltabadger::engine::venue_rules::KUCOIN.kinds.iter().find(|(k, _)| *k == "invalid_key").unwrap().1.iter().map(|s| s.to_string()).collect();
    assert_eq!(listed("invalid_key_errors"), invalid);
    for case in kucoin["cases"].as_array().unwrap() {
        let (name, kind) = (case["case"].as_str().unwrap(), kind(case["key_type"].as_str().unwrap()));
        let request = key_check::kucoin_request(deltabadger::venue::kucoin::URL, kind);
        let ours = if kind == 2 { key_check::kucoin_read_verdict(&answer(&case["response"]), request.method, request.url().as_str()) }
                   else { key_check::kucoin_verdict(kind, &answer(&case["response"]), request.method, request.url().as_str()) };
        // A reading key's balances #get_balances cannot walk raise in 2.x (the form answers 500, the queued job is discarded
        // and the key stays pending): no verdict, as an inconclusive answer.
        let raised = kind == 2 && case["verdict"]["kind"] == "raises";
        let theirs = if raised { Verdict::Failure(String::new()) } else { expected(&case["verdict"]) };
        assert!(same(&ours, &theirs), "kucoin {} {name}: {ours:?}, 2.x {theirs:?}", case["key_type"]);
        let query: serde_json::Map<String, Value> = request.query.iter().map(|(k, v)| (k.to_string(), json!(v))).collect();
        assert_eq!((request.method, request.url().host_str().unwrap(), request.path.as_str(), Value::Object(query), json!({})),
                   (case["request"]["method"].as_str().unwrap(), case["request"]["host"].as_str().unwrap(), case["request"]["path"].as_str().unwrap(),
                    case["request"]["query"].clone(), case["request"]["form"].clone()), "kucoin {name}");
        let headers = deltabadger::venue::kucoin::headers(&request, "test-key", "test-secret", "test-passphrase", 1);
        assert!(headers.iter().any(|(h, v)| h == "KC-API-KEY" && json!(v) == case["request"]["key_header"]), "kucoin {name}: the key header");
        replayed += 1;
    }
    // Gemini (plan VB B3): the cancel probe alone for a trading key, a balances read otherwise; the request's params are
    // the signed payload's (recorded as its form).
    let gemini = &recorded["gemini"];
    let invalid: Vec<String> = deltabadger::engine::venue_rules::GEMINI.kinds.iter().find(|(k, _)| *k == "invalid_key").unwrap().1.iter().map(|s| s.to_string()).collect();
    assert_eq!(serde_json::from_value::<Vec<String>>(gemini["invalid_key_errors"].clone()).unwrap(), invalid);
    for case in gemini["cases"].as_array().unwrap() {
        let (name, kind) = (case["case"].as_str().unwrap(), kind(case["key_type"].as_str().unwrap()));
        let request = key_check::gemini_request(deltabadger::venue::gemini::URL, kind);
        let url = request.url();
        let ours = if kind == 2 { key_check::gemini_read_verdict(&answer(&case["response"]), url.as_str()) }
                   else { key_check::gemini_verdict(kind, &answer(&case["response"]), url.as_str()) };
        // 2.x raises on balances #get_balances cannot walk (the key stays pending): no verdict, as an inconclusive answer. A
        // 200 that Faraday leaves unparsed (text/plain "OK") is a valid key to 2.x, which reads no `result: error` in it;
        // Rust sees no content type and reads a 2xx that is not JSON as no verdict (D-GEMINI-PLAIN-200: never valid on a
        // body Gemini does not send).
        let lenient = name == "plain_text_200" && kind != 2;
        let theirs = if case["verdict"]["kind"] == "raises" || lenient { Verdict::Failure(String::new()) } else { expected(&case["verdict"]) };
        if lenient { assert_eq!(case["verdict"]["data"], true, "gemini {name}: 2.x no longer accepts it: drop the listed divergence"); }
        assert!(same(&ours, &theirs), "gemini {} {name}: {ours:?}, 2.x {theirs:?}", case["key_type"]);
        assert_eq!((request.method, url.host_str().unwrap(), request.path.as_str(), json!({}), request.body.clone().unwrap()),
                   (case["request"]["method"].as_str().unwrap(), case["request"]["host"].as_str().unwrap(), case["request"]["path"].as_str().unwrap(),
                    case["request"]["query"].clone(), case["request"]["form"].clone()), "gemini {name}");
        let headers = deltabadger::venue::signers::gemini::headers("test-key", "test-secret", &request.path, &[], 1);
        assert!(headers.iter().any(|(h, v)| *h == "X-GEMINI-APIKEY" && json!(v) == case["request"]["key_header"]), "gemini {name}: the key header");
        replayed += 1;
    }
    // Binance.US (plan VB slice A2): the account read, then the cancel probe, each case's whole request sequence replayed
    // through the check itself over 2.x's recorded answers.
    let us = &recorded["binance_us"];
    assert_eq!(serde_json::from_value::<Vec<i64>>(us["invalid_key_codes"].clone()).unwrap(), key_check::BINANCE_INVALID_KEY);
    assert_eq!(json!({ "symbol": key_check::BINANCE_US_PROBE[0].1, "order_id": key_check::BINANCE_US_PROBE[1].1 }), us["trade_probe"]);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    for case in us["cases"].as_array().unwrap() {
        let (name, kind) = (case["case"].as_str().unwrap(), kind(case["key_type"].as_str().unwrap()));
        let reading = case["method"] == "get_read_api_key_validity";
        let answers: Vec<Value> = case["responses"].as_array().cloned().unwrap_or_else(|| vec![case["response"].clone()]);
        let sent: Vec<Value> = case["requests"].as_array().cloned().unwrap_or_else(|| vec![case["request"].clone()]);
        let reply = |a: &Value| if a["timeout"] == true { json!({ "network": "post_send", "message": "Net::ReadTimeout" }) }
                                else if a["refused"] == true { json!({ "network": "pre_send", "message": "Connection refused" }) }
                                else { json!({ "status": a["status"], "body": a["body"] }) };
        let mut script = serde_json::Map::new();
        for (request, answer) in sent.iter().zip(&answers) {
            script.insert(format!("{} {}", request["method"].as_str().unwrap(), request["path"].as_str().unwrap()), json!([reply(answer)]));
        }
        let transport = deltabadger::venue::http::ScriptedTransport::from_script(&Value::Object(script));
        let venue = deltabadger::venue::binance::BinanceVenue::new(transport.clone(), deltabadger::venue::binance::US_URL, "test-secret");
        let (_, ours) = rt.block_on(key_check::binance_us_check(&transport, &venue, kind, reading));
        let theirs = expected(&case["verdict"]);
        assert!(same(&ours, &theirs), "binance_us {} {} {name}: {ours:?}, 2.x {theirs:?}", case["key_type"], case["method"]);
        let ours_sent: Vec<Value> = transport.requests().iter().map(|r| {
            let query: serde_json::Map<String, Value> = r.query.iter().filter(|(k, _)| !["signature", "timestamp"].contains(k)).map(|(k, v)| (k.to_string(), json!(v))).collect();
            json!([r.method, r.url().host_str().unwrap(), r.path, query])
        }).collect();
        let theirs_sent: Vec<Value> = sent.iter().map(|r| json!([r["method"], r["host"], r["path"], r["query"]])).collect();
        assert_eq!(ours_sent, theirs_sent, "binance_us {} {} {name}: the request sequence", case["key_type"], case["method"]);
        assert!(sent.iter().all(|r| r["key_header"] == "test-key" && r["form"] == json!({})), "{name}");
        replayed += 1;
    }
    // Bitvavo (plan VB slice A3): the balance read, then (a key that is not a withdrawal key) the cancel probe, each case's
    // whole request sequence replayed through the check over 2.x's recorded answers. Listed divergence D-BITVAVO-KEY-TEXT:
    // a 2xx body that is no JSON passes 2.x's check when its content type is not JSON (Faraday leaves it a String, with no
    // errorCode); Rust's transport does not carry the content type and Bitvavo answers JSON, so Rust gives no verdict on it.
    let bv = &recorded["bitvavo"];
    assert_eq!((bv["refused_codes"].clone(), bv["not_found_code"].clone()), (json!(key_check::BITVAVO_REFUSED), json!(deltabadger::venue::bitvavo::ORDER_NOT_FOUND)));
    let (mut bitvavo, mut text_passes) = (0, 0);
    for case in bv["cases"].as_array().unwrap() {
        let (name, kind) = (case["case"].as_str().unwrap(), kind(case["key_type"].as_str().unwrap()));
        let answers: Vec<Value> = case["responses"].as_array().cloned().unwrap_or_else(|| vec![case["response"].clone()]);
        let sent: Vec<Value> = case["requests"].as_array().cloned().unwrap_or_else(|| vec![case["request"].clone()]);
        let reply = |a: &Value| if a["timeout"] == true { json!({ "network": "post_send", "message": "Net::ReadTimeout" }) }
                                else if a["refused"] == true { json!({ "network": "pre_send", "message": "Connection refused" }) }
                                else { json!({ "status": a["status"], "body": a["body"] }) };
        let mut script = serde_json::Map::new();
        for (request, answer) in sent.iter().zip(&answers) {
            script.insert(format!("{} {}", request["method"].as_str().unwrap(), request["path"].as_str().unwrap()), json!([reply(answer)]));
        }
        let transport = deltabadger::venue::http::ScriptedTransport::from_script(&Value::Object(script));
        let venue = deltabadger::venue::bitvavo::BitvavoVenue::new(transport.clone(), deltabadger::venue::bitvavo::URL);
        let (_, ours) = rt.block_on(key_check::bitvavo_check(&transport, &venue, kind));
        let theirs = expected(&case["verdict"]);
        let ours_sent: Vec<Value> = transport.requests().iter().map(|r| {
            let query: serde_json::Map<String, Value> = r.query.iter().map(|(k, v)| (k.to_string(), json!(v))).collect();
            json!([r.method, r.url().host_str().unwrap(), r.path, query])
        }).collect();
        let theirs_sent: Vec<Value> = sent.iter().map(|r| json!([r["method"], r["host"], r["path"], r["query"]])).collect();
        if name.contains("plain_text_200") {
            assert!(theirs == Verdict::Valid(true) && matches!(&ours, Verdict::Failure(t) if t == "OK"), "D-BITVAVO-KEY-TEXT {name}: {ours:?}, 2.x {theirs:?}");
            assert_eq!(ours_sent[..], theirs_sent[..ours_sent.len()], "{name}");
            text_passes += 1;
        } else {
            assert!(same(&ours, &theirs), "bitvavo {} {} {name}: {ours:?}, 2.x {theirs:?}", case["key_type"], case["method"]);
            assert_eq!(ours_sent, theirs_sent, "bitvavo {} {} {name}: the request sequence", case["key_type"], case["method"]);
        }
        assert!(sent.iter().all(|r| r["key_header"] == "test-key" && r["form"] == json!({})), "{name}");
        bitvavo += 1;
    }
    assert_eq!((bitvavo, text_passes), (214, 7), "a recorded Bitvavo case was added or dropped");
    replayed += bitvavo;
    // Bitget (plan VB slice A4): one request per key type (the cancel probe of order 0, the assets read, the balances read),
    // replayed through the check over 2.x's recorded answer. An answer 2.x raises on (a `msg` that is no String, balances
    // it cannot walk) leaves the key pending in 2.x (the job is discarded): no verdict here.
    let bg = &recorded["bitget"];
    assert_eq!((bg["order_not_found_codes"].clone(), bg["no_trade_codes"].clone()), (json!(key_check::BITGET_ORDER_NOT_FOUND), json!(key_check::BITGET_NO_TRADE)));
    let invalid: Vec<String> = deltabadger::engine::venue_rules::BITGET.kinds.iter().find(|(k, _)| *k == "invalid_key").unwrap().1.iter().map(|s| s.to_string()).collect();
    assert_eq!(serde_json::from_value::<Vec<String>>(bg["invalid_key_errors"].clone()).unwrap(), invalid);
    let mut bitget = 0;
    for case in bg["cases"].as_array().unwrap() {
        let (name, kind) = (case["case"].as_str().unwrap(), kind(case["key_type"].as_str().unwrap()));
        let a = &case["response"];
        let reply = if a["timeout"] == true { json!({ "network": "post_send", "message": "Net::ReadTimeout" }) }
                    else if a["refused"] == true { json!({ "network": "pre_send", "message": "Connection refused" }) }
                    else { json!({ "status": a["status"], "body": a["body"] }) };
        let sent = &case["request"];
        let script = json!({ format!("{} {}", sent["method"].as_str().unwrap(), sent["path"].as_str().unwrap()): [reply] });
        let transport = deltabadger::venue::http::ScriptedTransport::from_script(&script);
        let venue = deltabadger::venue::bitget::BitgetVenue::new(transport.clone(), deltabadger::venue::bitget::URL);
        let (_, ours) = rt.block_on(key_check::bitget_check(&transport, &venue, kind));
        let theirs = if case["verdict"]["kind"] == "raises" { Verdict::Failure(String::new()) } else { expected(&case["verdict"]) };
        assert!(same(&ours, &theirs), "bitget {} {} {name}: {ours:?}, 2.x {theirs:?}", case["key_type"], case["method"]);
        let r = &transport.requests()[0];
        let query: serde_json::Map<String, Value> = r.query.iter().map(|(k, v)| (k.to_string(), json!(v))).collect();
        assert_eq!((json!(r.method), json!(r.url().host_str().unwrap()), json!(r.path), Value::Object(query), r.body.clone().unwrap_or(json!({}))),
                   (sent["method"].clone(), sent["host"].clone(), sent["path"].clone(), sent["query"].clone(), sent["form"].clone()), "bitget {name}: the request");
        assert_eq!((transport.requests().len(), sent["key_header"].as_str()), (1, Some("test-key")), "{name}");
        bitget += 1;
    }
    assert_eq!(bitget, 122, "a recorded Bitget case was added or dropped");
    replayed += bitget;
    // MEXC (plan VB slice A5): the account read and its canTrade, then (a reading key's #get_read_api_key_validity) the deposit
    // history, each case's whole request sequence replayed through the check over 2.x's recorded answers.
    let mx = &recorded["mexc"];
    assert_eq!(mx["rejected_codes"], json!(key_check::MEXC_REJECTED));
    let invalid: Vec<String> = deltabadger::engine::venue_rules::MEXC.kinds.iter().find(|(k, _)| *k == "invalid_key").unwrap().1.iter().map(|s| s.to_string()).collect();
    assert_eq!(serde_json::from_value::<Vec<String>>(mx["invalid_key_errors"].clone()).unwrap(), invalid);
    let mut by_code = 0;
    let mut mexc = 0;
    for case in mx["cases"].as_array().unwrap() {
        let (name, kind) = (case["case"].as_str().unwrap(), kind(case["key_type"].as_str().unwrap()));
        let reading = case["method"] == "get_read_api_key_validity";
        let answers: Vec<Value> = case["responses"].as_array().cloned().unwrap_or_else(|| vec![case["response"].clone()]);
        let sent: Vec<Value> = case["requests"].as_array().cloned().unwrap_or_else(|| vec![case["request"].clone()]);
        let reply = |a: &Value| if a["timeout"] == true { json!({ "network": "post_send", "message": "Net::ReadTimeout" }) }
                                else if a["refused"] == true { json!({ "network": "pre_send", "message": "Connection refused" }) }
                                else { json!({ "status": a["status"], "body": a["body"] }) };
        let mut script = serde_json::Map::new();
        for (request, answer) in sent.iter().zip(&answers) {
            script.insert(format!("{} {}", request["method"].as_str().unwrap(), request["path"].as_str().unwrap()), json!([reply(answer)]));
        }
        let transport = deltabadger::venue::http::ScriptedTransport::from_script(&Value::Object(script));
        let venue = deltabadger::venue::mexc::MexcVenue::new(transport.clone(), deltabadger::venue::mexc::URL, "test-secret");
        let (_, ours) = rt.block_on(key_check::mexc_check(&transport, &venue, kind, reading));
        let theirs = expected(&case["verdict"]);
        // Listed divergence D-MEXC-KEY-TEXT (as Bitvavo's): a deposit history answered 2xx with a body that is no JSON passes
        // 2.x's reading check when its content type is not JSON (Faraday leaves it a String, with no code); Rust's transport
        // does not carry the content type and MEXC answers JSON, so Rust gives no verdict on it.
        // Divergence D-MEXC-CODE-NOT-TEXT (#710 slice 9, review r1 #1): the verdict comes from the status and the code, never
        // the message: 602 (a signature failure 2.x read as an invalid key by its words) is no verdict.
        if name.contains("signature 602") {
            assert!(theirs == Verdict::Valid(false) && matches!(&ours, Verdict::Failure(_)), "D-MEXC-CODE-NOT-TEXT {name}: {ours:?}, 2.x {theirs:?}");
            by_code += 1;
        } else if name.ends_with("deposits plain_text_200") {
            assert!(theirs == Verdict::Valid(true) && matches!(&ours, Verdict::Failure(t) if t == "OK"), "D-MEXC-KEY-TEXT {name}: {ours:?}, 2.x {theirs:?}");
            text_passes += 1;
        } else {
            assert!(same(&ours, &theirs), "mexc {} {} {name}: {ours:?}, 2.x {theirs:?}", case["key_type"], case["method"]);
        }
        let ours_sent: Vec<Value> = transport.requests().iter().map(|r| {
            let query: serde_json::Map<String, Value> = r.query.iter().filter(|(k, _)| !["signature", "timestamp"].contains(k)).map(|(k, v)| (k.to_string(), json!(v))).collect();
            json!([r.method, r.url().host_str().unwrap(), r.path, query])
        }).collect();
        let theirs_sent: Vec<Value> = sent.iter().map(|r| json!([r["method"], r["host"], r["path"], r["query"]])).collect();
        assert_eq!(ours_sent, theirs_sent, "mexc {} {} {name}: the request sequence", case["key_type"], case["method"]);
        assert!(sent.iter().all(|r| r["key_header"] == "test-key" && r["form"] == json!({})), "{name}");
        mexc += 1;
    }
    assert_eq!((mexc, text_passes - 7, by_code), (240, 4, 8), "a recorded MEXC case was added or dropped");
    replayed += mexc;
    // Hyperliquid (plan VB slice B1): one /info read per key type (userRole for the address a trading or withdrawal key's secret
    // signs as, none for a secret that is no key; the reading key's spotClearinghouseState), replayed through the check over
    // 2.x's recorded answer. An answer 2.x raises on leaves the key pending in 2.x: no verdict here. A 200 that Faraday
    // leaves unparsed (text/plain "OK") reads as no role (trading: invalid) or as no balances (reading: valid) to 2.x; Rust
    // sees no content type and reads a 2xx that is not JSON as no verdict (D-HL-PLAIN-200: never a verdict on a body
    // Hyperliquid does not send).
    let hl = &recorded["hyperliquid"];
    let invalid: Vec<String> = deltabadger::engine::venue_rules::HYPERLIQUID.kinds.iter().find(|(k, _)| *k == "invalid_key").unwrap().1.iter().map(|s| s.to_string()).collect();
    assert_eq!(serde_json::from_value::<Vec<String>>(hl["invalid_key_errors"].clone()).unwrap(), invalid);
    let secret = hl["secret"].as_str().unwrap();
    let signer = deltabadger::venue::signers::hyperliquid::address(&deltabadger::venue::signers::hyperliquid::signing_key(secret).unwrap());
    assert_eq!(json!(signer), hl["signer"], "the address the agent key signs as (Eth::Key#address)");
    let mut hyperliquid = 0;
    for case in hl["cases"].as_array().unwrap() {
        let (name, kind, key) = (case["case"].as_str().unwrap(), kind(case["key_type"].as_str().unwrap()), case["key"].as_str().unwrap());
        let sent: Vec<&Value> = case.get("request").into_iter().chain(case["requests"].as_array().into_iter().flatten()).filter(|r| !r.is_null()).collect();
        let answers: Vec<Value> = case.get("response").into_iter().cloned().chain(case["responses"].as_array().into_iter().flatten().cloned()).map(|a| {
            if a["timeout"] == true { json!({ "network": "post_send", "message": "Net::ReadTimeout" }) }
            else if a["refused"] == true { json!({ "network": "pre_send", "message": "Connection refused" }) }
            else { json!({ "status": a["status"], "body": a["body"] }) }
        }).collect();
        let script = if answers.is_empty() { json!({}) } else { json!({ "POST /info": answers }) };
        let transport = deltabadger::venue::http::ScriptedTransport::from_script(&script);
        let venue = deltabadger::venue::hyperliquid::HyperliquidVenue::new(transport.clone(), deltabadger::venue::hyperliquid::URL, key);
        let case_secret = if name == "secret is no key" { "not-a-private-key" } else { secret };
        let (_, ours) = rt.block_on(key_check::hyperliquid_check(&venue, &transport, key, case_secret, kind));
        let lenient = name == "plain_text_200";
        let theirs = if case["verdict"]["kind"] == "raises" || lenient { Verdict::Failure(String::new()) } else { expected(&case["verdict"]) };
        if lenient { assert_eq!(case["verdict"]["kind"], "success", "hyperliquid {name}: 2.x no longer reads it: drop the listed divergence"); }
        assert!(same(&ours, &theirs), "hyperliquid {} {name}: {ours:?}, 2.x {theirs:?}", case["key_type"]);
        let ours_sent: Vec<Value> = transport.requests().iter().map(|r| json!({ "method": r.method, "host": r.url().host_str().unwrap(), "path": r.path, "form": r.body })).collect();
        let theirs_sent: Vec<Value> = sent.iter().map(|r| json!({ "method": r["method"], "host": r["host"], "path": r["path"], "form": r["form"] })).collect();
        assert_eq!(ours_sent, theirs_sent, "hyperliquid {} {name}: the request", case["key_type"]);
        hyperliquid += 1;
    }
    assert_eq!(hyperliquid, 70, "a recorded Hyperliquid case was added or dropped");
    replayed += hyperliquid;
    let mut bybit = 0;
    for case in recorded["bybit"][ "cases"].as_array().unwrap() {
        let (name, kind) = (case["case"].as_str().unwrap(), kind(case["key_type"].as_str().unwrap()));
        let a = &case["response"];
        let reply = if a["timeout"] == true { json!({ "network": "post_send", "message": "Net::ReadTimeout" }) }
                    else if a["refused"] == true { json!({ "network": "pre_send", "message": "Connection refused" }) }
                    else { json!({ "status": a["status"], "body": a["body"] }) };
        let sent = &case["request"];
        let script = json!({ format!("{} {}", sent["method"].as_str().unwrap(), sent["path"].as_str().unwrap()): [reply] });
        let transport = deltabadger::venue::http::ScriptedTransport::from_script(&script);
        let venue = deltabadger::venue::bybit::BybitVenue::new(transport.clone(), deltabadger::venue::bybit::URL);
        let (_, ours) = rt.block_on(key_check::bybit_check(&transport, &venue, kind));
        let theirs = if case["verdict"]["kind"] == "raises" { Verdict::Failure(String::new()) } else { expected(&case["verdict"]) };
        assert!(same(&ours, &theirs), "bybit {} {} {name}: {ours:?}, 2.x {theirs:?}", case["key_type"], case["method"]);
        let r = &transport.requests()[0];
        let query: serde_json::Map<String, Value> = r.query.iter().map(|(k, v)| (k.to_string(), json!(v))).collect();
        assert_eq!((json!(r.method), json!(r.url().host_str().unwrap()), json!(r.path), Value::Object(query), r.body.clone().unwrap_or(json!({}))),
                   (sent["method"].clone(), sent["host"].clone(), sent["path"].clone(), sent["query"].clone(), sent["form"].clone()), "bybit {name}: the request");
        assert_eq!((transport.requests().len(), sent["key_header"].as_str()), (1, Some("test-key")), "{name}");
        bybit += 1;
    }
    assert_eq!(bybit, 108, "a recorded Bybit case was added or dropped");
    replayed += bybit;
    let bitrue_recorded = fixture("bitrue_key_verdicts.json");
    let mut bitrue = 0;
    for case in bitrue_recorded["bitrue"]["cases"].as_array().unwrap() {
        let (name, kind) = (case["case"].as_str().unwrap(), kind(case["key_type"].as_str().unwrap()));
        let reading = case["method"] == "get_read_api_key_validity";
        let a = &case["response"];
        let reply = if a["timeout"] == true { json!({"network":"post_send", "message":"Net::ReadTimeout"}) }
                    else if a["refused"] == true { json!({"network":"pre_send", "message":"Connection refused"}) }
                    else { json!({"status":a["status"],"body":a["body"]}) };
        let transport = deltabadger::venue::http::ScriptedTransport::from_script(&json!({"GET /api/v1/account":[reply]}));
        let venue = deltabadger::venue::bitrue::BitrueVenue::new(transport.clone(), deltabadger::venue::bitrue::URL, "test-secret");
        let (_, ours) = rt.block_on(key_check::bitrue_check(&transport, &venue, kind, reading));
        let theirs = if case["verdict"]["kind"] == "raises" { Verdict::Failure(String::new()) } else { expected(&case["verdict"]) };
        assert!(same(&ours, &theirs), "bitrue {} {name}: {ours:?}, 2.x {theirs:?}", case["key_type"]);
        let requests = transport.requests();
        assert_eq!(requests.len(), 1);
        let r = &requests[0];
        let query: serde_json::Map<String, Value> = r.query.iter().filter(|(k,_)| !["signature","timestamp"].contains(k)).map(|(k,v)| (k.to_string(),json!(v))).collect();
        assert_eq!(json!([r.method, r.url().host_str().unwrap(), r.path, query]), json!([case["request"]["method"],case["request"]["host"],case["request"]["path"],case["request"]["query"]]));
        bitrue += 1;
    }
    let bingx_recorded = fixture("bingx_key_verdicts.json");
    let mut bingx = 0;
    for case in bingx_recorded["bingx"]["cases"].as_array().unwrap() {
        let (name, kind) = (case["case"].as_str().unwrap(), kind(case["key_type"].as_str().unwrap()));
        let reading = case["method"] == "get_read_api_key_validity";
        let a = &case["response"];
        let reply = if a["timeout"] == true { json!({"network":"post_send", "message":"Net::ReadTimeout"}) }
                    else if a["refused"] == true { json!({"network":"pre_send", "message":"Connection refused"}) }
                    else { json!({"status":a["status"],"body":a["body"]}) };
        let transport = deltabadger::venue::http::ScriptedTransport::from_script(&json!({format!("{} {}",case["request"]["method"].as_str().unwrap(),case["request"]["path"].as_str().unwrap()):[reply]}));
        let venue = deltabadger::venue::bingx::BingxVenue::new(transport.clone(), deltabadger::venue::bingx::URL, "test-secret");
        let (_, ours) = rt.block_on(key_check::bingx_check(&transport, &venue, kind, reading));
        let theirs = if case["verdict"]["kind"] == "raises" { Verdict::Failure(String::new()) } else { expected(&case["verdict"]) };
        assert!(same(&ours, &theirs), "bingx {} {name}: {ours:?}, 2.x {theirs:?}", case["key_type"]);
        let requests = transport.requests();
        assert_eq!(requests.len(), 1);
        let r = &requests[0];
        let query: serde_json::Map<String, Value> = r.query.iter().filter(|(k,_)| !["signature","timestamp"].contains(k)).map(|(k,v)| (k.to_string(),json!(v))).collect();
        assert_eq!(json!([r.method, r.url().host_str().unwrap(), r.path, query]), json!([case["request"]["method"],case["request"]["host"],case["request"]["path"],case["request"]["query"]]));
        bingx += 1;
    }
    assert_eq!(bingx, 96, "BingX recorded key verdicts");
    replayed += bingx;
    assert_eq!(bitrue, 81, "Bitrue recorded key verdicts");
    replayed += bitrue;
    let mut coinbase = 0;
    for case in recorded["coinbase"]["cases"].as_array().unwrap() {
        let answers: Vec<Value> = case["responses"].as_array().cloned().unwrap_or_else(||vec![case["response"].clone()]);
        let sent: Vec<Value> = case["requests"].as_array().cloned().unwrap_or_else(||vec![case["request"].clone()]);
        let mut script=serde_json::Map::new();
        for (r,a) in sent.iter().zip(&answers) {
            let key=format!("{} {}",r["method"].as_str().unwrap(),r["path"].as_str().unwrap());
            script.entry(key).or_insert_with(||json!([])).as_array_mut().unwrap().push(json!({"status":a["status"],"body":a["body"]}));
        }
        let t=deltabadger::venue::http::ScriptedTransport::from_script(&Value::Object(script));
        let (_,ours)=rt.block_on(key_check::coinbase_check(&t,deltabadger::venue::coinbase::URL,kind(case["key_type"].as_str().unwrap()),std::time::Duration::ZERO));
        assert!(same(&ours,&expected(&case["verdict"])),"Coinbase {}: {ours:?}, 2.x {}",case["case"],case["verdict"]);
        let ours:Vec<Value>=t.requests().iter().map(|r|json!([r.method,r.url().host_str().unwrap(),r.path])).collect();
        let theirs:Vec<Value>=sent.iter().map(|r|json!([r["method"],r["host"],r["path"]])).collect();
        assert_eq!(ours,theirs,"Coinbase request sequence {}",case["case"]);
        coinbase+=1;
    }
    assert_eq!(coinbase,54+16+12,"Coinbase flags, retries and read-only sequences");
    replayed+=coinbase;
    assert_eq!(replayed, 578 + 84 + 212 + 214 + 122 + 240 + 70 + 108 + 81 + 82 + 96, "the combined venue key grid: 1,210 existing + 240 MEXC + 70 Hyperliquid + 108 Bybit + 81 Bitrue + 82 Coinbase + 96 BingX cases");
}

/// A recorded callback list against a port's table: the same callbacks, in 2.x's order, each handled.
fn assert_handled(fixture_name: &str, table: &[(&str, &str, &str, &str, &str)]) {
    let recorded = fixture(fixture_name);
    let mut theirs = vec![];
    for (chain, callbacks) in recorded["callbacks"].as_object().unwrap() {
        for callback in callbacks.as_array().unwrap() {
            let text = |list: &Value, prefix: &str| list.as_array().unwrap().iter().map(|c| format!("{prefix}{}", c.as_str().unwrap())).collect::<Vec<_>>();
            let conditions = [text(&callback["if"], ""), text(&callback["unless"], "unless ")].concat().join(" & ");
            theirs.push((chain.clone(), callback["kind"].as_str().unwrap().to_string(), callback["callback"].as_str().unwrap().to_string(), conditions));
        }
    }
    let ours: Vec<(String, String, String, String)> = table.iter()
        .map(|(chain, kind, callback, conditions, _)| (chain.to_string(), kind.to_string(), callback.to_string(), conditions.to_string())).collect();
    for (index, (a, b)) in theirs.iter().zip(&ours).enumerate() { assert_eq!(a, b, "{fixture_name} callback {index}: 2.x changed it; port it or name why it does nothing on create"); }
    assert_eq!(theirs.len(), ours.len(), "{fixture_name}: 2.x added or removed a callback");
    assert!(table.iter().all(|(.., handling)| handling.starts_with("ported") || handling.starts_with("no-op") || handling.starts_with("passes")));
}

#[test]
fn bot_create_callbacks_are_all_handled() {
    assert_handled("bot_create_callbacks.json", deltabadger::web::wizard::create::CALLBACKS);
}

#[test]
fn index_create_callbacks_are_all_handled() {
    assert_eq!(fixture("index_create_callbacks.json")["class"], "Bots::DcaIndex");
    assert_handled("index_create_callbacks.json", deltabadger::web::wizard::index_create::CALLBACKS);
}

/// The live key check of a Binance.US key, as the wizard and settings send it: the signed account read, then the probe, both
/// to the venue's host with the key in X-MBX-APIKEY; a read-only key is judged by the read alone.
#[tokio::test(flavor = "current_thread")]
async fn a_binance_us_key_is_checked_by_a_read_and_a_probe() {
    use wiremock::{matchers::{header, method, path}, Mock, MockServer, ResponseTemplate};
    use deltabadger::web::settings::validator::Validity;
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/api/v3/account")).and(header("X-MBX-APIKEY", "us-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "canTrade": true, "balances": [] }))).mount(&server).await;
    Mock::given(method("DELETE")).and(path("/api/v3/order")).and(header("X-MBX-APIKEY", "us-key"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({ "code": -2011, "msg": "Unknown order sent." }))).mount(&server).await;
    let credentials = deltabadger::crypto::Credentials { ibkr: None, okx_region: Default::default(), key: "us-key".into(), secret: "us-secret".into(), passphrase: None, redaction_values: vec![] };
    let base = server.uri();
    let check = |kind| key_check::check("Exchanges::BinanceUs", &base, deltabadger::venue::http::client(), &credentials, kind);
    assert!(matches!(check(0).await, Validity::Correct), "a trading key that reads and may trade");
    assert!(matches!(check(1).await, Validity::Incorrect), "a withdrawal key that may trade");
    assert!(matches!(check(2).await, Validity::Correct), "a reading key that reads");
    let sent: Vec<(String, String)> = server.received_requests().await.unwrap().iter().map(|r| (r.method.to_string(), r.url.path().to_string())).collect();
    let (read, probe) = (("GET".to_string(), "/api/v3/account".to_string()), ("DELETE".to_string(), "/api/v3/order".to_string()));
    assert_eq!(sent, [read.clone(), probe.clone(), read.clone(), probe, read]);
}

/// The live key check of a Bitvavo key, as the wizard and settings send it: the signed balance read, then the cancel probe
/// (240: past the permission check) for a trading key and a reading key alike, both signed with the key in
/// BITVAVO-ACCESS-KEY; a withdrawal key is judged by the read alone.
#[tokio::test(flavor = "current_thread")]
async fn a_bitvavo_key_is_checked_by_a_balance_read_and_a_probe() {
    use wiremock::{matchers::{header, header_exists, method, path, query_param}, Mock, MockServer, ResponseTemplate};
    use deltabadger::web::settings::validator::Validity;
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/v2/balance")).and(header("BITVAVO-ACCESS-KEY", "bv-key")).and(header_exists("BITVAVO-ACCESS-SIGNATURE"))
        .and(header("BITVAVO-ACCESS-WINDOW", "10000"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{ "symbol": "EUR", "available": "1", "inOrder": "0" }]))).mount(&server).await;
    Mock::given(method("DELETE")).and(path("/v2/order")).and(query_param("market", "BTC-EUR")).and(query_param("operatorId", "1")).and(header("BITVAVO-ACCESS-KEY", "bv-key"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({ "errorCode": 240, "error": "No order found." }))).mount(&server).await;
    let credentials = deltabadger::crypto::Credentials { ibkr: None, okx_region: Default::default(), key: "bv-key".into(), secret: "bv-secret".into(), passphrase: None, redaction_values: vec![] };
    let base = server.uri();
    let check = |kind| key_check::check("Exchanges::Bitvavo", &base, deltabadger::venue::http::client(), &credentials, kind);
    assert!(matches!(check(0).await, Validity::Correct), "a trading key that reads and may trade");
    assert!(matches!(check(1).await, Validity::Correct), "a withdrawal key that reads");
    assert!(matches!(check(2).await, Validity::Correct), "a reading key that reads and may trade (the ledger reads trades)");
    let sent: Vec<(String, String)> = server.received_requests().await.unwrap().iter().map(|r| (r.method.to_string(), r.url.path().to_string())).collect();
    let (read, probe) = (("GET".to_string(), "/v2/balance".to_string()), ("DELETE".to_string(), "/v2/order".to_string()));
    assert_eq!(sent, [read.clone(), probe.clone(), read.clone(), read, probe]);
}

/// The live key check of a Bitget key, as the wizard and settings send it: a trading key's signed cancel probe of order 0
/// (43001, order not found, past the permission gate), a withdrawal key's and a reading key's assets read, each signed with
/// the key in ACCESS-KEY and the passphrase as it is.
#[tokio::test(flavor = "current_thread")]
async fn a_bitget_key_is_checked_by_a_cancel_probe_or_an_assets_read() {
    use wiremock::{matchers::{body_json, header, header_exists, method, path}, Mock, MockServer, ResponseTemplate};
    use deltabadger::web::settings::validator::Validity;
    let server = MockServer::start().await;
    Mock::given(method("POST")).and(path("/api/v2/spot/trade/cancel-order")).and(header("ACCESS-KEY", "bg-key")).and(header("ACCESS-PASSPHRASE", "bg-pass"))
        .and(header_exists("ACCESS-SIGN")).and(header("locale", "en-US")).and(body_json(json!({ "symbol": "BTCUSDT", "orderId": "0" })))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({ "code": "43001", "msg": "订单不存在", "data": null }))).mount(&server).await;
    Mock::given(method("GET")).and(path("/api/v2/spot/account/assets")).and(header("ACCESS-KEY", "bg-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "code": "00000", "msg": "success", "data": [{ "coin": "USDT", "available": "1", "frozen": "0" }] })))
        .mount(&server).await;
    let credentials = deltabadger::crypto::Credentials { ibkr: None, okx_region: Default::default(), key: "bg-key".into(), secret: "bg-secret".into(), passphrase: Some("bg-pass".into()), redaction_values: vec![] };
    let base = server.uri();
    let check = |kind| key_check::check("Exchanges::Bitget", &base, deltabadger::venue::http::client(), &credentials, kind);
    assert!(matches!(check(0).await, Validity::Correct), "a trading key past the permission gate");
    assert!(matches!(check(1).await, Validity::Correct), "a withdrawal key that reads its assets");
    assert!(matches!(check(2).await, Validity::Correct), "a reading key that reads its balances");
    let sent: Vec<(String, String)> = server.received_requests().await.unwrap().iter().map(|r| (r.method.to_string(), r.url.path().to_string())).collect();
    let (probe, read) = (("POST".to_string(), "/api/v2/spot/trade/cancel-order".to_string()), ("GET".to_string(), "/api/v2/spot/account/assets".to_string()));
    assert_eq!(sent, [probe, read.clone(), read]);
}

/// The live key check of a MEXC key, as the wizard and settings send it: the signed account read (the key in X-MEXC-APIKEY)
/// whose canTrade decides a trading key; a withdrawal key passes on the read; a reading key then reads the deposit history.
#[tokio::test(flavor = "current_thread")]
async fn a_mexc_key_is_checked_by_its_account_and_a_reading_key_by_its_deposits_too() {
    use wiremock::{matchers::{header, method, path, query_param}, Mock, MockServer, ResponseTemplate};
    use deltabadger::web::settings::validator::Validity;
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/api/v3/account")).and(header("X-MEXC-APIKEY", "mx-key")).and(query_param("recvWindow", "5000"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "canTrade": false, "balances": [] }))).mount(&server).await;
    Mock::given(method("GET")).and(path("/api/v3/capital/deposit/hisrec")).and(query_param("limit", "1")).and(header("X-MEXC-APIKEY", "mx-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([]))).mount(&server).await;
    // D-MEXC-IDENTITY-READ (#710 slice 9): a key the check judges correct is read once more, signed, for its UID.
    Mock::given(method("GET")).and(path("/api/v3/uid")).and(header("X-MEXC-APIKEY", "mx-key")).and(query_param("recvWindow", "5000"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "uid": "209302839" }))).mount(&server).await;
    let credentials = deltabadger::crypto::Credentials { ibkr: None, okx_region: Default::default(), key: "mx-key".into(), secret: "mx-secret".into(), passphrase: None, redaction_values: vec![] };
    let base = server.uri();
    let check = |kind| key_check::check_identified("Exchanges::Mexc", &base, deltabadger::venue::http::client(), &credentials, kind);
    let uid = Some(deltabadger::identity::Observed::Read(deltabadger::identity::AccountId::parse("209302839").unwrap()));
    let (validity, observed) = check(0).await;
    assert!(matches!(validity, Validity::Incorrect) && observed.is_none(), "a trading key whose account cannot trade: no UID read");
    let (validity, observed) = check(1).await;
    assert!(matches!(validity, Validity::Correct) && observed == uid, "a withdrawal key that reads: {observed:?}");
    let (validity, observed) = check(2).await;
    assert!(matches!(validity, Validity::Correct) && observed == uid, "a reading key that reads the account and the deposits: {observed:?}");
    let sent: Vec<String> = server.received_requests().await.unwrap().iter().map(|r| r.url.path().to_string()).collect();
    assert_eq!(sent, ["/api/v3/account", "/api/v3/account", "/api/v3/uid", "/api/v3/account", "/api/v3/capital/deposit/hisrec", "/api/v3/uid"], "each correct check, then its one UID read");
}

/// D-MEXC-IDENTITY-READ: a check that comes to no verdict (a 503 account probe) or refuses the key (10072) sends no UID
/// read; only a refusal code is the key's answer.
#[tokio::test(flavor = "current_thread")]
async fn a_mexc_check_without_a_correct_verdict_sends_no_identity_read() {
    use wiremock::{matchers::{header, method, path}, Mock, MockServer, ResponseTemplate};
    use deltabadger::web::settings::validator::Validity;
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/api/v3/account")).and(header("X-MEXC-APIKEY", "mx-busy")).respond_with(ResponseTemplate::new(503)).mount(&server).await;
    Mock::given(method("GET")).and(path("/api/v3/account")).and(header("X-MEXC-APIKEY", "mx-bad"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({ "code": 10072, "msg": "Api key info invalid" }))).mount(&server).await;
    let base = server.uri();
    let check = |key: &str| {
        let credentials = deltabadger::crypto::Credentials { ibkr: None, okx_region: Default::default(), key: key.into(), secret: "mx-secret".into(), passphrase: None, redaction_values: vec![] };
        let base = base.clone();
        async move { key_check::check_identified("Exchanges::Mexc", &base, deltabadger::venue::http::client(), &credentials, 2).await }
    };
    let (validity, observed) = check("mx-busy").await;
    assert!(matches!(validity, Validity::Pending(_)) && observed.is_none(), "no verdict, nothing observed: {observed:?}");
    let (validity, observed) = check("mx-bad").await;
    assert!(matches!(validity, Validity::Incorrect), "an invalid key");
    assert_eq!(observed, Some(deltabadger::identity::Observed::Failed("http 400; code 10072".into())), "the refusal is the key's answer");
    let sent: Vec<String> = server.received_requests().await.unwrap().iter().map(|r| r.url.path().to_string()).collect();
    assert_eq!(sent, ["/api/v3/account", "/api/v3/account"], "no UID read");
}

#[tokio::test(flavor = "current_thread")]
async fn a_bybit_key_is_checked_by_a_cancel_probe_or_an_assets_read() {
    use wiremock::{matchers::{body_json, header, header_exists, method, path}, Mock, MockServer, ResponseTemplate};
    use deltabadger::web::settings::validator::Validity;
    let server = MockServer::start().await;
    Mock::given(method("POST")).and(path("/v5/order/cancel")).and(header("X-BAPI-API-KEY", "bg-key"))
        .and(header_exists("X-BAPI-SIGN")).and(header("X-BAPI-RECV-WINDOW", "5000")).and(body_json(json!({ "category":"spot", "symbol": "BTCUSDT", "orderId": "0" })))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({ "retCode":170213,"retMsg":"Order does not exist" }))).mount(&server).await;
    Mock::given(method("GET")).and(path("/v5/account/wallet-balance")).and(header("X-BAPI-API-KEY", "bg-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "retCode":0,"result":{"list":[{"coin":[{"coin":"USDT","walletBalance":"1"}]}]} })))
        .mount(&server).await;
    // D-BYBIT-IDENTITY-READ (#710 slice 9): a key the check judges correct is read once more, signed, for its UID.
    Mock::given(method("GET")).and(path("/v5/user/query-api")).and(header("X-BAPI-API-KEY", "bg-key")).and(header_exists("X-BAPI-SIGN"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "retCode":0,"retMsg":"","result":{"id":"13770661","apiKey":"bg-key","userID":24600000,"parentUid":"0"} })))
        .mount(&server).await;
    let credentials = deltabadger::crypto::Credentials { ibkr: None, okx_region: Default::default(), key: "bg-key".into(), secret: "bg-secret".into(), passphrase: Some("bg-pass".into()), redaction_values: vec![] };
    let base = server.uri();
    let check = |kind| key_check::check_identified("Exchanges::Bybit", &base, deltabadger::venue::http::client(), &credentials, kind);
    let uid = Some(deltabadger::identity::Observed::Read(deltabadger::identity::AccountId::parse("24600000").unwrap()));
    for (kind, why) in [(0, "a trading key past the permission gate"), (1, "a withdrawal key that reads its assets"), (2, "a reading key that reads its balances")] {
        let (validity, observed) = check(kind).await;
        assert!(matches!(validity, Validity::Correct) && observed == uid, "{why}: {observed:?}");
    }
    let sent: Vec<(String, String)> = server.received_requests().await.unwrap().iter().map(|r| (r.method.to_string(), r.url.path().to_string())).collect();
    let (probe, read) = (("POST".to_string(), "/v5/order/cancel".to_string()), ("GET".to_string(), "/v5/account/wallet-balance".to_string()));
    let identity = ("GET".to_string(), "/v5/user/query-api".to_string());
    assert_eq!(sent, [probe, identity.clone(), read.clone(), identity.clone(), read, identity], "each permission check, then its one UID read");
}

/// D-BYBIT-IDENTITY-READ: a check that comes to no verdict (10006, a rate limit) or refuses the key (10003) sends no UID
/// read; only a refusal code is the key's answer.
#[tokio::test(flavor = "current_thread")]
async fn a_bybit_check_without_a_correct_verdict_sends_no_identity_read() {
    use wiremock::{matchers::{header, method, path}, Mock, MockServer, ResponseTemplate};
    use deltabadger::web::settings::validator::Validity;
    let server = MockServer::start().await;
    for (key, code, message) in [("by-busy", 10006, "Too many visits!"), ("by-bad", 10003, "API key is invalid.")] {
        Mock::given(method("GET")).and(path("/v5/account/wallet-balance")).and(header("X-BAPI-API-KEY", key))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "retCode": code, "retMsg": message }))).mount(&server).await;
    }
    let base = server.uri();
    let check = |key: &str| {
        let credentials = deltabadger::crypto::Credentials { ibkr: None, okx_region: Default::default(), key: key.into(), secret: "by-secret".into(), passphrase: None, redaction_values: vec![] };
        let base = base.clone();
        async move { key_check::check_identified("Exchanges::Bybit", &base, deltabadger::venue::http::client(), &credentials, 2).await }
    };
    let (validity, observed) = check("by-busy").await;
    assert!(matches!(validity, Validity::Pending(_)) && observed.is_none(), "no verdict, nothing observed: {observed:?}");
    let (validity, observed) = check("by-bad").await;
    assert!(matches!(validity, Validity::Incorrect), "an invalid key");
    assert_eq!(observed, Some(deltabadger::identity::Observed::Failed("http 200; code 10003".into())), "the refusal is the key's answer");
    let sent: Vec<String> = server.received_requests().await.unwrap().iter().map(|r| r.url.path().to_string()).collect();
    assert_eq!(sent, ["/v5/account/wallet-balance", "/v5/account/wallet-balance"], "no UID read");
}

#[tokio::test]
async fn a_bitrue_key_uses_one_account_read_for_each_key_type() {
    use wiremock::{matchers::{header, method, path, query_param}, Mock, MockServer, ResponseTemplate};
    use deltabadger::web::settings::validator::Validity;
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/api/v1/account")).and(header("X-MBX-APIKEY", "br-key")).and(query_param("recvWindow", "5000"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "canTrade": false, "balances": [] }))).mount(&server).await;
    let credentials = deltabadger::crypto::Credentials { ibkr: None, okx_region: Default::default(), key: "br-key".into(), secret: "br-secret".into(), passphrase: None, redaction_values: vec![] };
    let base = server.uri();
    let check = |kind| key_check::check("Exchanges::Bitrue", &base, deltabadger::venue::http::client(), &credentials, kind);
    assert!(matches!(check(0).await, Validity::Incorrect));
    assert!(matches!(check(1).await, Validity::Correct));
    assert!(matches!(check(2).await, Validity::Correct));
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}

/// D-MEXC-5XX-NO-VERDICT: a 5xx or a 429 is no verdict whatever code its body carries (a refusal code 10072 or 700007), and
/// no UID read follows; a signature refusal echoing the key keeps its code (read before the scrub).
#[tokio::test(flavor = "current_thread")]
async fn a_mexc_5xx_or_429_is_no_verdict_whatever_its_code() {
    use wiremock::{matchers::{method, path}, Mock, MockServer, ResponseTemplate};
    use deltabadger::web::settings::validator::Validity;
    for (status, code, kind) in [(503, 10072, 0), (500, 700007, 2), (429, 10072, 1), (503, 0, 1)] {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/v3/account"))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({ "code": code, "msg": "Api key info invalid", "canTrade": true }))).mount(&server).await;
        Mock::given(method("GET")).and(path("/api/v3/uid")).respond_with(ResponseTemplate::new(200).set_body_json(json!({ "uid": "1" }))).mount(&server).await;
        let credentials = deltabadger::crypto::Credentials { ibkr: None, okx_region: Default::default(), key: "mx-key".into(), secret: "mx-secret".into(), passphrase: None, redaction_values: vec![] };
        let (validity, observed) = key_check::check_identified("Exchanges::Mexc", &server.uri(), deltabadger::venue::http::client(), &credentials, kind).await;
        assert!(matches!(validity, Validity::Pending(_)) && observed.is_none(), "{status} {code} kind {kind}: {observed:?}");
        assert!(server.received_requests().await.unwrap().iter().all(|r| r.url.path() != "/api/v3/uid"), "{status} {code}: no UID read");
    }
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/api/v3/account"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({ "code": 700002, "msg": "Signature for this request is not valid. mx-echo-key-123" }))).mount(&server).await;
    let credentials = deltabadger::crypto::Credentials { ibkr: None, okx_region: Default::default(), key: "mx-echo-key-123".into(), secret: "mx-secret".into(), passphrase: None, redaction_values: vec![] };
    let (_, observed) = key_check::check_identified("Exchanges::Mexc", &server.uri(), deltabadger::venue::http::client(), &credentials, 2).await;
    assert_eq!(observed, Some(deltabadger::identity::Observed::Failed("http 400; code 700002".into())));
}

/// Bybit review r1 #3 (D-BYBIT-5XX-NO-VERDICT): a 5xx or a 429 is no verdict whatever retCode its body carries: neither a
/// refusal code (10003) nor a pass code (170213, 0) makes it correct or incorrect, and no UID read follows.
#[tokio::test(flavor = "current_thread")]
async fn a_bybit_5xx_or_429_is_no_verdict_whatever_its_ret_code() {
    use wiremock::{matchers::{header, method, path}, Mock, MockServer, ResponseTemplate};
    use deltabadger::web::settings::validator::Validity;
    for (status, code, kind) in [(503, 10003, 0), (503, 170213, 0), (500, 0, 2), (429, 10003, 2), (503, 10003, 2)] {
        let server = MockServer::start().await;
        Mock::given(method("POST")).and(path("/v5/order/cancel")).respond_with(ResponseTemplate::new(status).set_body_json(json!({ "retCode": code, "retMsg": "API key is invalid." }))).mount(&server).await;
        Mock::given(method("GET")).and(path("/v5/account/wallet-balance"))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({ "retCode": code, "retMsg": "API key is invalid.", "result": {"list": [{"coin": []}]} }))).mount(&server).await;
        Mock::given(method("GET")).and(path("/v5/user/query-api")).and(header("X-BAPI-API-KEY", "by-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "retCode": 0, "result": {"userID": 1} }))).mount(&server).await;
        let credentials = deltabadger::crypto::Credentials { ibkr: None, okx_region: Default::default(), key: "by-key".into(), secret: "by-secret".into(), passphrase: None, redaction_values: vec![] };
        let (validity, observed) = key_check::check_identified("Exchanges::Bybit", &server.uri(), deltabadger::venue::http::client(), &credentials, kind).await;
        assert!(matches!(validity, Validity::Pending(_)) && observed.is_none(), "{status} {code} kind {kind}: no verdict, nothing observed: {observed:?}");
        assert!(server.received_requests().await.unwrap().iter().all(|r| r.url.path() != "/v5/user/query-api"), "{status} {code}: no UID read");
    }
}

/// Bybit review r1 #4: the probe's definite retCode is read before the transport scrubs a body that echoes the key: a
/// signature refusal (10004) naming the key is still the key's answer.
#[tokio::test(flavor = "current_thread")]
async fn a_bybit_refusal_echoing_the_key_keeps_its_code() {
    use wiremock::{matchers::{method, path}, Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/v5/account/wallet-balance"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "retCode": 10004, "retMsg": "error sign! origin_string[by-echo-key-123]" }))).mount(&server).await;
    let credentials = deltabadger::crypto::Credentials { ibkr: None, okx_region: Default::default(), key: "by-echo-key-123".into(), secret: "by-echo-secret".into(), passphrase: None, redaction_values: vec![] };
    let (_, observed) = key_check::check_identified("Exchanges::Bybit", &server.uri(), deltabadger::venue::http::client(), &credentials, 2).await;
    assert_eq!(observed, Some(deltabadger::identity::Observed::Failed("http 200; code 10004".into())));
}
