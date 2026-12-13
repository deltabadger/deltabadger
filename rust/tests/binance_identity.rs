//! A12 classification and live guarded identity writes against recorded 2.x inputs.
use deltabadger::sync::binance_identity::{classify, Candidate, Context, Decision, Event, Source};
use serde_json::{json, Value};
mod common;

fn raw() -> Value {
    json!({"id":"d1","txId":"hash","coin":"BTC","network":"BTC","address":"addr","addressTag":"",
        "amount":"1.00","insertTime":1786960800000_i64,"applyTime":"2026-08-17 10:00:00","transactionFee":"0.01",
        "asset":"BTC","time":1786960800000_i64,"projectId":"p1","productId":"p1","type":"BONUS","positionId":"pos1",
        "purchaseId":"buy1","redeemId":"redeem1","rewards":"1","purchaseAmount":"1","principal":"1",
        "transId":"detail","fromAsset":"BTC","transferedAmount":"0.1","serviceChargeAmount":"0.01"})
}
fn event(source: Source, raw: &Value) -> Event {
    Event::read(source, raw, Context { parent: Some("parent1"), requested_type: Some("BONUS"), occurred_ms:Some(1786960800000) }).unwrap()
}
fn stored(event: Event) -> Candidate { Candidate { row_id: 7, event: Some(event), legacy_id: true } }

#[test]
fn incomplete_historical_reward_identity_is_uncertain() {
    for (source, discriminator) in [(Source::LockedReward, "positionId"), (Source::FlexibleReward, "projectId")] {
        let current = event(source, &raw());
        for missing in [None, Some(Value::Null), Some(json!(""))] {
            let mut historical = raw();
            historical.as_object_mut().unwrap().remove(discriminator);
            // A flexible reward without projectId reads productId: neither leaves it keyless.
            if source == Source::FlexibleReward { historical.as_object_mut().unwrap().remove("productId"); }
            if let Some(value) = missing { historical[discriminator] = value; }
            let prior = event(source, &historical);
            assert!(prior.key().is_none());
            assert_eq!(classify(std::slice::from_ref(&current), &[stored(prior.clone())]), [Decision::Unresolved]);
            for (field, value) in [("asset", json!("ETH")), ("time", json!(1786960800001_i64))] {
                let mut distinct = raw(); distinct[field] = value;
                assert_eq!(classify(&[event(source, &distinct)], &[stored(prior.clone())]), [Decision::Missing], "known {field} differs");
            }
            assert_eq!(classify(&[prior.clone(), current.clone()], &[]), [Decision::Unresolved; 2]);
            assert_eq!(classify(&[current.clone(), prior.clone()], &[]), [Decision::Unresolved; 2]);
            assert_eq!(classify(&[prior], &[stored(current.clone())]), [Decision::Unresolved]);
        }
        let mut different = raw(); different[discriminator] = json!("other");
        assert_eq!(classify(&[event(source, &different)], &[stored(current.clone())]), [Decision::Missing]);
        let mut less_payload = raw(); less_payload.as_object_mut().unwrap().remove("principal");
        assert_eq!(classify(&[current], &[stored(event(source, &less_payload))]), [Decision::Unresolved]);
    }
}

#[test]
fn keyless_historical_corrections_are_still_conflicts() {
    for (source, id, amount) in [(Source::LockedReward, "positionId", "rewards"),
        (Source::FlexibleReward, "projectId", "rewards"), (Source::Deposit, "id", "amount"),
        (Source::Withdrawal, "id", "transactionFee")] {
        let mut historical = raw(); historical.as_object_mut().unwrap().remove(id);
        let prior = event(source, &historical);
        let mut correction = raw(); correction[amount] = json!("2");
        let current = event(source, &correction);
        assert_eq!(classify(std::slice::from_ref(&current), &[stored(prior.clone())]), [Decision::Conflict], "{source:?}");
        assert_eq!(classify(&[prior.clone(), current.clone()], &[]), [Decision::Conflict; 2]);
        assert_eq!(classify(&[current, prior], &[]), [Decision::Conflict; 2]);
    }
}

#[test]
fn earn_response_models_use_source_specific_product_evidence() {
    for (source, id, product) in [(Source::FlexibleSubscription, "purchaseId", "productId"),
        (Source::FlexibleRedemption, "redeemId", "projectId"),
        (Source::LockedSubscription, "purchaseId", "projectId"),
        (Source::LockedRedemption, "redeemId", "positionId")] {
        let mut raw = json!({"asset":"BTC", "amount":"1", "time":1786960800000_i64});
        raw[id] = json!(123); raw[product] = json!("p1");
        if source == Source::LockedSubscription { raw["positionId"] = json!(456); }
        let a = event(source, &raw);
        assert_eq!(classify(std::slice::from_ref(&a), &[]), [Decision::Missing]);
        assert_eq!(classify(std::slice::from_ref(&a), &[stored(a.clone())]), [Decision::Existing(7)]);
        let mut changed = raw.clone(); changed[product] = json!("p2");
        assert_eq!(classify(&[event(source, &changed)], &[stored(a.clone())]), [Decision::Conflict]);
        if source == Source::LockedSubscription {
            let mut historical = raw.clone(); historical.as_object_mut().unwrap().remove("positionId");
            assert_eq!(classify(std::slice::from_ref(&a), &[stored(event(source, &historical))]), [Decision::Unresolved]);
            let mut changed = raw.clone(); changed["positionId"] = json!(789);
            assert_eq!(classify(&[event(source, &changed)], &[stored(a.clone())]), [Decision::Conflict]);
        }
        let mut keyless = raw.clone(); keyless.as_object_mut().unwrap().remove(id);
        let mut correction = raw.clone(); correction["amount"] = json!("2");
        assert_eq!(classify(&[event(source, &correction)], &[stored(event(source, &keyless))]), [Decision::Conflict]);
        // A flexible redemption may name its product by productId (Binance's rows do): tested below.
        for unrelated in ["productId", "projectId", "positionId"].into_iter().filter(|f| *f != product && !(source == Source::FlexibleRedemption && *f == "productId")) {
            let mut incomplete = raw.clone(); incomplete.as_object_mut().unwrap().remove(product);
            incomplete[unrelated] = json!("p1");
            assert!(Event::read(source, &incomplete, Context::default()).is_err(), "{source:?} cannot substitute {unrelated}");
        }
    }
}

