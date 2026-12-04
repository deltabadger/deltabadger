mod common;
use common::seed::{self, BotSpec};
use deltabadger::{engine::{amount, basket, model}, figures::{at::At, db, walk}, v2::BigDec};
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn cipher() -> &'static deltabadger::crypto::Cipher {
    static CIPHER: std::sync::OnceLock<deltabadger::crypto::Cipher> = std::sync::OnceLock::new();
    CIPHER.get_or_init(seed::cipher)
}
fn vectors() -> Value { serde_json::from_str(include_str!("fixtures/histories.json")).unwrap() }
fn now() -> DateTime<Utc> { "2026-01-05T12:00:00Z".parse().unwrap() }
fn stamp(offset: i64) -> String { deltabadger::codec::format_time(now() + Duration::seconds(offset)) }
fn build(case: &Value) -> (tempfile::TempDir, deltabadger::store::Opened, i64, BTreeMap<String, i64>) {
    let d=common::baseline_install();
    let o=deltabadger::store::open(&deltabadger::store::Paths::from_env(&|_|None,d.path())).unwrap();
    let s=seed::seed_alpaca(&o.primary,cipher());
    let pair = case["pair"].clone();
    let ids: BTreeMap<String, i64> = ["AAA", "BBB"].into_iter().map(|name| (name.into(), seed::add_alpaca_crypto(&o.primary, &s, name, &pair).0)).collect();
    let weights: Vec<(i64, f64)> = case["weights"].as_object().unwrap().iter().map(|(name, w)| (ids[name], w.as_f64().unwrap())).collect();
    let id = seed::insert_bot(&o.primary, &s, &BotSpec::weekly(100.0, &stamp(0)).weights(&weights));
    o.primary.execute("UPDATE bots SET settings_changed_at=?1 WHERE id=?2",rusqlite::params![stamp(0),id]).unwrap();
    for (n, r) in case["rows"].as_array().unwrap().iter().enumerate() {
        let status = match r[2].as_str().unwrap() {"closed"=>2,"cancelled"=>3,"abandoned"=>4,"open"=>1,"unknown"=>0,x=>panic!("{x}")};
        seed::insert_row(&o.primary,&s,id,ids[r[0].as_str().unwrap()], &json!({
            "external_id":format!("synthetic-{n}"),"external_status":status,"side":if r[1]=="sell" {1}else{0},
            "amount":r[3],"amount_exec":r[4],"quote_amount_exec":r[5],"quote_amount":if r.as_array().unwrap().len()>8 {r[8].clone()} else {r[5].clone()},"price":r[6],"created_at":stamp(r[7].as_i64().unwrap())
        }));
    }
    if case["limited"]==true {
        o.primary.execute("UPDATE bots SET settings=json_set(settings,'$.quote_amount_limited',json('true'),'$.quote_amount_limit',60),transient_data=json_set(transient_data,'$.quote_amount_limit_enabled_at',?1) WHERE id=?2",rusqlite::params![stamp(0),id]).unwrap();
    }
    if case["merged"]==true {
        o.primary.execute("UPDATE bots SET transient_data=json_set(transient_data,'$.merged_history_until_id',(SELECT max(id) FROM transactions WHERE bot_id=?1)) WHERE id=?1",[id]).unwrap();
    }
    // Slice L: a merge on a crypto venue whose `foreign` source traded elsewhere; its rows keep that venue's exchange_id.
    if let Some(venue)=case["venue"].as_str() {
        let class=match venue {"kraken"=>"Exchanges::Kraken","binance"=>"Exchanges::Binance","kucoin"=>"Exchanges::Kucoin",v=>panic!("{v}")};
        let other=if venue=="kraken" {"Exchanges::Binance"} else {"Exchanges::Kraken"};
        o.primary.execute("UPDATE exchanges SET type=?1 WHERE id=?2",rusqlite::params![class,s.exchange_id]).unwrap();
        o.primary.execute("INSERT INTO exchanges (type,name,created_at,updated_at) VALUES (?1,'Foreign','2026-01-01','2026-01-01')",[other]).unwrap();
        o.primary.execute("UPDATE transactions SET exchange_id=last_insert_rowid() WHERE bot_id=?1 AND base_asset_id=?2",rusqlite::params![id,ids[case["foreign"].as_str().unwrap()]]).unwrap();
    }
    // Plan B2: a Hyperliquid basket of tokenized stocks (every Hyperliquid bot is a limit bot).
    if let Some(category)=case["category"].as_str() {
        o.primary.execute("UPDATE exchanges SET type=?1, name='Hyperliquid' WHERE id=?2",rusqlite::params![case["exchange"].as_str().unwrap(),s.exchange_id]).unwrap();
        o.primary.execute("UPDATE assets SET category=?1 WHERE id IN (?2,?3)",rusqlite::params![category,ids["AAA"],ids["BBB"]]).unwrap();
    }
    if let Some(offset)=case["split_offset"].as_i64() {
        o.primary.execute("UPDATE assets SET category='Stock', instrument_type='stock' WHERE id IN (?1,?2)",[ids["AAA"],ids["BBB"]]).unwrap();
        o.primary.execute("INSERT INTO account_transactions (user_id,exchange_id,entry_type,base_currency,base_amount,transacted_at,raw_data,created_at,updated_at) VALUES (?1,?2,15,'AAA',5,?3,?4,?3,?3)",rusqlite::params![s.user_id,s.exchange_id,stamp(offset),json!({"corporate_action":"split","split_ratio":"2:1","qty":"-5","merged_activity_ids":["a","b"]}).to_string()]).unwrap();
    }
    (d,o,id,ids)
}

