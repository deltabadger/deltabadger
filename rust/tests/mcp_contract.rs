use deltabadger::web::mcp::protocol;
use serde_json::Value;
#[test]
fn schema_errors_match_recorded_json_schemer_vectors(){
    let cases:Vec<Value>=serde_json::from_str(include_str!("fixtures/mcp_validation.json")).unwrap();
    assert!(cases.len()>300);
    let mut failures=vec![];
    for (i,case) in cases.iter().enumerate(){
        let name=case["schema"].as_str().unwrap();
        let schema=protocol::metadata()["requests"].get(name).unwrap_or(&protocol::metadata()["notifications"][name]);
        let got=protocol::validate(&case["value"],schema,"");
        if serde_json::json!(got)!=case["errors"] {if failures.len()<8{eprintln!("{name} case {i} value {} got {:?} want {}",case["value"],got,case["errors"]);}failures.push(i);}
    }
    assert!(failures.is_empty(),"{} mismatching schema vectors",failures.len());
}
#[test]
fn schema_contains_exactly_the_implemented_tools(){
    let names:Vec<_>=protocol::metadata()["tools"].as_array().unwrap().iter().map(|v|v["name"].as_str().unwrap()).collect();
    assert_eq!(names,deltabadger::web::mcp::tools::NAMES);
}

#[test]
fn m3_reads_remain_registered_at_every_m4_task_boundary(){
    for name in ["list_bots","get_bot_details","list_exchanges","get_exchange_balances","get_portfolio_summary","list_transactions","list_open_orders","list_tax_jurisdictions"] {
        assert!(deltabadger::web::mcp::tools::NAMES.contains(&name),"M3 registry retained: {name}");
    }
}

