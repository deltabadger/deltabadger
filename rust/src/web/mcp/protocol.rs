//! The schemas recorded from actionmcp 0.201.0, and its json_schemer error wording.
use serde_json::{json, Value};
use std::sync::OnceLock;
pub fn metadata() -> &'static Value {
    static DATA: OnceLock<Value> = OnceLock::new();
    DATA.get_or_init(|| { let mut data = recorded(); rule_kinds(&mut data); tax_stablecoin(&mut data); known_price(&mut data); withdrawal_rules(&mut data); split_bots(&mut data); unrecorded_orders(&mut data); import_transactions(&mut data); account_ids(&mut data); ingredients(&mut data); data })
}
/// A1 listed additions. 2.x's six rule tools, extended with W2's one-matrix fields.
/// The 2.x definitions remain source-pinned by withdrawal_vectors.json.
fn withdrawal_rules(data: &mut Value) {
    let property = |kind: &str, description: &str| json!({"type":kind,"description":description});
    let Some(tools) = data["tools"].as_array_mut() else { return };
    for (name, description) in [
        ("list_rules", "List withdrawal rules with their id, status, exchange, asset, destination and thresholds"),
        ("create_rule", "Create a withdrawal rule (stopped). The address must already be on the exchange's withdrawal allow-list. Use start_rule to activate."),
        ("update_rule_settings", "Update a created or stopped withdrawal rule's thresholds, maximum interval or listed destination"),
        ("start_rule", "Start a stopped rule (e.g., withdrawal rule)"),
        ("stop_rule", "Stop an active rule"),
        ("delete_rule", "Delete a stopped withdrawal rule"),
    ] {
        let mut fields = serde_json::Map::new();
        let create = name == "create_rule";
        if create {
            fields.insert("exchange_name".into(), property("string", "Exchange name (e.g., Binance)"));
            fields.insert("asset".into(), property("string", "Asset symbol to withdraw (e.g., BTC)"));
        } else if name != "list_rules" {
            fields.insert("rule_id".into(), property("number", "The rule ID"));
        }
        if create || name == "update_rule_settings" {
            for (field, kind, description) in [
                ("address", "string", "Destination address, exactly as allow-listed on the exchange"),
                ("address_tag", "string", "Memo / tag, if the network needs one"),
                ("network", "string", "Network, if the exchange needs one"),
                ("address_name", "string", "The listed withdrawal key for a Kraken destination"),
                ("max_interval", "integer", "Maximum interval in days; a positive integer, or null to remove the deadline"),
                ("withdrawal_percentage", "number", if create {"Share of the free balance to withdraw (default 100)"} else {"Percentage of available balance to withdraw (optional)"}),
                ("threshold_type", "string", if create {"'fee_percentage' (default) or 'min_amount'"} else {"'fee_percentage' or 'min_amount' — which threshold to use (optional)"}),
                ("max_fee_percentage", "number", if create {"Withdraw only when the fee is at most this percent (default 0.5)"} else {"Max acceptable withdrawal fee percentage (optional)"}),
                ("min_amount", "number", if create {"Withdraw only above this amount (for threshold_type 'min_amount')"} else {"Minimum amount threshold (optional)"}),
            ] { fields.insert(field.into(), property(kind, description)); }
            fields["max_interval"]["type"] = json!(["integer", "null"]);
        }
        let mut schema = json!({"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","properties":fields,"additionalProperties":false});
        if name != "list_rules" { schema["required"] = if create { json!(["exchange_name","asset","address"]) } else { json!(["rule_id"]) }; }
        let mut tool = json!({"name":name,"description":description,"inputSchema":schema});
        if name == "list_rules" { tool["annotations"] = json!({"readOnlyHint":true}); }
        tools.push(tool);
    }
    // The same order as AppConfig's recorded catalogue and the permission registry.
    tools.sort_by_key(|tool| crate::web::oauth::TOOL_DEFAULTS.iter().position(|(name, _)| tool["name"] == *name));
}
/// D-SPLIT-API: the split_bots tool, this build's own (2.x has no such tool), after the recorded ones.
fn split_bots(data: &mut Value) {
    let ids = |description: &str| json!({"type": "array", "items": {"type": "integer"}, "description": description});
    let Some(tools) = data["tools"].as_array_mut() else { return };
    tools.push(json!({
        "name": "split_bots",
        "description": "Split basket or index bots: each becomes one stopped bot per asset it still trades on its exchange, buying that asset with its share of the amount at the same interval and keeping that asset's history. The split bots are deleted. If a bot has money from past sales waiting for an answer, the call is refused with code proceeds_unanswered and each such bot's offer: answer it with answer_redeploy_offer, or pass the bot's id in keep_proceeds_for to keep the money as it is.",
        "inputSchema": {
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "bot_ids": ids("The IDs of the bots to split"),
                "keep_proceeds_for": ids("The IDs of the bots whose money from past sales stays as it is (No to the redeploy offer)")
            },
            "required": ["bot_ids"],
            "additionalProperties": false
        }
    }));
}
/// D-V2-UNRECORDED-API: answer_unrecorded_order, this build's own, after split_bots (oauth::TOOL_DEFAULTS' order).
fn unrecorded_orders(data: &mut Value) {
    let id = |description: &str| json!({"type": "integer", "description": description});
    let Some(tools) = data["tools"].as_array_mut() else { return };
    tools.push(json!({
        "name": "answer_unrecorded_order",
        "description": "Answer a bot's question about an order from before the update that may have gone through without being recorded (get_bot_details lists them under unrecorded orders, each with its obligation and offers). Name the offer that was this bot's order, or pass none: true if none was. A named order is checked with the exchange and then added to the bot's history, which counts toward the bot's plan; get_bot_details shows the result. Each obligation is decided once.",
        "inputSchema": {
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "bot_id": id("The bot's ID"),
                "obligation": id("The obligation, from get_bot_details"),
                "offer": id("The offer that was this bot's order, from get_bot_details"),
                "none": {"type": "boolean", "description": "true: none of the offered orders was this bot's"}
            },
            "required": ["bot_id", "obligation"],
            "additionalProperties": false
        }
    }));
}
/// D-IMPORT-API: import_transactions_csv, this build's own, after answer_unrecorded_order (oauth::TOOL_DEFAULTS' order): three
/// closed forms (the shared validator reads `anyOf`, not `oneOf`).
fn import_transactions(data: &mut Value) {
    let text = |description: &str| json!({"type": "string", "description": description});
    let upload = text("The upload's token, from the question this call answers");
    let Some(tools) = data["tools"].as_array_mut() else { return };
    tools.push(json!({
        "name": crate::web::import_api::TOOL,
        "description": "Import a CSV file of transactions into the tracker, as the web's import does. Send the file (content, base64; at most about 48 KB, larger files go through POST /api/v1/tracker/import) with its format (deltabadger, binance or kucoin; read from the file's header when left out) and, for a Binance export, its file name, which states its time zone. The answer is what was written, or a question: answer it with the upload's token and one choice's handle, or cancel it.",
        "inputSchema": {
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "anyOf": [
                {"type": "object", "properties": {
                    "format": {"type": "string", "enum": crate::tracker::import::run::FORMATS, "description": "The file's format (read from its header when left out)"},
                    "content": text("The file's bytes, base64"),
                    "filename": text("The file's name (a Binance export's states its time zone)")},
                 "required": ["content"], "additionalProperties": false},
                {"type": "object", "properties": {"upload": upload.clone(), "choice": text("The handle of the choice taken, from the question")},
                 "required": ["upload", "choice"], "additionalProperties": false},
                {"type": "object", "properties": {"upload": upload, "cancel": {"const": true, "description": "true: cancel the question; nothing is written"}},
                 "required": ["upload", "cancel"], "additionalProperties": false}
            ]
        }
    }));
}
/// D-TAX-STABLECOIN-QUESTION: the web asks "treat stablecoins as fiat" for no served country, and the report reads the flag
/// only where it is asked (`tax::prepare`), so generate_tax_report says so instead of "relevant for AT". The property stays:
/// a client sending it is not refused.
pub const TAX_STABLECOIN: &str = "Accepted for compatibility and ignored: every supported country treats stablecoins as crypto";
/// D-TAX-PL-DECLARED-CARRY: the web export form's PL field, as generate_tax_report's optional `pl_carried_costs`.
pub const TAX_PL_CARRY: &str = "PL only: column d of PIT-38 you declare for this year, in PLN (a dot, at most 2 decimals): for 2019 the costs incurred before 2019 and never deducted, for later years the unused costs from column f of your previous PIT-38. null or \"\" clears it (column d is then carried from the year before); omitted keeps what is saved, also from the web export form.";
/// D-API-ACCOUNT-ID (#710, PLAN-710-6 §4.5): the tools that name an exchange's account take its optional `account_id`.
pub const ACCOUNT_ID_TOOLS: [&str; 14] = ["get_exchange_balances", "list_open_orders", "market_buy", "market_sell", "limit_buy", "limit_sell", "cancel_order",
    "create_bot", "create_index_bot", "create_signal_bot", "update_bot_settings", "create_rule", "list_account_transactions", "export_transactions_csv"];