#[test]
fn history_decisions_match_the_recorded_oracle() {
    let v=vectors();
    assert_eq!(v["cases"].as_array().unwrap().len(),29);
    for case in v["cases"].as_array().unwrap() {
        let (_d,o,id,ids)=build(case);
        let c=&o.primary;
        let bot=model::load_bot(c,id).unwrap();
        let at=now()+Duration::seconds(1);
        let w=basket::walk(c,&bot,at).unwrap_or_else(|e|panic!("{}: {e:?}",case["name"]));
        let holdings:Value=ids.iter().map(|(name,id)|(name.clone(),json!(w.amounts.get(id).cloned().unwrap_or_else(BigDec::zero).to_s_f()))).collect();
        assert_eq!(holdings,case["normalized"]["holdings"],"{} holdings",case["name"]);
        let m=walk::metrics(c,&db::Subject::load(c,id).unwrap(),At::from_utc(at).unwrap()).unwrap_or_else(|e|panic!("{}: {e:?}",case["name"]));
        assert_eq!(m.total_quote_amount_invested.to_d().unwrap().to_s_f(),case["normalized"]["contributed"],"{} contributed",case["name"]);
        assert_eq!(m.rebalance_cash.to_d().unwrap().to_s_f(),case["normalized"]["cash"],"{} cash",case["name"]);
        let available=amount::quote_amount_available(c,&bot).unwrap();
        assert_eq!(available.as_ref().map(|v|json!(v.to_s_f())).unwrap_or(Value::Null),case["normalized"]["available"]);
        let pending=amount::pending_quote_amount(c,&bot,at.timestamp_micros()).unwrap();
        let pending=available.as_ref().map_or(pending.clone(),|cap|pending.min(cap.clone()));
        assert_eq!(pending.to_s_f(),case["normalized"]["pending"],"{} pending",case["name"]);
        basket::refresh_composition(c,&bot,at).unwrap().unwrap();
        let rules=deltabadger::engine::venue_rules::for_exchange(&model::exchange_type(c,&bot).unwrap()).unwrap();
        let priced:Vec<_>=basket::members(c,&bot,&[]).unwrap().into_iter().map(|member|{
            let price=amount::order_price(&bot,&member.ticker,&BigDec::from_i64(10),rules).unwrap();
            basket::Priced{member,reference:BigDec::from_i64(10),price}
        }).collect();
        let at_price=|base:&str|priced.iter().find(|p|p.member.ticker.base_symbol==base).unwrap().price.clone();
        let orders:Vec<_>=basket::split(&priced,&w.amounts,&basket::reserved(c,&bot).unwrap(),&pending).unwrap().into_iter().map(|leg|json!({"side":"buy","asset":leg.ticker.base_symbol,"amount":leg.quote.div(&at_price(&leg.ticker.base_symbol)).unwrap().to_s_f(),"quote":leg.quote.to_s_f()})).collect();
        assert_eq!(json!(orders),case["normalized"]["orders"],"{} orders",case["name"]);
        // Bot::Rebalancer#local_units: none of a category a split may restate (a Tokenized Stock), the net fills otherwise.
        let local:Value=ids.iter().map(|(name,asset)|(name.clone(),json!(deltabadger::engine::tick::local_units(c,&bot,*asset).unwrap().to_s_f()))).collect();
        assert_eq!(local,case["normalized"]["local_units"],"{} local_units",case["name"]);
        let decision=if pending.is_zero(){"skip_zero_pending"}else{"buy"};
        assert_eq!(decision,case["normalized"]["decision"]);
        let later=amount::pending_quote_amount(c,&bot,(at+Duration::weeks(1)).timestamp_micros()).unwrap();
        let later=available.map_or(later.clone(),|cap|later.min(cap));
        assert_eq!(later.to_s_f(),case["one_week_pending"],"{} later",case["name"]);
    }
}