#[test]
fn incoming_dust_pair_requires_agreeing_economics_and_time() {
    let out = event(Source::DustOut, &raw());
    for field in ["amount", "transferedAmount", "serviceChargeAmount", "occurred_ms"] {
        let mut changed = raw();
        let at = if field == "occurred_ms" { 1786960800001 } else { changed[field] = json!("2"); 1786960800000 };
        let inn = Event::read(Source::DustIn, &changed, Context { parent: Some("parent1"), occurred_ms: Some(at), ..Context::default() }).unwrap();
        assert_eq!(out.pair_key(), inn.pair_key());
        for pair in [vec![out.clone(), inn.clone()], vec![inn.clone(), out.clone()]] {
            assert_eq!(classify(&pair, &[]), [Decision::Unresolved; 2], "{field}");
            assert_eq!(classify(&pair, &[stored(out.clone()), stored(inn.clone())]), [Decision::Unresolved; 2], "{field}");
        }
    }
    let mut formatted = raw();
    formatted["amount"] = json!("1.000"); formatted["transferedAmount"] = json!("0.100"); formatted["serviceChargeAmount"] = json!("1e-2");
    assert_eq!(classify(&[out, event(Source::DustIn, &formatted)], &[]), [Decision::Missing; 2]);
}

#[test]
fn capital_ids_separate_sources_coins_networks_and_us_without_changing_payloads() {
    for source in [Source::Deposit, Source::Withdrawal] {
        let a = event(source, &raw());
        for (coin, network) in [("BTC", "BTC"), ("ETH", "ETH")] {
            let mut b = raw(); b["id"] = json!("d2"); b["coin"] = json!(coin); b["network"] = json!(network);
            let b = event(source, &b);
            assert_ne!(a.key(), b.key());
            for batch in [vec![a.clone(), b.clone()], vec![b.clone(), a.clone()]] {
                assert_eq!(classify(&batch, &[stored(a.clone())]), batch.iter().map(|e| if e.key()==a.key() { Decision::Existing(7) } else { Decision::Missing }).collect::<Vec<_>>());
            }
            assert_eq!(classify(&[b.clone(), b.clone()], &[stored(b)]), [Decision::Existing(7); 2]);
        }
    }
    assert_ne!(event(Source::Deposit, &raw()).key(), event(Source::Withdrawal, &raw()).key());
}

#[test]
fn rewards_and_earn_use_discriminators_and_refuse_corrections_or_indistinguishable_events() {
    for (source, field) in [(Source::FlexibleReward,"projectId"), (Source::LockedReward,"positionId"),
        (Source::FlexibleSubscription,"purchaseId"), (Source::LockedSubscription,"purchaseId"),
        (Source::FlexibleRedemption,"redeemId"), (Source::LockedRedemption,"redeemId")] {
        let a = event(source, &raw()); let mut b = raw(); b[field] = json!("different");
        assert_ne!(a.key(), event(source, &b).key());
        b = raw(); b["amount"] = json!("2"); b["rewards"] = json!("2"); b["purchaseAmount"] = json!("2");
        assert_eq!(a.key(), event(source, &b).key(), "amount cannot mint an identity");
        assert_eq!(classify(&[event(source,&b)], &[stored(a.clone())]), [Decision::Conflict]);
        if matches!(source, Source::FlexibleReward | Source::LockedReward) {
            let mut formatted=raw();formatted["rewards"]=json!("1.000");formatted["time"]=json!("01786960800000");
            assert_eq!(classify(&[event(source,&formatted)], &[stored(a.clone())]),[Decision::Existing(7)]);
            let mut changed=raw();changed["principal"]=json!("2");
            assert_eq!(classify(&[event(source,&changed)], &[stored(a.clone())]),[Decision::Conflict],"same reward tuple with changed payload");
            assert_eq!(classify(&[a.clone(),a], &[]), [Decision::Unresolved; 2]);
        }
    }
    let mut b=raw(); b["type"]=json!("REALTIME");
    assert!(Event::read(Source::FlexibleReward,&b,Context {parent:None,requested_type:Some("BONUS"),..Context::default()}).is_err());
    let realtime=Event::read(Source::FlexibleReward,&b,Context {parent:None,requested_type:Some("REALTIME"),..Context::default()}).unwrap();
    assert_ne!(realtime.key(),event(Source::FlexibleReward,&raw()).key());
    let mut fallback=raw(); fallback.as_object_mut().unwrap().remove("purchaseId");
    let a=event(Source::FlexibleSubscription,&fallback);
    assert!(a.key().is_none());
    assert_eq!(classify(std::slice::from_ref(&a), &[]),[Decision::Unresolved]);
    assert_eq!(classify(std::slice::from_ref(&a), &[stored(a.clone())]),[Decision::Existing(7)]);
    for field in ["asset","productId"] { let mut other=fallback.clone(); other[field]=json!("other");
        assert_eq!(classify(&[event(Source::FlexibleSubscription,&other)], &[stored(a.clone())]),[Decision::Unresolved]); }
}