/// D-MCP-COND-KINDS: update_bot_settings' fields of the rules an index or signal bot runs here (conditions::support: the cap,
/// the buy-side triggers, and a signal bot's sell-side triggers) say so; nothing else of the recorded schemas changes.
#[test]
fn the_rule_kinds_overlay_is_the_only_change_to_the_recorded_schemas(){
    let (mut recorded,mut ours)=(protocol::recorded(),protocol::metadata().clone());
    // D-SPLIT-API: split_bots, D-V2-UNRECORDED-API: answer_unrecorded_order and D-IMPORT-API: import_transactions_csv, this
    // build's own, are listed after the recorded tools (pinned below).
    let import=ours["tools"].as_array_mut().unwrap().pop().unwrap();
    assert_eq!(import["name"],"import_transactions_csv");
    let unrecorded=ours["tools"].as_array_mut().unwrap().pop().unwrap();
    assert_eq!(unrecorded["name"],"answer_unrecorded_order");
    let split=ours["tools"].as_array_mut().unwrap().pop().unwrap();
    assert_eq!(split["name"],"split_bots");
    // D-API-ACCOUNT-ID (#710 slice 6): exactly these fourteen tools take one optional `account_id`, this schema; stripped
    // only after it is asserted.
    let with: Vec<&str> = ours["tools"].as_array().unwrap().iter().filter(|t| t["inputSchema"]["properties"].get("account_id").is_some()).map(|t| t["name"].as_str().unwrap()).collect();
    let mut sorted = protocol::ACCOUNT_ID_TOOLS.to_vec(); sorted.sort_unstable();
    let mut found = with.clone(); found.sort_unstable();
    assert_eq!(found, sorted);
    for tool in ours["tools"].as_array_mut().unwrap() {
        let Some(field) = tool["inputSchema"]["properties"].as_object_mut().and_then(|p| p.remove("account_id")) else { continue };
        assert_eq!(field, serde_json::json!({"type":["integer","null"],"description":protocol::ACCOUNT_ID}), "{}", tool["name"]);
        assert!(tool["inputSchema"]["required"].as_array().is_none_or(|r| !r.contains(&"account_id".into())), "{}", tool["name"]);
    }
    // D-API-INGREDIENTS (PLAN index-as-ingredient slice 7): exactly these properties, each after `allocations` (update) or
    // `assets` (create), stripped only after they are asserted.
    // Pinned here, not read back from the code that builds them (Codex slice 7 branch r1 #8).
    let pinned: Vec<(&str, &str, Value)> = protocol::ingredient_properties().into_iter().map(|(t, n, s)| (t, n, s["type"].clone())).collect();
    assert_eq!(pinned, [("update_bot_settings", "add_index", serde_json::json!("string")), ("update_bot_settings", "remove_index", serde_json::json!("string")),
                        ("update_bot_settings", "change_index", serde_json::json!("object")), ("update_bot_settings", "ungroup_index", serde_json::json!("string")),
                        ("update_bot_settings", "index_groups", serde_json::json!("object")), ("create_bot", "indexes", serde_json::json!(["string", "array"]))]);
    for (tool, after) in [("update_bot_settings", "allocations"), ("create_bot", "assets")] {
        let added: Vec<(&str, Value)> = protocol::ingredient_properties().into_iter().filter(|(t, _, _)| *t == tool).map(|(_, n, v)| (n, v)).collect();
        let t = ours["tools"].as_array_mut().unwrap().iter_mut().find(|t| t["name"] == tool).unwrap();
        let props = t["inputSchema"]["properties"].as_object_mut().unwrap();
        let at = props.keys().position(|k| k == after).unwrap() + 1;
        let listed: Vec<(&str, Value)> = props.iter().skip(at).take(added.len()).map(|(k, v)| (k.as_str(), v.clone())).collect();
        assert_eq!(listed, added, "{tool}: right after {after}, exactly these");
        for (name, _) in &added { props.shift_remove(*name); }
        assert!(t["inputSchema"]["required"].as_array().is_none_or(|r| added.iter().all(|(n, _)| !r.contains(&(*n).into()))), "{tool}: all optional");
    }
    ours["tools"].as_array_mut().unwrap().retain(|t| !["list_rules","create_rule","update_rule_settings","start_rule","stop_rule","delete_rule"].contains(&t["name"].as_str().unwrap()));
    let settings=|v:&Value|v["tools"].as_array().unwrap().iter().position(|t|t["name"]=="update_bot_settings").unwrap();
    let at=settings(&ours);
    let wanted=ours["tools"][at]["inputSchema"]["properties"].clone();
    let mut changed=vec![];
    for (name,schema) in recorded["tools"][at]["inputSchema"]["properties"].as_object_mut().unwrap().iter_mut(){
        if schema["description"]!=wanted[name]["description"]{changed.push(name.clone());schema["description"]=wanted[name]["description"].clone();}
    }
    // D-TAX-STABLECOIN-QUESTION: generate_tax_report's flag says it is ignored (no served country asks it).
    let tax=|v:&Value|v["tools"].as_array().unwrap().iter().position(|t|t["name"]=="generate_tax_report").unwrap();
    let (r,o)=(tax(&recorded),tax(&ours));
    assert_eq!(recorded["tools"][r]["inputSchema"]["properties"]["stablecoin_as_fiat"]["description"],"Treat stablecoins as fiat (relevant for AT)");
    assert_eq!(ours["tools"][o]["inputSchema"]["properties"]["stablecoin_as_fiat"]["description"],protocol::TAX_STABLECOIN);
    recorded["tools"][r]["inputSchema"]["properties"]["stablecoin_as_fiat"]["description"]=protocol::TAX_STABLECOIN.into();
    // D-KNOWN-PRICE-READ-ONLY: set_transaction_price says only a missing price can be set.
    let price=|v:&Value|v["tools"].as_array().unwrap().iter().position(|t|t["name"]=="set_transaction_price").unwrap();
    let (rp,op)=(price(&recorded),price(&ours));
    assert_eq!(recorded["tools"][rp]["description"],"State the USD price of one account transaction the venue did not value (a deposit, a gift, an airdrop). Empty clears it. Tiles, chart and tax reports use it.");
    assert_eq!(ours["tools"][op]["description"],protocol::SET_TRANSACTION_PRICE);
    recorded["tools"][rp]["description"]=protocol::SET_TRANSACTION_PRICE.into();
    // D-TAX-PL-DECLARED-CARRY: the web form's PL field, optional, after the recorded properties.
    let carry=ours["tools"][o]["inputSchema"]["properties"].as_object_mut().unwrap().remove("pl_carried_costs").unwrap();
    assert_eq!(carry,serde_json::json!({"type":["string","number","null"],"description":protocol::TAX_PL_CARRY}));
    assert!(!ours["tools"][o]["inputSchema"]["required"].as_array().unwrap().contains(&"pl_carried_costs".into()));
    assert_eq!(recorded,ours,"only descriptions of update_bot_settings, set_transaction_price and generate_tax_report's stablecoin flag change");
    assert_eq!(changed, [
        "quote_amount_limited", "quote_amount_limit",
        "price_limited", "price_limit_mode", "price_limit_value_condition", "price_limit", "price_limit_range_lower_bound", "price_limit_range_upper_bound", "price_limit_in_ticker_id",
        "price_drop_limited", "price_drop_limit_mode", "price_drop_limit", "price_drop_limit_time_window_condition", "price_drop_limit_in_ticker_id",
        "moving_average_limited", "moving_average_limit_mode", "moving_average_limit_value_condition", "moving_average_limit_in_ma_type", "moving_average_limit_in_timeframe", "moving_average_limit_in_period", "moving_average_limit_in_ticker_id",
        "indicator_limited", "indicator_limit_mode", "indicator_limit_value_condition", "indicator_limit", "indicator_limit_in_indicator", "indicator_limit_in_timeframe", "indicator_limit_in_ticker_id",
        "sell_price_limited", "sell_price_limit_mode", "sell_price_limit_value_condition", "sell_price_limit", "sell_price_limit_range_lower_bound", "sell_price_limit_range_upper_bound",
        "sell_price_drop_limited", "sell_price_drop_limit_mode", "sell_price_drop_limit", "sell_price_drop_limit_time_window_condition",
        "sell_moving_average_limited", "sell_moving_average_limit_mode", "sell_moving_average_limit_value_condition", "sell_moving_average_limit_in_ma_type", "sell_moving_average_limit_in_timeframe", "sell_moving_average_limit_in_period",
        "sell_indicator_limited", "sell_indicator_limit_mode", "sell_indicator_limit_value_condition", "sell_indicator_limit", "sell_indicator_limit_in_indicator", "sell_indicator_limit_in_timeframe",
    ]);
    // D-SIG-CONDITIONS / D-SIG-CAP: a signal bot takes the cap and both sides' trigger rules, never a subject.
    let field=|name:&str|ours["tools"][at]["inputSchema"]["properties"][name]["description"].as_str().unwrap().to_string();
    assert!(field("quote_amount_limit").ends_with(" Basket, index and signal bots."),"{}",field("quote_amount_limit"));
    assert!(field("sell_price_limit_mode").ends_with(" Basket and signal bots; flip is for basket bots only."),"{}",field("sell_price_limit_mode"));
    let ticker=&ours["tools"].as_array().unwrap().iter().find(|t|t["name"]=="update_bot_settings").unwrap()["inputSchema"]["properties"]["price_limit_in_ticker_id"]["description"];
    assert_eq!(ticker,"Price condition while buying. Basket and index bots: the ticker id of the member it watches (get_bot_details lists them); an index bot's may be a former member.");
}