#[test]
fn sells_and_merges_pass_check_and_the_write_guard() {
    use deltabadger::engine::eligibility;
    for case in vectors()["cases"].as_array().unwrap() {
        let (_d,o,id,_)=build(case);
        let report=eligibility::check_install(&o.primary).unwrap();
        assert!(report.problems.is_empty(),"{}: {:?}",case["name"],report.problems);
        assert!(report.unreadable.is_empty(),"{:?}",report.unreadable);
        assert_eq!(report.eligible,vec![id]);
        let tx=model::immediate(&o.primary).unwrap();
        tx.execute("UPDATE bots SET transient_data=json_set(transient_data,'$.unrelated','preserved') WHERE id=?1",[id]).unwrap();
        eligibility::guard(&tx,cipher(),Some(id)).unwrap();
        tx.commit().unwrap();
    }
}

#[test]
fn unknown_fill_value_refuses_check_and_rolls_back_a_guarded_write() {
    use deltabadger::engine::eligibility;
    let case=vectors()["cases"][0].clone();
    let (_d,o,id,_)=build(&case);
    for sql in [
        "UPDATE transactions SET price=NULL,quote_amount_exec=NULL WHERE side=1",
        "UPDATE transactions SET amount=NULL,amount_exec=NULL WHERE side=1",
        "UPDATE transactions SET amount_exec=0 WHERE side=1",
    ] {
        let tx=model::immediate(&o.primary).unwrap();
        tx.execute_batch(sql).unwrap();
        let report=eligibility::check_install(&tx).unwrap();
        assert_eq!(report.unreadable.len(),1,"{:?}",report.problems);
        assert_eq!(report.unreadable[0].0,id);
        assert!(matches!(eligibility::guard(&tx,cipher(),Some(id)),Err(eligibility::Refusal::Unreadable(_))));
        drop(tx);
        let row:(i64,i64)=o.primary.query_row("SELECT quote_amount_exec,amount_exec FROM transactions WHERE bot_id=?1 AND side=1",[id],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
        assert_eq!(row,(20,2));
    }
}

#[test]
fn deferred_classes_and_existing_refusals_still_roll_back() {
    use deltabadger::engine::eligibility;
    let (_d,o,id,_)=build(&vectors()["cases"][0]);
    for (sql,reason) in [
        ("UPDATE bots SET settings=json_set(settings,'$.future_price_drop_limited',json('true'))","future_price_drop_limited"),
        ("UPDATE bots SET settings=json_set(settings,'$.future_indicator_limited',json('true'))","future_indicator_limited"),
        ("UPDATE bots SET settings=json_set(settings,'$.direction','sideways')","direction \"sideways\""),
        // A halt with another blocker and an unreadable threshold still refuse.
        ("UPDATE bots SET settings=json_set(settings,'$.future_limited',1), transient_data=json_set(transient_data,'$.rebalance_pending',json('{\"phase\":\"ambiguous\"}'))","rebalance_pending in phase"),
        ("UPDATE bots SET settings=json_set(settings,'$.rebalance_enabled',json('true'),'$.rebalance_threshold',json('[1]'))","rebalance_threshold"),
        ("UPDATE bots SET settings=json_set(settings,'$.limit_ordered',json('true'),'$.limit_order_pcnt_distance','x')","limit_order_pcnt_distance is not a number"),
        ("UPDATE transactions SET external_id='imported_test',external_status=1 WHERE side=1","legacy imported row(s) left open"),
        ("UPDATE transactions SET base_asset_id=NULL WHERE side=1","without base_asset_id"),
        ("UPDATE transactions SET transaction_type='REBALANCE',external_status=4 WHERE side=1","abandoned REBALANCE"),
    ] {
        let tx=model::immediate(&o.primary).unwrap();
        tx.execute_batch(sql).unwrap();
        let report=eligibility::check_install(&tx).unwrap();
        assert!(report.problems.iter().any(|p|p.contains(reason)),"{reason}: {:?}",report.problems);
        let error=eligibility::guard(&tx,cipher(),Some(id)).unwrap_err();
        assert!(error.reason().contains(reason),"{reason}: {error:?}");
        drop(tx);
        assert!(eligibility::check_install(&o.primary).unwrap().problems.is_empty(),"{reason}: rollback");
    }
    // What 6b T8 lifted for an Alpaca basket: the rule, a swap pending in a phase this engine resumes (an empty hash is no
    // swap, 2.x's `present?`), and a settled REBALANCE row the walk books.
    for sql in [
        "UPDATE bots SET transient_data=json_set(transient_data,'$.liquidation_pending',json('{}'))",
        "UPDATE bots SET transient_data=json_set(transient_data,'$.redeploy_pending',json('{}'))",
        "UPDATE transactions SET transaction_type='REDEPLOY' WHERE side=0",
        "UPDATE transactions SET transaction_type='LIQUIDATION' WHERE side=1",
        "UPDATE transactions SET transaction_type='LIQUIDATION',external_status=1 WHERE side=1",
        "UPDATE transactions SET transaction_type='LIQUIDATION',external_status=4 WHERE side=1",
        "UPDATE bots SET settings=json_set(settings,'$.rebalance_enabled',json('true'))",
        "UPDATE bots SET transient_data=json_set(transient_data,'$.rebalance_pending',json('{}'))",
        // AUDIT #6: a readable inherited halt whose only blocker is the halt can be resolved here.
        "UPDATE bots SET transient_data=json_set(transient_data,'$.rebalance_pending',json('{\"phase\":\"ambiguous\"}'))",
        "UPDATE bots SET transient_data=json_set(transient_data,'$.rebalance_pending',json('{\"phase\":\"buying\",\"remaining_quote_amount\":\"10.0\"}'))",
        "UPDATE transactions SET transaction_type='REBALANCE' WHERE side=1",
    ] {
        let tx=model::immediate(&o.primary).unwrap();
        tx.execute_batch(sql).unwrap();
        let report=eligibility::check_install(&tx).unwrap();
        assert!(report.problems.is_empty(),"{sql}: {:?}",report.problems);
        eligibility::guard(&tx,cipher(),Some(id)).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
}

#[tokio::test(flavor="current_thread")]
async fn merged_histories_drive_real_ticks_without_early_or_duplicate_buys() {
    use common::scripted::{script,ok,venue};
    use deltabadger::engine::{eligibility,tick,FixedClock};
    for case in vectors()["cases"].as_array().unwrap().iter().filter(|c|c["name"]=="merge_before_start" || c["name"]=="merge_at_start") {
        let (_d,o,id,_)=build(case);
        assert!(eligibility::check_install(&o.primary).unwrap().problems.is_empty());
        let transport=script(json!({"GET /v1beta3/crypto/us/latest/quotes":[ok(json!({"quotes":{"AAA/USD":{"ap":10},"BBB/USD":{"ap":10}}}))]}));
        let clock=FixedClock(now()+Duration::seconds(1));
        tick::tick(&o.primary,&venue(&transport),id,&clock,&mut tick::Attempts::default()).await.unwrap();
        let posted:Vec<_>=transport.posted_orders().iter().map(|o|json!({"side":o["side"],"asset":o["symbol"].as_str().unwrap().trim_end_matches("/USD"),"quote":BigDec::parse(o["notional"].as_str().unwrap()).unwrap().to_s_f()})).collect();
        let want:Vec<_>=case["normalized"]["orders"].as_array().unwrap().iter().map(|o|json!({"side":o["side"],"asset":o["asset"],"quote":o["quote"]})).collect();
        assert_eq!(posted,want,"{} wire decisions",case["name"]);
        assert!(model::load_bot(&o.primary,id).unwrap().rust_placement().is_none());
    }
}

#[tokio::test(flavor="current_thread")]
async fn every_remaining_eligibility_branch_has_a_named_witness() {
    use deltabadger::engine::eligibility;
    let (_d,o,id,ids)=build(&vectors()["cases"][0]);
    o.primary.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
    let many: serde_json::Map<String,Value> = (0..101).map(|i|((10000+i).to_string(),json!(1.0/101.0))).collect();
    let dynamic = [
        (format!("UPDATE bots SET settings=json_set(settings,'$.allocations',json('{{\"{}\":0.5,\"0{}\":0.5}}'))",ids["AAA"],ids["AAA"]),"listed more than once"),
        (format!("UPDATE bots SET settings=json_set(settings,'$.allocations',json('{}'))",Value::Object(many)),"101 assets"),
        (format!("UPDATE bots SET settings=json_set(settings,'$.allocations',json('{{\"{}\":1.5,\"{}\":-0.5}}'))",ids["AAA"],ids["BBB"]),"a negative weight"),
    ];
    let fixed = [
        ("UPDATE bots SET type='Bots::Unsupported'","type Bots::Unsupported"),
        ("UPDATE bots SET settings=json_set(settings,'$.index_groups',json('[]'))","index_groups: none"),
        ("UPDATE bots SET settings=json_set(settings,'$.index_groups',json('[{\"index_type\":\"top\",\"num_coins\":3,\"allocation_flattening\":0}]'))","has a weight this build does not read"),
        ("UPDATE bots SET type='Bots::DcaSingleAsset'","a single-asset bot not converted"),
        ("UPDATE exchanges SET type='Exchanges::Ibkr'","a bot on an exchange other than Alpaca, Kraken, Binance, Binance.US, KuCoin, Bitvavo, Gemini, Bitget, MEXC, Hyperliquid, Bybit, Bitrue, Coinbase and BingX"),
        ("UPDATE bots SET settings=json_set(settings,'$.smart_intervaled',json('true'))","smart interval amount missing"),
        ("UPDATE bots SET settings=json_set(settings,'$.limit_ordered',json('true'),'$.limit_order_pcnt_distance','broken')","limit_order_pcnt_distance"),
        ("UPDATE bots SET started_at=NULL","started_at missing"),
        ("UPDATE bots SET settings=json_set(settings,'$.interval','bad')","interval"),
        ("UPDATE bots SET settings=json_set(settings,'$.quote_amount',0)","quote_amount"),
        ("DELETE FROM users","user not found"),
        ("UPDATE bots SET settings=json_set(settings,'$.quote_amount_limited',json('true'),'$.quote_amount_limit','bad')","quote_amount_limit"),
        ("UPDATE bots SET settings=json_set(settings,'$.quote_amount_limited',json('true')),transient_data=json_set(transient_data,'$.quote_amount_limit_enabled_at',json('{}'))","quote_amount_limit_enabled_at"),
        // Sell rows are no refusal since 6a (the walk reads them on every venue); a direction 2.x does not have still is.
        ("UPDATE bots SET settings=json_set(settings,'$.direction','sideways')","direction \"sideways\""),
        ("UPDATE bots SET settings=json_set(settings,'$.allocations',json('{\"bad\":1}'))","a weight this build does not read"),
        ("UPDATE bots SET settings=json_set(settings,'$.allocations',json('{}'))","allocations: none"),
        ("UPDATE bots SET settings=json_set(settings,'$.allocations',json('{\"123456\":0.5}'))","weights sum"),
        ("DELETE FROM tickers","no ticker for the asset"),
        ("UPDATE tickers SET base_decimals=-1","base_decimals -1"),
        ("UPDATE assets SET category='Unsupported' WHERE symbol='AAA'","asset category Unsupported"),
        ("UPDATE assets SET symbol='EUR' WHERE symbol='USD'","quote EUR"),
        ("INSERT INTO bot_index_assets (bot_id,asset_id,ticker_id,in_index,created_at,updated_at) SELECT id,999,1,1,'2026-01-01','2026-01-01' FROM bots","index assets present"),
        ("UPDATE bots SET type='Bots::DcaIndex'","configured deltabadger market-data provider"),
        ("UPDATE bots SET type='Bots::DcaIndex',settings=json_set(settings,'$.direction','selling'); UPDATE exchanges SET type='Exchanges::Kraken'","an index bot that sells"),
        ("UPDATE bots SET type='Bots::DcaIndex',settings=json_set(settings,'$.direction','selling')","an index bot that sells"),
        ("UPDATE bots SET type='Bots::DcaIndex'; UPDATE assets SET symbol='EUR' WHERE symbol='USD'","quote EUR"),
        ("UPDATE bots SET type='Bots::DcaIndex'","index_type"),
        ("UPDATE bots SET type='Bots::DcaIndex'","num_coins is not a positive integer"),
        ("UPDATE bots SET type='Bots::DcaIndex',settings=json_set(settings,'$.allocation_flattening',2)","allocation_flattening"),
    ];
    for (sql,reason) in dynamic.iter().map(|(sql,reason)|(sql.as_str(),*reason)).chain(fixed) {
        let tx=model::immediate(&o.primary).unwrap();
        tx.execute_batch(sql).unwrap();
        let bot=model::load_bot(&tx,id).expect("R9e: timestamp damage does not prevent loading");
        if reason=="quote_amount_limit_enabled_at" {
            let error=bot.quote_amount_limit_enabled_at_us().unwrap_err();
            assert!(error.contains(reason) && error.contains("unreadable stored timestamp"),"{error}");
            let report=eligibility::check_install(&tx).unwrap();
            assert_eq!(report.unreadable.len(),1,"{:?}",report.problems);
            assert_eq!(report.unreadable[0].0,id);
            assert!(report.unreadable[0].1.contains("Time(") && report.unreadable[0].1.contains("unreadable stored timestamp"));
            assert!(matches!(report.refusal(),Err(eligibility::Refusal::Unreadable(_))));
            assert!(matches!(eligibility::guard(&tx,cipher(),Some(id)),Err(eligibility::Refusal::Unreadable(_))));
            drop(tx);
            r9e_damaged_cap_tick_and_stop().await;
            continue;
        }
        let reasons=eligibility::bot_reasons(&tx,&bot).unwrap();
        assert!(reasons.iter().any(|r|r.contains(reason)),"{reason}: {reasons:?}");
    }
}

// The same damaged cap witness must reach real tick and STOP entrypoints. A valid-market
// control in merged_histories_drive_real_ticks_without_early_or_duplicate_buys trades $60/$40.
async fn r9e_damaged_cap_tick_and_stop() {
    use deltabadger::{engine::{eligibility,tick,FixedClock},web};
    use axum::{body::{Body,to_bytes},http::Request};
    use tower::ServiceExt;
    let (d,o,id,_)=build(&vectors()["cases"][0]);
    o.primary.execute("UPDATE bots SET settings=json_set(settings,'$.quote_amount_limited',json('true'),'$.quote_amount_limit',200),transient_data=json_set(transient_data,'$.quote_amount_limit_enabled_at',json('{}')) WHERE id=?1",[id]).unwrap();
    let bot=model::load_bot(&o.primary,id).unwrap();
    // Like the other web-action fixtures, authenticate a confirmed owner.
    o.primary.execute("UPDATE users SET confirmed_at=created_at WHERE id=?1",[bot.user_id]).unwrap();
    assert_eq!(bot.status,deltabadger::enums::BotStatus::Scheduled);
    let before=bot.transient.clone();
    let report=eligibility::check_install(&o.primary).unwrap();
    assert_eq!(report.unreadable.len(),1);
    let t=common::scripted::script(json!({"GET /v1beta3/crypto/us/latest/quotes":[common::scripted::ok(json!({"quotes":{"AAA/USD":{"ap":10},"BBB/USD":{"ap":10}}}))]}));
    let result=tick::tick(&o.primary,&common::scripted::venue(&t),id,&FixedClock(now()+Duration::seconds(1)),&mut Default::default()).await;
    assert!(matches!(result,Err(deltabadger::engine::EngineError::Data(ref e)) if e.contains("Time(") && e.contains("unreadable stored timestamp")),"{result:?}");
    assert!(t.posted_orders().is_empty());
    assert!(model::load_bot(&o.primary,id).unwrap().rust_placement().is_none());
    assert_eq!(eligibility::check_install(&o.primary).unwrap().unreadable,report.unreadable);
    let app=common::web::app(d.path(),"engine-test-secret",common::web::TestClock::at("2026-01-05T12:00:01Z"));
    let token=web::csrf::new_token();
    let session=web::session::SessionData{user:Some((bot.user_id,"x".into())),csrf:Some(token.clone()),..Default::default()};
    let cookie=web::session::seal(&app.keys.session,&session,app.now());
    let request=Request::builder().method("PATCH").uri(format!("/bots/{id}/stop")).header("host","localhost:3000").header("cookie",format!("{}={cookie}",web::session::COOKIE)).header("x-csrf-token",web::csrf::masked(&token)).header("content-type","application/json").header("accept","text/vnd.turbo-stream.html").body(Body::from("{}")).unwrap();
    let response=web::router(app).oneshot(request).await.unwrap();let status=response.status();
    let body=to_bytes(response.into_body(),1_000_000).await.unwrap();
    assert!(status.is_success(),"STOP {status}: {}",String::from_utf8_lossy(&body));
    let stopped=model::load_bot(&o.primary,id).unwrap();
    assert_eq!(stopped.status,deltabadger::enums::BotStatus::Stopped);
    let mut expected=before;
    expected["run_generation"]=json!(1);
    assert_eq!(stopped.transient,expected,"STOP preserves timestamp evidence while advancing generation");
    assert_eq!(eligibility::check_install(&o.primary).unwrap().unreadable,report.unreadable);
}

/// D-REBALANCE-REALISES: every rebalance sale releases cost and leaves the rest cut at 18 places, so a holding swapped
/// out and back a thousand times keeps a short cost, and the engine walk, the figures walk and the rebalance valuation
/// stay within their arithmetic budget, before and after an unpriced liquidation of all of it.
#[tokio::test(flavor = "current_thread")]
async fn a_thousand_swaps_keep_the_walks_within_budget() {
    let (_d, o, s) = common::install_alpaca();
    let c = &o.primary;
    let (b, _) = seed::add_eth_sol(c, &s);
    let id = seed::insert_bot(c, &s, &BotSpec::weekly(60.0, "2026-09-01 10:00:00").weights(&[(s.btc, 0.5), (b, 0.5)]));
    let start: DateTime<Utc> = "2026-09-01T10:00:00Z".parse().unwrap();
    let mut n = 0;
    let mut row = |asset: i64, sell: bool, kind: &str, amount: &str, quote: Option<&str>| {
        n += 1;
        let at = (start + Duration::seconds(n)).format("%Y-%m-%d %H:%M:%S").to_string();
        let mut r = json!({ "external_status": 2, "external_id": format!("O-{n}"), "side": i64::from(sell), "price": "1.7", "amount": amount, "amount_exec": amount, "created_at": at });
        if let Some(q) = quote { r["quote_amount"] = json!(q); r["quote_amount_exec"] = json!(q); }
        let tx = seed::insert_row(c, &s, id, asset, &r);
        c.execute("UPDATE transactions SET transaction_type = ?1 WHERE id = ?2", rusqlite::params![kind, tx]).unwrap();
    };
    row(s.btc, false, "REGULAR", "3", Some("3"));
    for _ in 0..1000 {
        row(s.btc, true, "REBALANCE", "0.7", Some("1.3"));
        row(b, false, "REBALANCE", "0.7", Some("1.3"));
        row(b, true, "REBALANCE", "0.7", Some("1.1"));
        row(s.btc, false, "REBALANCE", "0.7", Some("1.1"));
    }
    let bot = model::load_bot(c, id).unwrap();
    let at = start + Duration::days(1);
    basket::refresh_composition(c, &bot, at).unwrap().unwrap();
    // The rebalance valuation at scripted prices: the walk, then each member's value and target.
    let transport = common::scripted::script(json!({}));
    let venue = common::scripted::venue(&transport);
    let valued = || async {
        let (_, entries) = deltabadger::engine::rebalance::value(c, &venue, &bot, at, &[]).await.unwrap()
            .unwrap_or_else(|_| panic!("the rebalance valuation failed"));
        let entries = entries.expect("the composition is valued");
        entries.iter().map(|e| (e.asset_id, e.amount.to_s_f(), e.value.to_s_f(), e.target.to_s_f())).collect::<Vec<_>>()
    };
    let figures = || walk::metrics(c, &db::Subject::load(c, id).unwrap(), At::from_utc(at).unwrap()).unwrap();
    let m = figures();
    let (_, a) = m.asset_breakdown.iter().find(|(_, h)| !h.amount.is_zero() && h.amount.to_d().unwrap().to_s_f() == "3.0").unwrap();
    let cost = a.quote_invested.to_d().unwrap().to_s_f();
    assert!(cost.split('.').nth(1).unwrap().len() <= 18, "the cost stays short: {cost}");
    assert!(!m.realised_pnl.is_zero());
    assert_eq!(basket::walk(c, &bot, at).unwrap().amounts[&s.btc].to_s_f(), "3.0");
    let pair = |btc: &str, value: &str| vec![(s.btc, btc.to_string(), value.to_string(), "0.5".to_string()), (b, "0.0".into(), "0.0".into(), "0.5".into())];
    assert_eq!(valued().await, pair("3.0", "192000.0"), "valued at 64000 a unit, half and half");
    row(s.btc, true, "LIQUIDATION", "3", None);
    let m = figures();
    assert!(m.estimated_proceeds.is_positive());
    assert!(basket::walk(c, &bot, at).unwrap().amounts[&s.btc].is_zero());
    assert_eq!(valued().await, pair("0.0", "0.0"), "nothing left to value, the targets stand");
}