#[test]
fn dust_retains_parent_context_and_requires_whole_unambiguous_pairs() {
    let out=event(Source::DustOut,&raw()); let inn=event(Source::DustIn,&raw());
    assert_ne!(out.key(),inn.key()); assert_eq!(out.pair_key(),inn.pair_key()); assert_eq!(out.group_id(),inn.group_id());
    for (parent,asset) in [("parent1","ETH"),("parent2","BTC")] {
        let mut r=raw(); r["fromAsset"]=json!(asset);
        let sibling=Event::read(Source::DustOut,&r,Context {parent:Some(parent),requested_type:None,occurred_ms:Some(1786960800000)}).unwrap();
        assert_ne!(out.key(),sibling.key()); assert_ne!(out.group_id(),sibling.group_id());
    }
    assert!(out.sibling_id().unwrap().starts_with("dust-a12-v1-"));
    assert!(out.sibling_id().unwrap().ends_with("-out"));
    assert_eq!(classify(&[out.clone(),inn.clone()],&[stored(out.clone())]),[Decision::Unresolved;2]);
    assert_eq!(classify(&[out.clone(),inn.clone()],&[]),[Decision::Missing;2]);
    assert_eq!(classify(std::slice::from_ref(&out),&[]),[Decision::Unresolved]);
    let old=[stored(out.clone()), Candidate {row_id:8,event:Some(inn.clone()),legacy_id:true}];
    assert_eq!(classify(&[out,inn],&old),[Decision::Existing(7),Decision::Existing(8)]);
    assert!(Event::read(Source::DustOut,&raw(),Context {occurred_ms:Some(1786960800000),..Context::default()}).unwrap().key().is_none());
}

#[test]
fn missing_malformed_ambiguous_nil_id_and_deleted_candidates_never_authorize_insertion() {
    let a=event(Source::Deposit,&raw());
    for candidates in [vec![stored(a.clone()),stored(a.clone())], vec![Candidate {row_id:7,event:None,legacy_id:true}],
        vec![Candidate {row_id:7,event:Some(a.clone()),legacy_id:false}]] {
        assert_eq!(classify(std::slice::from_ref(&a),&candidates),[Decision::Unresolved]);
    }
    for field in ["id","amount","insertTime"] {
        let mut bad=raw(); bad.as_object_mut().unwrap().remove(field);
        if let Ok(e)=Event::read(Source::Deposit,&bad,Context::default()) {assert_eq!(classify(&[e],&[]),[Decision::Unresolved]);}
    }
    for value in [json!("NaN"),json!({}),json!("1x")] { let mut bad=raw(); bad["amount"]=value;
        assert!(Event::read(Source::Deposit,&bad,Context::default()).is_err()); }
    let mut exact=raw(); exact["amount"]=json!("1e0");
    assert_eq!(classify(&[event(Source::Deposit,&exact)],&[stored(a)]),[Decision::Existing(7)]);
}

#[test]
fn tuple_encoding_is_unambiguous_versioned_and_full_sha256() {
    let a=event(Source::Deposit,&raw()); let key=a.key().unwrap();
    assert!(key.tuple().contains("a12-v1")); assert_eq!(key.digest().len(),64);
    let mut b=raw(); b["id"]=json!("d1:withdrawal");
    assert_ne!(a.key(),event(Source::Deposit,&b).key());
    assert!(a.sibling_id().unwrap().starts_with("binance-a12-v1:deposit:"));
}

#[test]
fn recorded_v2_collisions_and_negative_controls_remain_the_oracle() {
    let v:Value=serde_json::from_str(include_str!("fixtures/binance_identity.json")).unwrap();
    let cases=v["collisions"].as_array().unwrap();
    assert_eq!(cases.len(),8+8+4+1+2+1,"8 capital/reward/dust + 8 Earn + 4 excluded + flexible mapper + 2 US transfers + negative controls");
    for c in cases {
        let name=c["name"].as_str().unwrap();
        let (mapped,stored)=match name {
            "flexible_missing_type"=>(0,0),"flexible_mapper_only"=>(3,1),"dust_assets"|"dust_parents"=>(4,2),
            "negative_controls"=>(8,8),
            n if n.starts_with("simple_earn_") && !n.ends_with("fallback")=>(2,2),_ =>(2,1)
        };
        assert_eq!(c["entries"].as_array().unwrap().len(),mapped,"{name}");
        assert_eq!(c["imported"],stored,"{name}"); assert_eq!(c["repeated"],0,"{name}");
        assert_eq!(c["stored"].as_array().unwrap().len(),stored as usize,"{name}");
        // No A12 writer yet: 2.x's loss is evidence, not an enabled Rust divergence.
        assert!(c["stored"].as_array().unwrap().iter().all(|r|!r["tx_id"].as_str().unwrap().contains("a12")));
        if name=="withdrawals" {assert_eq!(c["stored"][0]["fee_amount"],"0.01");}
    }
}