pub const ACCOUNT_ID: &str = "The account of the exchange (account_id from list_exchanges). Needed when the exchange has more than one account.";
/// D-API-INGREDIENTS (PLAN index-as-ingredient slice 7): the web's ingredient operations on update_bot_settings, after
/// `allocations`, and create_bot's `indexes`, after `assets`; each property listed here exactly (mcp_contract.rs pins them).
pub fn ingredient_properties() -> Vec<(&'static str, &'static str, Value)> {
    let text = |description: &str| json!({"type": "string", "description": description});
    let number = json!({"type": ["number", "string"]});
    vec![
        ("update_bot_settings", "add_index", text("Basket bots: add an index (an id from list_indices) as an ingredient at 0%; set its weight with index_groups. One operation (add_index, remove_index, change_index, ungroup_index) per call.")),
        ("update_bot_settings", "remove_index", text("Basket bots: remove an index ingredient by its id (get_bot_details lists them).")),
        ("update_bot_settings", "change_index", json!({"type": "object", "description": "Basket bots: replace the index ingredient `from` by the index `to` (an id from list_indices), keeping its weight.",
            "properties": {"from": {"type": "string"}, "to": {"type": "string"}}, "required": ["from", "to"], "additionalProperties": false})),
        ("update_bot_settings", "ungroup_index", text("Basket bots: Custom allocation. The index ingredient (or \"*\": every one) becomes its current members as plain assets at their current shares.")),
        ("update_bot_settings", "index_groups", json!({"type": "object", "description": "Basket bots: settings per index ingredient, by its id: weight (percent, as allocations), num_coins (how many of its assets to hold), allocation_flattening (0 = market cap, 1 = equal). Only the fields you pass change.",
            "additionalProperties": {"type": "object", "properties": {"weight": number, "num_coins": number, "allocation_flattening": number}, "additionalProperties": false}})),
        ("create_bot", "indexes", json!({"type": ["string", "array"], "description": "Basket: indexes (ids from list_indices) as ingredients beside assets, e.g. 'top-coins:50' or ['top-coins'], weights as in assets (all ingredients weighted summing to 100, or none for an equal split). One index alone is an index bot: use create_index_bot."})),
    ]
}
fn ingredients(data: &mut Value) {
    for (tool, after) in [("update_bot_settings", "allocations"), ("create_bot", "assets")] {
        let added: Vec<(&str, Value)> = ingredient_properties().into_iter().filter(|(t, _, _)| *t == tool).map(|(_, n, v)| (n, v)).collect();
        let Some(props) = data["tools"].as_array_mut().and_then(|tools| tools.iter_mut().find(|t| t["name"] == tool)).and_then(|t| t["inputSchema"]["properties"].as_object_mut()) else { continue };
        let mut rebuilt = serde_json::Map::new();
        for (k, v) in std::mem::take(props) {
            let here = k == after;
            rebuilt.insert(k, v);
            if here { for (n, v) in &added { rebuilt.insert((*n).into(), v.clone()); } }
        }
        *props = rebuilt;
    }
}
fn account_ids(data: &mut Value) {
    let Some(tools) = data["tools"].as_array_mut() else { return };
    for tool in tools.iter_mut().filter(|t| ACCOUNT_ID_TOOLS.iter().any(|n| t["name"] == *n)) {
        tool["inputSchema"]["properties"]["account_id"] = json!({"type": ["integer", "null"], "description": ACCOUNT_ID});
    }
}
fn tax_stablecoin(data: &mut Value) {
    let Some(tool) = data["tools"].as_array_mut().and_then(|tools| tools.iter_mut().find(|t| t["name"] == "generate_tax_report")) else { return };
    tool["inputSchema"]["properties"]["stablecoin_as_fiat"]["description"] = json!(TAX_STABLECOIN);
    tool["inputSchema"]["properties"]["pl_carried_costs"] = json!({"type": ["string", "number", "null"], "description": TAX_PL_CARRY});
}
/// D-KNOWN-PRICE-READ-ONLY: a price can be set only where the tracker has none (`price_known` otherwise).
pub const SET_TRANSACTION_PRICE: &str = "State the USD price of one account transaction the tracker could not price (a deposit, a gift, an airdrop with no price for its day). Only a missing price can be set; a row the tracker already prices is refused. Empty clears a stated price. Tiles, chart and tax reports use it.";
fn known_price(data: &mut Value) {
    let Some(tool) = data["tools"].as_array_mut().and_then(|tools| tools.iter_mut().find(|t| t["name"] == "set_transaction_price")) else { return };
    tool["description"] = json!(SET_TRANSACTION_PRICE);
}
/// The schemas as recorded from 2.x, before the description overlay and listed additions.
pub fn recorded() -> Value { serde_json::from_str(include_str!("metadata.json")).unwrap_or(Value::Null) }
/// D-MCP-COND-KINDS: update_bot_settings' rule fields say which bot kinds take them (conditions::support), where this build
/// runs a rule on an index or signal bot that 2.x's does not have: the only change to the recorded schemas. A signal bot
/// watches its own pair (no subject field).
fn rule_kinds(data: &mut Value) {
    use crate::engine::conditions::{support, Support};
    use crate::web::bot::Kind;
    let Some(tool) = data["tools"].as_array_mut().and_then(|tools| tools.iter_mut().find(|t| t["name"] == "update_bot_settings")) else { return };
    let Some(fields) = tool["inputSchema"]["properties"].as_object_mut() else { return };
    for (name, schema) in fields.iter_mut() {
        let Some((rule, selling)) = crate::web::bot::draft::field_rule(name) else { continue };
        let index = support(Kind::Index, rule, selling, "pause") == Support::Implemented;
        let signal = support(Kind::Signal, rule, selling, "pause") == Support::Implemented && !name.ends_with("_in_ticker_id");
        if !index && !signal { continue; }
        let Some(text) = schema["description"].as_str() else { continue };
        let kinds = match (index, signal) { (true, true) => "Basket, index and signal bots", (true, false) => "Basket and index bots", _ => "Basket and signal bots" };
        let text = if name.ends_with("_in_ticker_id") {
            text.replace("Basket bots: the ticker id of the member it watches (get_bot_details lists them).",
                         "Basket and index bots: the ticker id of the member it watches (get_bot_details lists them); an index bot's may be a former member.")
        } else if name.ends_with("_mode") { format!("{text} {kinds}; flip is for basket bots only.") }
        else { format!("{text} {kinds}.") };
        schema["description"] = json!(text);
    }
}
fn matches_type(value: &Value, kind: &str) -> bool {
    match kind { "object" => value.is_object(), "array" => value.is_array(), "string" => value.is_string(), "number" => value.is_number(), "integer" => value.as_f64().is_some_and(|v| v.fract() == 0.0), "boolean" => value.is_boolean(), "null" => value.is_null(), _ => false }
}
pub fn validate(value: &Value, schema: &Value, path: &str) -> Vec<String> {
    let mut errors = vec![];
    if schema == &Value::Bool(false) { return vec![format!("object property at `{path}` is a disallowed additional property")]; }
    if let Some(kind) = schema.get("type") {
        let types: Vec<&str> = kind.as_str().map(|s| vec![s]).unwrap_or_else(|| kind.as_array().into_iter().flatten().filter_map(Value::as_str).collect());
        if !types.iter().any(|k| matches_type(value,k)) {
            errors.push(format!("value at {} is not {}", if path.is_empty(){"root".to_string()}else{format!("`{path}`")}, if types.len() == 1 { format!("a{} {}", if ["object","array","integer"].contains(&types[0]) {"n"} else {""},types[0]) } else {format!("one of the types: [{}]",types.iter().map(|s|format!("\"{s}\"")).collect::<Vec<_>>().join(", "))}));
        }
    }
    if schema["format"]=="uri" && value.as_str().is_some_and(|v| crate::web::oauth::Uri::parse(v).is_none_or(|u|u.scheme.is_none())) {errors.push(format!("value at `{path}` does not match format: uri"));}
    if let Some(variants) = schema["anyOf"].as_array() {
        let all: Vec<_> = variants.iter().map(|s| validate(value,s,path)).collect();
        if all.iter().all(|e| !e.is_empty()) { errors.extend(all.into_iter().flatten()); }
    }
    if let Some(fixed) = schema.get("const") { if fixed != value { errors.push(format!("value at `{path}` is not: {fixed}")); } }
    if let Some(variants) = schema["enum"].as_array() { if !variants.contains(value) { errors.push(format!("value at `{path}` is not one of: [{}]", variants.iter().map(Value::to_string).collect::<Vec<_>>().join(", "))); } }
    if let Some(items) = value.as_array() { if let Some(s) = schema.get("items") { for (i,v) in items.iter().enumerate() { errors.extend(validate(v,s,&format!("{path}/{i}"))); } } }
    if let Some(object) = value.as_object() {
        for (key,s) in schema["properties"].as_object().into_iter().flatten() {
            if let Some(v)=object.get(key) {let p=format!("{path}/{}",key.replace('~',"~0").replace('/',"~1")); errors.extend(validate(v,s,&p));}
        }
        for (key,v) in object {
            if schema["properties"].get(key).is_none() {
                let p=format!("{path}/{}",key.replace('~',"~0").replace('/',"~1"));
                if let Some(s)=schema.get("additionalProperties") {errors.extend(validate(v,s,&p));}
            }
        }
    }
    if let Some(required) = schema["required"].as_array().filter(|_| value.is_object()) {
        let missing: Vec<_> = required.iter().filter_map(Value::as_str).filter(|k| value.get(k).is_none()).collect();
        if !missing.is_empty() { errors.push(format!("object at {} is missing required properties: {}", if path.is_empty(){"root".to_string()}else{format!("`{path}`")},missing.join(", "))); }
    }
    let mut unique = vec![];
    for error in errors { if !unique.contains(&error) {unique.push(error);} }
    unique
}
pub fn valid_envelope(v: &Value) -> bool {
    if !v.is_object() || v["jsonrpc"] != "2.0" {return false;}
    let valid_id = |id: &Value| id.is_string() || id.as_f64().is_some_and(|v| v.fract() == 0.0);
    if v.get("id").is_some_and(|id| !valid_id(id)) {return false;}
    if v.get("method").is_some() {
        v["method"].is_string() && v.get("params").is_none_or(Value::is_object) && v.get("result").is_none() && v.get("error").is_none()
    } else if v.get("id").is_some() && v.get("params").is_none() {
        (v["result"].is_object() && v.get("error").is_none()) || (v.get("result").is_none() && v["error"]["code"].is_i64() && v["error"]["message"].is_string())
    } else { false }
}
pub fn params_error(v: &Value) -> Option<(i64,String)> {
    let method = v["method"].as_str()?;
    let notification = v.get("id").is_none();
    let family = if notification {"notifications"} else {"requests"};
    let Some(schema) = metadata()[family].get(method) else {
        return notification.then(||(-32601,format!("Unsupported MCP notification method: {method}")));
    };
    let Some(params) = v.get("params") else {
        return metadata()[format!("required_{family}")].as_array().is_some_and(|a| a.contains(&json!(method)))
            .then(||(-32602,format!("Invalid params for {method}: params are required")));
    };
    let errors = validate(params,schema,"");
    (!errors.is_empty()).then(||(-32602,format!("Invalid params for {method}: {}",errors.join(", "))))
}
pub fn error(id: &Value, code: i64, message: &str) -> Value {json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})}
pub fn result(id: &Value, result: Value) -> Value {json!({"jsonrpc":"2.0","id":id,"result":result})}
pub fn tool_text(text: &str, failed: bool) -> Value {
    if failed {json!({"isError":true,"content":[{"type":"text","text":text}]})} else {json!({"content":[{"type":"text","text":text}]})}
}