/// D-SPLIT-API: split_bots' schema, alongside A1's six listed additions: the bots to split, and the bots whose money from
/// past sales stays as it is.
#[test]
fn split_bots_schema_is_pinned(){
    let tools=protocol::metadata()["tools"].as_array().unwrap();
    let split=&tools[tools.len()-3];
    assert_eq!(split["name"],"split_bots");
    assert_eq!(tools.len(),protocol::recorded()["tools"].as_array().unwrap().len()+6+3, "six A1 rule tools, split_bots, answer_unrecorded_order and import_transactions_csv are listed additions");
    assert_eq!(split["inputSchema"],serde_json::json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema","type":"object",
        "properties":{
            "bot_ids":{"type":"array","items":{"type":"integer"},"description":"The IDs of the bots to split"},
            "keep_proceeds_for":{"type":"array","items":{"type":"integer"},"description":"The IDs of the bots whose money from past sales stays as it is (No to the redeploy offer)"}
        },
        "required":["bot_ids"],"additionalProperties":false
    }));
    assert!(split["description"].as_str().unwrap().contains("proceeds_unanswered"));
}

/// A1 listed additions: 2.x property types and required fields, plus the W2 matrix fields.
#[test]
fn withdrawal_rule_schemas_and_permissions_are_pinned() {
    use deltabadger::web::{mcp::tools::NAMES, oauth::{TOOL_DEFAULTS,TOOL_GROUPS}};
    let catalog=protocol::metadata()["tools"].as_array().unwrap();
    let common=[("withdrawal_percentage","number"),("max_fee_percentage","number"),("min_amount","number"),("threshold_type","string"),("max_interval","integer"),("address","string"),("network","string"),("address_tag","string"),("address_name","string")];
    for name in ["list_rules","create_rule","update_rule_settings","start_rule","stop_rule","delete_rule"] {
        assert!(NAMES.contains(&name));
        assert_eq!(TOOL_DEFAULTS.iter().find(|(n,_)|*n==name).unwrap().1,name=="list_rules");
        assert!(TOOL_GROUPS.iter().find(|(n,_)|*n==if name=="list_rules" {"read"} else {"control"}).unwrap().1.contains(&name));
        let tool=catalog.iter().find(|t|t["name"]==name).unwrap();let schema=&tool["inputSchema"];
        assert_eq!(schema["$schema"],"https://json-schema.org/draft/2020-12/schema");assert_eq!(schema["type"],"object");assert_eq!(schema["additionalProperties"],false);
        let mut expected=serde_json::Map::new();
        if name=="create_rule" {for field in ["exchange_name","asset"] {expected.insert(field.into(),serde_json::json!("string"));}}
        if name!="list_rules" && name!="create_rule" {expected.insert("rule_id".into(),serde_json::json!("number"));}
        if name=="create_rule" || name=="update_rule_settings" {for (field,kind) in common {expected.insert(field.into(),serde_json::json!(kind));}}
        if name=="create_rule" || name=="update_rule_settings" { expected.insert("max_interval".into(),serde_json::json!(["integer","null"])); }
        // D-API-ACCOUNT-ID (#710 slice 6): create_rule takes the account too (pinned in the_rule_kinds_overlay_is_the_only_change_to_the_recorded_schemas).
        if name=="create_rule" { expected.insert("account_id".into(),serde_json::json!(["integer","null"])); }
        let actual:serde_json::Map<_,_>=schema["properties"].as_object().unwrap().iter().map(|(k,v)|(k.clone(),v["type"].clone())).collect();
        assert_eq!(actual,expected,"{name}");
        assert_eq!(schema["required"],match name {"list_rules"=>Value::Null,"create_rule"=>serde_json::json!(["exchange_name","asset","address"]),_=>serde_json::json!(["rule_id"])});
        assert_eq!(tool["annotations"],if name=="list_rules" {serde_json::json!({"readOnlyHint":true})} else {Value::Null});
        let descriptions = [
            ("rule_id", "The rule ID"), ("account_id", protocol::ACCOUNT_ID), ("exchange_name", "Exchange name (e.g., Binance)"), ("asset", "Asset symbol to withdraw (e.g., BTC)"),
            ("address", "Destination address, exactly as allow-listed on the exchange"), ("address_tag", "Memo / tag, if the network needs one"),
            ("network", "Network, if the exchange needs one"), ("address_name", "The listed withdrawal key for a Kraken destination"),
            ("max_interval", "Maximum interval in days; a positive integer, or null to remove the deadline"),
            ("withdrawal_percentage", if name=="create_rule" {"Share of the free balance to withdraw (default 100)"} else {"Percentage of available balance to withdraw (optional)"}),
            ("threshold_type", if name=="create_rule" {"'fee_percentage' (default) or 'min_amount'"} else {"'fee_percentage' or 'min_amount' — which threshold to use (optional)"}),
            ("max_fee_percentage", if name=="create_rule" {"Withdraw only when the fee is at most this percent (default 0.5)"} else {"Max acceptable withdrawal fee percentage (optional)"}),
            ("min_amount", if name=="create_rule" {"Withdraw only above this amount (for threshold_type 'min_amount')"} else {"Minimum amount threshold (optional)"}),
        ];
        let properties:serde_json::Map<_,_>=expected.into_iter().map(|(field,kind)| {
            let description=descriptions.iter().find(|(n,_)|*n==field).unwrap().1;
            (field,serde_json::json!({"type":kind,"description":description}))
        }).collect();
        let mut want=serde_json::json!({"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","properties":properties,"additionalProperties":false});
        if name!="list_rules" {want["required"]=if name=="create_rule" {serde_json::json!(["exchange_name","asset","address"])} else {serde_json::json!(["rule_id"])};}
        assert_eq!(*schema,want,"the complete {name} schema");
    }
}