#[test]
fn recorded_collision_siblings_have_distinct_keys_independent_of_order_or_page_boundaries() {
    let v:Value=serde_json::from_str(include_str!("fixtures/binance_identity.json")).unwrap();
    for c in v["collisions"].as_array().unwrap() {
        let name=c["name"].as_str().unwrap();
        if name.contains("margin")||name.contains("futures")||name=="liquidations"||name=="negative_controls" {continue}
        let events:Vec<_>=c["entries"].as_array().unwrap().iter().map(|r| {
            let source=if name.starts_with("dust") {if r["entry_type"]=="swap_in" {Source::DustIn}else{Source::DustOut}}
                else if name.contains("flexible") && name.contains("subscriptions") {Source::FlexibleSubscription}
                else if name.contains("flexible") && name.contains("redemptions") {Source::FlexibleRedemption}
                else if name.contains("locked") && name.contains("subscriptions") {Source::LockedSubscription}
                else if name.contains("locked") && name.contains("redemptions") {Source::LockedRedemption}
                else if name=="locked_rewards" {Source::LockedReward}
                else if name=="flexible_mapper_only" {Source::FlexibleReward}
                else if r["entry_type"]=="withdrawal" {Source::Withdrawal}else{Source::Deposit};
            let parent=c["answers"]["dust_log"]["userAssetDribblets"].as_array().and_then(|ps|ps.iter().find(|p|
                p["userAssetDribbletDetails"].as_array().unwrap().contains(&r["raw_data"]))).and_then(|p|p["transId"].as_str());
            Event::read(source,&r["raw_data"],Context {parent,requested_type:r["raw_data"]["type"].as_str(),occurred_ms:Some(1786960800000)}).unwrap()
        }).collect();
        if name.ends_with("fallback") {assert!(events.iter().all(|e|e.key().is_none()));continue}
        let keys:std::collections::BTreeSet<_>=events.iter().map(|e|e.key().unwrap().tuple()).collect();
        assert_eq!(keys.len(),events.len(),"{name}");
        let old:Vec<_>=events.iter().enumerate().map(|(i,e)|Candidate {row_id:i as i64,event:Some(e.clone()),legacy_id:true}).collect();
        assert!(classify(&events,&old).iter().all(|d|matches!(d,Decision::Existing(_))),"{name}");
        let mut reversed=events.clone();reversed.reverse();
        assert!(classify(&reversed,&old).iter().all(|d|matches!(d,Decision::Existing(_))));
        if !name.starts_with("dust") {for page in events.chunks(1) {assert!(classify(page,&old).iter().all(|d|matches!(d,Decision::Existing(_))));}}
    }
}