/// D-V2-UNRECORDED-API: answer_unrecorded_order's schema, last: integer ids, an offer or none, nothing else.
#[test]
fn answer_unrecorded_order_schema_is_pinned(){
    let tools=protocol::metadata()["tools"].as_array().unwrap();
    let tool=&tools[tools.len()-2];
    assert_eq!(tool["name"],"answer_unrecorded_order");
    let schema=&tool["inputSchema"];
    assert_eq!(schema["required"],serde_json::json!(["bot_id","obligation"]));
    assert_eq!(schema["additionalProperties"],false);
    let kinds:Vec<(String,String)>=schema["properties"].as_object().unwrap().iter().map(|(k,v)|(k.clone(),v["type"].as_str().unwrap().to_string())).collect();
    assert_eq!(kinds,[("bot_id","integer"),("obligation","integer"),("offer","integer"),("none","boolean")].map(|(a,b)|(a.to_string(),b.to_string())));
}

/// D-IMPORT-API: import_transactions_csv, last, is three closed forms: a fresh upload, a confirmation, a cancel.
#[test]
fn import_transactions_csv_schema_is_pinned(){
    let tools=protocol::metadata()["tools"].as_array().unwrap();
    let tool=tools.last().unwrap();
    assert_eq!(tool["name"],"import_transactions_csv");
    let forms=tool["inputSchema"]["anyOf"].as_array().unwrap();
    let shape:Vec<(Vec<&str>,Vec<&str>)>=forms.iter().map(|f|{
        assert_eq!(f["additionalProperties"],false);
        (f["properties"].as_object().unwrap().keys().map(String::as_str).collect(),f["required"].as_array().unwrap().iter().map(|r|r.as_str().unwrap()).collect())
    }).collect();
    assert_eq!(shape,[(vec!["format","content","filename"],vec!["content"]),(vec!["upload","choice"],vec!["upload","choice"]),(vec!["upload","cancel"],vec!["upload","cancel"])]);
    assert_eq!(forms[0]["properties"]["format"]["enum"],serde_json::json!(["deltabadger","binance","kucoin"]));
    assert_eq!(forms[2]["properties"]["cancel"]["const"],true);
    let ok=|args:serde_json::Value|protocol::validate(&args,&tool["inputSchema"],"").is_empty();
    assert!(ok(serde_json::json!({"content":"eA=="})) && ok(serde_json::json!({"upload":"u","choice":"c"})) && ok(serde_json::json!({"upload":"u","cancel":true})));
    for mixed in [serde_json::json!({"upload":"u","choice":"c","cancel":true}),serde_json::json!({"content":"eA==","upload":"u"}),serde_json::json!({"upload":"u","cancel":false}),serde_json::json!({})] { assert!(!ok(mixed.clone()),"{mixed}"); }
}