#[tokio::test(flavor="current_thread")]
async fn live_sync_keeps_identity_siblings_and_reports_unresolved_q11_exclusions() {
    let v:Value=serde_json::from_str(include_str!("fixtures/binance_identity.json")).unwrap();
    for case in v["collisions"].as_array().unwrap() {
        let name=case["name"].as_str().unwrap();
        if ["negative_controls","flexible_mapper_only"].contains(&name) {continue}
        let (dir,opened,seed)=common::install(); let c=&opened.primary;
        c.execute("UPDATE exchanges SET type=?1 WHERE id=?2",rusqlite::params![if name.starts_with("us_") {"Exchanges::BinanceUs"}else{"Exchanges::Binance"},seed.exchange_id]).unwrap();
        c.execute("UPDATE api_keys SET last_synced_at='2026-08-16 00:00:00' WHERE id=?1",[seed.api_key_id]).unwrap();
        let mut state=json!({"earn":{}});
        for (endpoint,answer) in case["answers"].as_object().unwrap() {
            match endpoint.as_str() {
                "deposit_history"=>state["deposits"]=answer.clone(),"withdraw_history"=>state["withdrawals"]=answer.clone(),
                "dust_log"=>state["dust"]=answer["userAssetDribblets"].clone(),
                e if e.starts_with("simple_earn_")=> {let key=e.trim_start_matches("simple_earn_").replace("_rewards","_rewardsRecord").replace("_subscriptions","_subscriptionRecord").replace("_redemptions","_redemptionRecord");state["earn"][key]=answer["rows"].clone();},
                _=>{}
            }
        }
        let step=json!({"kind":"ledger","at":"2026-08-18T00:00:00Z","binance_state":state});
        let scenario=json!({"parity_scratch":true,"api_key_id":seed.api_key_id,"credentials":{"key":"test-key","secret":"dGVzdC1zZWNyZXQ="},"steps":[step]});
        std::fs::write(dir.path().join("scenario.json"),scenario.to_string()).unwrap();drop(opened);
        let output=deltabadger::sync::parity::run(dir.path(),std::sync::Arc::new(common::seed::cipher())).await.unwrap();
        assert_eq!(output["steps"][0]["raised"],name.ends_with("fallback"),"{name}");
        for request in output["steps"][0]["requests"].as_array().unwrap() {let path=request[0].as_str().unwrap();
            assert!(!["/margin/","/fapi/","/dapi/"].iter().any(|p|path.contains(p)),"Q11 {path}");}
        let c=rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap();
        let error=c.query_row("SELECT last_sync_error FROM api_keys WHERE id=?1",[seed.api_key_id],|r|r.get::<_,Option<String>>(0)).unwrap();
        if name.ends_with("fallback") {assert!(error.unwrap().starts_with("Binance A12 unresolved:"));}else{assert_eq!(error,None,"{name}");}
        let excluded=name.contains("margin")||name.contains("futures")||name=="liquidations";
        let count:i64=c.query_row("SELECT count(*) FROM account_transactions",[],|r|r.get(0)).unwrap();
        let expected=if excluded || name.ends_with("fallback") {0}else if name=="flexible_missing_type" {3}else{case["entries"].as_array().unwrap().len() as i64};
        assert_eq!(count,expected,"{name}");
        if !excluded && !name.ends_with("fallback") && name!="flexible_missing_type" {for row in case["stored"].as_array().unwrap() {
            let (kind,coin,amount,fee,group,raw):(i64,String,f64,Option<f64>,Option<String>,String)=c.query_row(
                "SELECT entry_type,base_currency,base_amount,fee_amount,group_id,raw_data FROM account_transactions WHERE tx_id=?1",[row["tx_id"].as_str().unwrap()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).unwrap();
            let kinds=["buy","sell","swap_in","swap_out","deposit","withdrawal","staking_reward","lending_interest","airdrop"];
            assert_eq!(json!([kinds[kind as usize],coin,amount,fee,group,serde_json::from_str::<Value>(&raw).unwrap()]),json!([row["entry_type"],row["base_currency"],row["base_amount"].as_str().unwrap().parse::<f64>().unwrap(),row["fee_amount"].as_str().map(|s|s.parse::<f64>().unwrap()),if name.starts_with("dust") {json!(group)}else{row["group_id"].clone()},row["raw_data"]]),"{name}");
        }}
        let before=deltabadger::sync::parity::snapshot(&c).unwrap();drop(c);
        deltabadger::sync::parity::run(dir.path(),std::sync::Arc::new(common::seed::cipher())).await.unwrap();
        let c=rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap();
        assert_eq!(before["account_transactions"],deltabadger::sync::parity::snapshot(&c).unwrap()["account_transactions"],"repeat {name}");
        assert_eq!(deltabadger::sync::binance_writer::written(&c).unwrap(),expected>0);
    }
}

#[test]
fn withdrawal_without_optional_address_tag_has_the_same_identity_as_an_empty_tag() {
    let original=raw();let mut absent=original.clone();absent.as_object_mut().unwrap().remove("addressTag");
    let current=event(Source::Withdrawal,&absent);
    assert_eq!(classify(&[current],&[stored(event(Source::Withdrawal,&original))]),[Decision::Existing(7)]);
}

#[test]
fn withdrawal_without_fee_or_chain_hash_keeps_its_stable_identity_and_missing_evidence() {
    let mut absent=raw();absent.as_object_mut().unwrap().remove("transactionFee");absent.as_object_mut().unwrap().remove("txId");
    let current=event(Source::Withdrawal,&absent);
    assert!(current.key().is_some());
    assert_eq!(classify(std::slice::from_ref(&current),&[stored(current.clone())]),[Decision::Existing(7)]);
    assert_eq!(classify(&[event(Source::Withdrawal,&raw())],&[stored(current)]),[Decision::Unresolved]);
}

#[tokio::test(flavor="current_thread")]
async fn live_sync_keeps_siblings_across_a_transfer_page_boundary_and_reverse_replay() {
    let fixture:Value=serde_json::from_str(include_str!("fixtures/binance_identity.json")).unwrap();
    let siblings=fixture["collisions"][0]["answers"]["deposit_history"].as_array().unwrap();
    let mut deposits=vec![siblings[0].clone()];
    for n in 0..999 {let mut row=siblings[0].clone();row["id"]=json!(format!("other-{n}"));row["txId"]=json!(format!("chain-{n}"));deposits.push(row);}
    deposits.push(siblings[1].clone());
    let (dir,o,s)=common::install();let c=&o.primary;
    c.execute("UPDATE exchanges SET type='Exchanges::BinanceUs' WHERE id=?1",[s.exchange_id]).unwrap();
    c.execute("UPDATE api_keys SET last_synced_at='2026-08-16 00:00:00'",[]).unwrap();
    let mut scenario=json!({"parity_scratch":true,"api_key_id":s.api_key_id,"credentials":{"key":"test-key","secret":"dGVzdC1zZWNyZXQ="},"steps":[{"kind":"ledger","at":"2026-08-18T00:00:00Z","binance_state":{"deposits":deposits}}]});
    std::fs::write(dir.path().join("scenario.json"),scenario.to_string()).unwrap();
    let result=deltabadger::sync::parity::run(dir.path(),std::sync::Arc::new(common::seed::cipher())).await.unwrap();
    assert_eq!(result["steps"][0]["raised"],false);assert_eq!(c.query_row("SELECT count(*) FROM account_transactions",[],|r|r.get::<_,i64>(0)).unwrap(),1001);
    assert_eq!(result["steps"][0]["requests"].as_array().unwrap().iter().filter(|r|r[0]=="GET /sapi/v1/capital/deposit/hisrec").count(),2);
    let before=deltabadger::sync::parity::snapshot(c).unwrap();
    scenario["steps"][0]["binance_state"]["deposits"].as_array_mut().unwrap().reverse();
    std::fs::write(dir.path().join("scenario.json"),scenario.to_string()).unwrap();
    deltabadger::sync::parity::run(dir.path(),std::sync::Arc::new(common::seed::cipher())).await.unwrap();
    assert_eq!(before,deltabadger::sync::parity::snapshot(c).unwrap());
}

/// A withdrawal from before Binance named networks (2018): no `network`, no `addressTag`.
fn pre_network(source: Source) -> Value {
    let mut r=raw(); let o=r.as_object_mut().unwrap(); o.remove("network"); if source==Source::Withdrawal {o.remove("addressTag");} r
}

#[test]
fn absent_network_or_address_is_unknown_evidence_not_a_refusal() {
    for source in [Source::Deposit, Source::Withdrawal] {
        let old=event(source,&pre_network(source));
        assert!(old.key().is_some(), "{source:?}: the record id is still the key");
        // (e) nothing stored: a new row. (a) the identical historical shape stored: that row.
        assert_eq!(classify(std::slice::from_ref(&old),&[]),[Decision::Missing]);
        assert_eq!(classify(std::slice::from_ref(&old),&[stored(old.clone())]),[Decision::Existing(7)]);
        // (b) evidence on one side only, either way: uncertain, never bound or inserted.
        let full=event(source,&raw());
        assert_eq!(classify(std::slice::from_ref(&full),&[stored(old.clone())]),[Decision::Unresolved]);
        assert_eq!(classify(std::slice::from_ref(&old),&[stored(full.clone())]),[Decision::Unresolved]);
        // (c) a stored row without its record id: never bound, one or two of them.
        let mut keyless=pre_network(source); keyless.as_object_mut().unwrap().remove("id");
        let keyless=event(source,&keyless);
        assert_eq!(classify(std::slice::from_ref(&old),&[stored(keyless.clone())]),[Decision::Unresolved]);
        assert_eq!(classify(std::slice::from_ref(&old),&[stored(keyless.clone()),Candidate{row_id:8,event:Some(keyless.clone()),legacy_id:true}]),[Decision::Unresolved]);
        // (d) a changed amount or fee with the network absent on both sides is a correction.
        for field in ["amount","transactionFee"].into_iter().filter(|f| source==Source::Withdrawal || *f=="amount") {
            let mut changed=pre_network(source); changed[field]=json!("2");
            assert_eq!(classify(&[event(source,&changed)],&[stored(old.clone())]),[Decision::Conflict],"{source:?} {field}");
            assert_eq!(classify(&[event(source,&changed)],&[stored(keyless.clone())]),[Decision::Conflict],"{source:?} {field} keyless");
        }
        for (field,absent) in [("network",json!(null)),("network",json!("")),("address",json!(" "))] {
            let mut r=raw(); r[field]=absent; assert!(Event::read(source,&r,Context::default()).is_ok(),"{source:?} {field}");
        }
        // Absent is not malformed: any other value must read.
        for field in ["network","address"] { for value in [json!({}),json!([]),json!(true),json!(1.5),json!(123)] {
            let mut r=raw(); r[field]=value;
            let error=Event::read(source,&r,Context::default()).unwrap_err();
            assert_eq!(error.field,Some(field)); assert_eq!(error.what,"malformed identity evidence");
        }}
    }
}

#[test]
fn a_recased_address_on_a_keyless_stored_withdrawal_is_uncertain() {
    let mut stored_raw=pre_network(Source::Withdrawal); let o=stored_raw.as_object_mut().unwrap(); o.remove("id");
    stored_raw["address"]=json!("0xabcdef0123456789abcdef0123456789abcdef01");
    let mut live=raw(); live["address"]=json!("0xAbCdEf0123456789aBcDeF0123456789AbCdEf01"); live.as_object_mut().unwrap().remove("network");
    let prior=event(Source::Withdrawal,&stored_raw);
    assert_eq!(classify(&[event(Source::Withdrawal,&live)],&[stored(prior)]),[Decision::Unresolved]);
}

#[test]
fn a_refusal_names_the_source_and_field_never_a_value() {
    let mut r=raw(); r["txId"]=json!("");
    assert_eq!(Event::read(Source::Deposit,&r,Context::default()).unwrap_err().to_string(),"missing identity evidence: deposit txId");
    let mut r=raw(); r["coin"]=json!("");
    assert_eq!(Event::read(Source::Withdrawal,&r,Context::default()).unwrap_err().to_string(),"missing identity evidence: withdrawal coin");
    let r=json!({"asset":"BTC","amount":"1","time":1786960800000_i64,"redeemId":1});
    assert_eq!(Event::read(Source::FlexibleRedemption,&r,Context::default()).unwrap_err().to_string(),"missing Earn product evidence: flex-redeem productId");
    assert_eq!(deltabadger::sync::binance_identity::Unread::keyless(Source::Deposit).to_string(),"missing stable identity: deposit id");
}

#[test]
fn a_flexible_redemption_reads_product_id_when_it_names_no_project() {
    let base=json!({"asset":"USDT","amount":"10.54","time":1786960800000_i64,"redeemId":40607});
    let mut product=base.clone(); product["productId"]=json!("USDT001");
    let a=Event::read(Source::FlexibleRedemption,&product,Context::default()).unwrap();
    assert!(a.key().is_some());
    // A row naming projectId keeps it, whatever productId says (bindings retained before keep reading the same).
    let mut both=product.clone(); both["projectId"]=json!("USDT001");
    let mut other=both.clone(); other["productId"]=json!("OTHER");
    let both=Event::read(Source::FlexibleRedemption,&both,Context::default()).unwrap();
    assert_eq!(classify(&[Event::read(Source::FlexibleRedemption,&other,Context::default()).unwrap()],&[stored(both)]),[Decision::Existing(7)]);
    let mut blank_project=product.clone(); blank_project["projectId"]=json!("");
    assert!(Event::read(Source::FlexibleRedemption,&blank_project,Context::default()).is_err(),"a present projectId is the product field");
}

#[test]
fn only_an_evm_address_compares_without_case() {
    // A keyless 2.x withdrawal (no id, no network) and a live one to an address differing only in case.
    for (stored_address,live_address,same_event) in [("0xabcdef0123456789abcdef0123456789abcdef01","0xAbCdEf0123456789aBcDeF0123456789AbCdEf01",true),
        ("7xkxtg2cw87d97txjsdpbd5jbkhetqa83tzrujosgasu","7xKXtg2CW87d97TXJSDpbD5jBkheTqA83TZRuJosgAsU",false)] {
        let mut old=pre_network(Source::Withdrawal); old.as_object_mut().unwrap().remove("id"); old["address"]=json!(stored_address);
        let mut live=pre_network(Source::Withdrawal); live["address"]=json!(live_address);
        let verdict=classify(&[event(Source::Withdrawal,&live)],&[stored(event(Source::Withdrawal,&old))]);
        // EVM: maybe the same address, so uncertain. Base58: a different address, so a different transfer.
        assert_eq!(verdict,[if same_event {Decision::Unresolved} else {Decision::Missing}],"{stored_address}");
    }
}

#[test]
fn a_redemption_without_its_redeem_id_names_redeem_id() {
    let r=json!({"asset":"BNB","amount":"0.5","time":1786960800000_i64,"positionId":"123124"});
    assert!(Event::read(Source::LockedRedemption,&r,Context::default()).unwrap().key().is_none());
    assert_eq!(deltabadger::sync::binance_identity::Unread::keyless(Source::LockedRedemption).to_string(),"missing stable identity: lock-redeem redeemId");
    assert_eq!(deltabadger::sync::binance_identity::Unread::keyless(Source::LockedReward).to_string(),"missing stable identity: lock-reward positionId");
}

#[test]
fn a_flexible_reward_without_project_id_reads_its_product_id_and_a_keyless_one_logs_only_field_names() {
    use deltabadger::sync::binance_identity::{keyless_line, Unread};
    let mut product = raw(); product.as_object_mut().unwrap().remove("projectId");
    let read = event(Source::FlexibleReward, &product);
    assert!(read.key().is_some(), "productId is the product");
    let mut other = product.clone(); other["productId"] = json!("p2");
    assert_ne!(read.key(), event(Source::FlexibleReward, &other).key());
    // A row naming both keeps projectId, as identities retained before read.
    let mut both = raw(); both["productId"] = json!("p2");
    assert_eq!(event(Source::FlexibleReward, &both).key(), event(Source::FlexibleReward, &raw()).key());
    let mut neither = product.clone(); neither.as_object_mut().unwrap().remove("productId");
    assert!(event(Source::FlexibleReward, &neither).key().is_none());
    assert_eq!(Unread::keyless(Source::FlexibleReward).to_string(), "missing stable identity: flex-reward projectId", "the refusal is unchanged");
    let row = json!({"asset":"SECRETCOIN","rewards":"123.456","type":"BONUS","time":1786960800000_i64});
    let line = keyless_line(Source::FlexibleReward, &row, Some("BONUS"));
    assert!(line.ends_with("flex-reward: no stable identity; type query BONUS; fields asset,rewards,time,type"), "{line}");
    for value in ["SECRETCOIN", "123.456", "1786960800000"] { assert!(!line.contains(value), "{line}"); }
}

/// 2023-03-02T00:00:00Z: a full import's second Simple Earn window ends and its third starts here.
const EARN_EDGE: i64 = 1_677_715_200_000;
fn realtime(at: i64) -> Value { json!({"asset":"BTC","rewards":"0.00000123","projectId":"BTC001","type":"REALTIME","time":at}) }
/// One full import (no watermark) of `earn` by the key of `dir`'s install: its error, then what is stored.
async fn full_import(dir: &std::path::Path, key: i64, earn: &Value) -> (Option<String>, Vec<String>) {
    let c=rusqlite::Connection::open(dir.join("production.sqlite3")).unwrap();
    c.execute("UPDATE exchanges SET type='Exchanges::Binance' WHERE id=(SELECT exchange_id FROM api_keys WHERE id=?1)",[key]).unwrap();
    c.execute("UPDATE api_keys SET last_synced_at=NULL WHERE id=?1",[key]).unwrap();
    let scenario=json!({"parity_scratch":true,"api_key_id":key,"credentials":{"key":"test-key","secret":"dGVzdC1zZWNyZXQ="},"steps":[{"kind":"ledger","at":"2023-04-10T00:00:00Z","binance_state":{"earn":earn}}]});
    std::fs::write(dir.join("scenario.json"),scenario.to_string()).unwrap();
    deltabadger::sync::parity::run(dir,std::sync::Arc::new(common::seed::cipher())).await.unwrap();
    let (error,synced)=c.query_row("SELECT last_sync_error,last_synced_at FROM api_keys WHERE id=?1",[key],|r|Ok((r.get::<_,Option<String>>(0)?,r.get::<_,Option<String>>(1)?))).unwrap();
    assert_eq!(error.is_none(),synced.is_some(),"a refused import leaves no watermark");
    let rows=c.prepare("SELECT tx_id FROM account_transactions ORDER BY tx_id").unwrap().query_map([],|r|r.get(0)).unwrap().collect::<Result<_,_>>().unwrap();
    (error,rows)
}

#[tokio::test(flavor="current_thread")]
async fn a_reward_on_the_edge_of_two_windows_is_read_once() {
    let day=86_400_000;
    let earn=json!({"flexible_rewardsRecord":[realtime(EARN_EDGE+day),realtime(EARN_EDGE),realtime(EARN_EDGE-day)],
        "locked_rewardsRecord":[{"positionId":"pos1","asset":"ETH","amount":"0.5","time":EARN_EDGE}],
        "flexible_subscriptionRecord":[{"purchaseId":"buy1","productId":"BTC001","asset":"BTC","amount":"2","time":EARN_EDGE}]});
    let (dir,o,s)=common::install();drop(o);
    let expected=["flex-reward-1677628800000-BTC","flex-reward-1677715200000-BTC","flex-reward-1677801600000-BTC","flex-sub-buy1","lock-reward-1677715200000-ETH"];
    for run in ["first","again"] {
        let (error,rows)=full_import(dir.path(),s.api_key_id,&earn).await;
        assert_eq!(error,None,"{run}");assert_eq!(rows,expected,"{run}");
    }
}

#[tokio::test(flavor="current_thread")]
async fn two_like_rewards_in_one_answer_are_still_refused() {
    for at in [EARN_EDGE-1,EARN_EDGE] {
        let (dir,o,s)=common::install();drop(o);
        let (error,rows)=full_import(dir.path(),s.api_key_id,&json!({"flexible_rewardsRecord":[realtime(at),realtime(at)]})).await;
        assert!(rows.is_empty(),"{at}");
        let error=error.unwrap();
        assert!(error.ends_with("conflicting or incomplete collision bucket (flex-reward unresolved: 2 read, 0 stored, 0 retained)"),"{at}: {error}");
    }
}

/// Answers one reward on `EARN_EDGE` once in the window ending there, and once on each of two pages of the next.
#[derive(Clone,Default)]
struct EdgePages(std::sync::Arc<std::sync::atomic::AtomicUsize>);
impl deltabadger::venue::http::Transport for EdgePages {
    async fn send(&self, req: &deltabadger::venue::http::HttpRequest) -> Result<deltabadger::venue::http::HttpResponse, deltabadger::venue::http::TransportError> {
        let q=|k:&str|req.query.iter().find(|(n,_)|*n==k).map(|(_,v)|v.as_str()).unwrap_or_default();
        let body=match req.path.as_str() {
            "/api/v3/exchangeInfo"=>json!({"symbols":[]}),
            "/api/v3/account"=>json!({"balances":[]}),
            "/sapi/v1/simple-earn/flexible/history/rewardsRecord" if q("type")=="REALTIME" && q("endTime")==EARN_EDGE.to_string()=>json!({"rows":[realtime(EARN_EDGE)],"total":1}),
            "/sapi/v1/simple-earn/flexible/history/rewardsRecord" if q("type")=="REALTIME" && q("startTime")==EARN_EDGE.to_string()=>{
                if q("current")=="2" {self.0.fetch_add(1,std::sync::atomic::Ordering::Relaxed);}
                json!({"rows":[realtime(EARN_EDGE)],"total":101})
            }
            path if path.starts_with("/sapi/v1/capital/")=>json!([]),
            _=>json!({"rows":[],"list":[],"data":[],"userAssetDribblets":[],"total":0}),
        };
        Ok(deltabadger::venue::http::HttpResponse {status:200,body:body.to_string()})
    }
}

#[tokio::test(flavor="current_thread")]
async fn a_second_like_reward_on_an_edge_is_still_refused() {
    use deltabadger::{jobs::Db, store::Paths, sync};
    let (dir,o,s)=common::install();let c=o.primary;
    c.execute("UPDATE exchanges SET type='Exchanges::Binance' WHERE id=?1",[s.exchange_id]).unwrap();
    c.execute("UPDATE api_keys SET last_synced_at=NULL",[]).unwrap();
    let lock=deltabadger::lease::lock(&Paths::from_env(&|_|None,dir.path()),chrono::Utc::now()).unwrap();
    deltabadger::lease::claim(&lock,&c,&common::seed::cipher(),"earn-edge",chrono::Utc::now()).unwrap();
    let db=Db::new(rusqlite::Connection::open(dir.path().join("production.sqlite3")).unwrap(),common::seed::cipher());
    let (credentials,_)=sync::credentials_with_version(&c,&common::seed::cipher(),s.api_key_id).unwrap();
    let clock=deltabadger::engine::FixedClock("2023-04-10T00:00:00Z".parse().unwrap());
    let venue=EdgePages::default();
    let out=sync::binance_ledger::sync(&db,venue.clone(),s.api_key_id,&credentials,&clock,sync::binance_ledger::Pacing::NONE).await.unwrap();
    assert_eq!(venue.0.load(std::sync::atomic::Ordering::Relaxed),1,"the second page was read");
    let error=out.map_err(|f|f.error).expect_err("two like rewards in one window");
    assert!(error.ends_with("(flex-reward unresolved: 2 read, 0 stored, 0 retained)"),"{error}");
    assert_eq!(c.query_row("SELECT count(*) FROM account_transactions",[],|r|r.get::<_,i64>(0)).unwrap(),0);
    assert_eq!(c.query_row("SELECT last_synced_at FROM api_keys WHERE id=?1",[s.api_key_id],|r|r.get::<_,Option<String>>(0)).unwrap(),None);
}
