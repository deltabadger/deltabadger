use serde_json::{Map, Value};

#[derive(Clone, Debug, PartialEq)]
pub struct FieldError {
    pub field: String,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValidationContext { Update, Start }

#[derive(Clone, Debug, Default)]
pub struct JsonChanges {
    pub set: Map<String, Value>,
    pub remove: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct SaveEffects {
    pub settings: JsonChanges,
    pub transient: JsonChanges,
    pub settings_changed: bool,
    pub composition_changed: bool,
}

use super::{action_params, start, Asset, Bot, Exchange, For, Kind, Ticker};
use crate::engine::conditions::{support, Rule, Support, TRIGGERS};
use crate::web::wizard::index_create;
use crate::enums::BotStatus;
use crate::v2::BigDec;
use crate::web::{format, i18n, WebError};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension};
use serde_json::json;

/// Keep the lock-time row and the load-time defaults separate. No method in this module writes
/// SQL, runs a job, calls a venue, or makes a renderability decision about a rejected form.
#[derive(Clone, Debug)]
pub struct Draft {
    pub original: Bot,
    pub raw_settings: Map<String, Value>,
    pub raw_transient: Map<String, Value>,
    pub baseline: Map<String, Value>,
    pub candidate: Bot,
    pub submitted_label: Option<Value>,
    pub submitted_exchange_id: Option<Value>,
    pub parsed: Map<String, Value>,
    pub errors: Vec<FieldError>,
    pub sliders: Option<Value>,
    pub submitted: Map<String, Value>,
    /// The zone 2.x's Time.current is in when this save runs: the caller's own over MCP (ActionMCP sets it),
    /// UTC on the web. The *_enabled_at callbacks store their time in it.
    pub callback_zone: Option<String>,
    /// `errors` as the last validate added them, before it grouped them by field: ActiveModel's full_messages order,
    /// which BotApi's create answers in.
    pub added: Vec<FieldError>,
    parse_errors: Vec<FieldError>,
    /// What this save switches on although its exchange only buys.
    unsupported: Vec<String>,
    exchange_missing: bool,
    /// #710: the account a posted `account_id` names (the bot page's switch menu, with 2+ accounts on an exchange); the
    /// candidate's exchange is its exchange. None: the posted exchange's number 1, or the bot's own account.
    pub account: Option<crate::identity::Account>,
    /// The switch the posted exchange and account resolved to (`identity::pick_switch`); None: neither was posted.
    pub switch: Option<crate::identity::Switch>,
    error_codes: Vec<(String, String, String)>,
    /// A notice the save's response carries beside its result (the sell side switched off as the last group went).
    pub notice: Option<String>,
}

/// A handler must distinguish submitted invalidity (422) from a database failure (500).
#[derive(Debug)]
pub enum ParseError { Invalid(String), Database(WebError) }
impl ParseError {
    pub fn status(&self) -> axum::http::StatusCode {
        match self { Self::Invalid(_) => axum::http::StatusCode::UNPROCESSABLE_ENTITY, Self::Database(_) => axum::http::StatusCode::INTERNAL_SERVER_ERROR }
    }
}

fn failure(message: &str) -> WebError { super::data(message.to_owned()) }
fn present(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        _ => true,
    }
}
fn text(value: &Value) -> String {
    match value { Value::Null => String::new(), Value::String(s) => s.clone(), other => other.to_string() }
}

fn numeric(value: &Value, integer: bool) -> Result<Value, WebError> {
    action_params::numeric(value, integer).map_err(|e| failure(match e {
        action_params::NumericError::Shape => "numeric parameter has the wrong shape",
        action_params::NumericError::Bound => "numeric parameter exceeds its bound",
    }))
}

fn percentage(value: &Value) -> Result<Value, WebError> {
    let n = numeric(value, false)?.as_f64().ok_or_else(|| failure("percentage is not numeric"))?;
    Ok(json!(format::Num::Float(n / 100.0).round(4).to_f()))
}

/// Draft::load's bounds on the stored columns: each at most 65 536 bytes as stored, an object, within the parameter tree's
/// depth and leaf bounds. The writer checks an ingredient operation's persisted row with the same (Codex slice 3 r1 #6).
pub(crate) fn loadable(settings: &str, transient: &str) -> Option<(Map<String, Value>, Map<String, Value>)> {
    if settings.len() > 65_536 || transient.len() > 65_536 { return None; }
    let raw_settings = super::object(settings, "bots.settings").ok()?;
    let raw_transient = super::object(transient, "bots.transient_data").ok()?;
    for values in [&raw_settings, &raw_transient] { action_params::validate(&Value::Object(values.clone())).ok()?; }
    Some((raw_settings, raw_transient))
}

impl Draft {
    /// Call inside the writer's BEGIN IMMEDIATE. Ownership/type/deletion are checked in SQL
    /// before loading associations, defaults, or any guard reason.
    pub fn load(c: &Connection, owner: i64, id: i64, locale: &str) -> Result<Option<Self>, WebError> {
        let row = c.query_row("SELECT settings, transient_data FROM bots WHERE id = ?1 AND user_id = ?2 AND status <> 3 AND type IN ('Bots::DcaMultiAsset', 'Bots::DcaIndex')",
            (id, owner), |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).optional()?;
        let Some((raw, transient)) = row else { return Ok(None) };
        // Bound stored input before loading associations or cloning a renderable model.
        let (raw_settings, raw_transient) = loadable(&raw, &transient).ok_or_else(start::history_error)?;
        // D-LOAD-EXITED-ROWS: the bound counts current members only (exited rows only accumulate; `Bot::find` loads the newest
        // 1000 of them). A grouped row's members are the engine's to write and may outgrow it (two `hold_all` groups): it
        // loads a bounded set (`Bot::find`), so a save can always shrink it (PLAN index-as-ingredient §5, Codex slice 3 r1 #7).
        if !super::stored_groups(&raw_settings) {
            let members: i64 = c.query_row("SELECT count(*) FROM (SELECT 1 FROM bot_index_assets WHERE bot_id=?1 AND in_index=1 LIMIT 1001)", [id], |r| r.get(0))?;
            if members > 1000 { return Err(start::history_error()); }
        }
        let Some(bot) = Bot::find(c, owner, id, For::Page, locale)? else { return Ok(None) };
        let mut draft = Self::from_bot(bot);
        draft.raw_settings = raw_settings;
        draft.raw_transient = raw_transient;
        Ok(Some(draft))
    }

    pub fn from_bot(bot: Bot) -> Self {
        Self { raw_settings: bot.settings.clone(), raw_transient: bot.transient.clone(), baseline: bot.settings.clone(), candidate: bot.clone(), original: bot,
            unsupported: vec![], submitted_label: None, submitted_exchange_id: None, parsed: Map::new(), errors: vec![], sliders: None, submitted: Map::new(), callback_zone: None, added: vec![], parse_errors: vec![], exchange_missing: false, account: None, switch: None, error_codes: vec![], notice: None }
    }

    /// This draft's candidate as an unsaved change of `stored`: dirty tracking reads the stored row.
    pub(super) fn as_unsaved_of(&mut self, stored: &Bot) {
        self.raw_settings = stored.settings.clone();
        self.raw_transient = stored.transient.clone();
        self.original = stored.clone();
    }

    /// Whether this save moves the bot to another exchange or another account of its exchange (#710).
    pub(super) fn moves(&self, c: &Connection) -> Result<bool, WebError> {
        Ok(self.original.exchange.id != self.candidate.exchange.id
            || match self.account { Some(a) => crate::identity::Account::of_bot(c, self.candidate.id)? != Some(a), None => false })
    }

    /// The posted switch's refusal (PLAN-710-6 §4.3), checked before anything is written: `Some(None)` a 404, `Some(Some)`
    /// the 422 naming the accounts.
    pub fn switch_refusal(&self) -> Option<Option<String>> {
        match &self.switch {
            Some(crate::identity::Switch::NotFound) => Some(None),
            Some(crate::identity::Switch::Ambiguous(list)) => Some(Some(crate::identity::Pick::required(&self.candidate.exchange.name, list))),
            _ => None,
        }
    }

    pub fn parse(&mut self, c: &Connection, params: &Value, zone: &str, now: DateTime<Utc>) -> Result<(), ParseError> {
        self.submitted = params.as_object().cloned().unwrap_or_default();
        match self.parse_inner(c, params, zone, now) {
            Ok(()) if self.parse_errors.is_empty() => Ok(()),
            Ok(()) => { self.errors = self.parse_errors.clone(); Err(ParseError::Invalid("invalid numeric settings".into())) }
            Err(WebError::Engine(crate::engine::EngineError::Data(message))) => {
                if self.parse_errors.is_empty() { self.parse_errors.push(FieldError { field: "settings".into(), message: message.clone() }); }
                self.errors = self.parse_errors.clone();
                Err(ParseError::Invalid(message))
            }
            Err(error) => Err(ParseError::Database(error)),
        }
    }

    fn parse_inner(&mut self, c: &Connection, params: &Value, zone: &str, now: DateTime<Utc>) -> Result<(), WebError> {
        action_params::validate(params).map_err(|_| failure("invalid settings parameter tree"))?;
        let fields = params.as_object().ok_or_else(|| failure("settings parameters are not an object"))?;
        let basket = self.candidate.kind == Kind::Basket;
        self.parsed.clear();
        let (parsed, errors) = parse_fields(self.candidate.kind, fields, zone, now)?;
        self.parsed = parsed;
        self.parse_errors.extend(errors);
        if basket { self.parse_lone_group(fields)?; self.parse_allocations(c, fields)?; }
        else if let Some(coins) = fields.get("num_coins").filter(|v| present(v)) {
            let count = numeric(coins, true)?;
            let rendered = fields.get("num_coins_rendered").filter(|v| present(v)).map(|v| numeric(v, true)).transpose()?;
            if rendered.as_ref() != Some(&count) {
                let ceiling = fields.get("num_coins_ceiling").filter(|v| present(v)).map(|v| numeric(v, true)).transpose()?.and_then(|v| v.as_i64()).unwrap_or(self.candidate.max_coins());
                self.parsed.insert("hold_all".into(), json!(count.as_i64().is_some_and(|n| n >= ceiling)));
                self.parsed.insert("num_coins".into(), count);
            }
        }
        if self.candidate.exchange.class == "Exchanges::Hyperliquid" { self.parsed.insert("limit_ordered".into(), json!(true)); }
        self.candidate.settings.extend(self.parsed.clone());
        if let Some(label) = fields.get("label").filter(|v| present(v)) {
            self.submitted_label = Some(label.clone()); self.candidate.label = text(label);
        }
        // #710 (PLAN-710-6 §4.3): the posted exchange and account resolved once, before anything is written (`pick_switch`).
        let posted_exchange = match fields.get("exchange_id").filter(|v| !v.is_null()) {
            None => None,
            Some(exchange) => { self.submitted_exchange_id = Some(exchange.clone()); Some(match exchange { Value::Bool(b) => i64::from(*b), _ => numeric(exchange, true)?.as_i64().unwrap_or(0) }) }
        };
        let posted_account = fields.get("account_id").filter(|v| !v.is_null()).map(|v| crate::web::bot_api::orders::account_id(v).unwrap_or(0));
        if posted_exchange.is_some() || posted_account.is_some() {
            let owner: Option<i64> = c.query_row("SELECT user_id FROM bots WHERE id = ?1", [self.candidate.id], |r| r.get(0)).optional()?;
            let switch = match owner { Some(owner) => crate::identity::pick_switch(c, owner, self.candidate.id, posted_exchange, posted_account)?, None => crate::identity::Switch::NotFound };
            let exchange = match &switch {
                crate::identity::Switch::To(a) => Some((a.exchange_id, a.id)),
                crate::identity::Switch::Keep => posted_exchange.map(|e| (e, None)).or(posted_account.map(|_| (self.candidate.exchange.id, None))),
                crate::identity::Switch::Ambiguous(_) => posted_exchange.map(|e| (e, None)),
                crate::identity::Switch::NotFound => None,
            };
            let found = match exchange {
                Some((id, account)) => {
                    let number = crate::identity::label_number_sql(&account.map_or_else(|| "NULL".to_string(), |a| a.to_string()));
                    c.query_row(&format!("SELECT id, name, type, maker_fee, {number} FROM exchanges WHERE id = ?1"), [id], |r| Ok(Exchange {
                        id: r.get(0)?, name: r.get::<_, Option<String>>(1)?.unwrap_or_default(), class: r.get::<_, Option<String>>(2)?.unwrap_or_default(), maker_fee: r.get(3)?, number: r.get(4)?,
                    })).optional()?
                }
                None => None,
            };
            if posted_account.is_some() { self.submitted_exchange_id = Some(json!(found.as_ref().map_or(0, |e| e.id))); }
            self.exchange_missing = found.is_none();
            // Kept on its own exchange, the candidate keeps the bot's account's name.
            let number = self.candidate.exchange.number;
            self.candidate.exchange = found.unwrap_or(Exchange { id: posted_exchange.unwrap_or(0), name: String::new(), class: String::new(), maker_fee: None, number: None });
            if switch == crate::identity::Switch::Keep { self.candidate.exchange.number = number; }
            self.account = switch.to().filter(|_| !self.exchange_missing);
            self.switch = Some(switch);
        }
        self.switch_off_unsupported(fields);
        self.refresh(c)?;
        // D-IDX-SUBJECT-DEFAULT: a rule an index bot's save switches on with no subject posted is given the default one.
        if self.candidate.kind == Kind::Index {
            for (rule, prefix) in TRIGGERS {
                let (switch, subject) = (format!("{prefix}ed"), format!("{prefix}_in_ticker_id"));
                if support(Kind::Index, rule, false, "pause") != Support::Implemented || self.parsed.contains_key(&subject) { continue; }
                if self.raw_settings.get(&switch) != Some(&json!(true)) && self.candidate.settings.get(&switch) == Some(&json!(true)) {
                    match default_subject(c, &self.candidate)? {
                        Some(id) => { self.candidate.settings.insert(subject, json!(id)); }
                        None => { self.candidate.settings.shift_remove(&subject); }
                    }
                }
            }
        }
        Ok(())
    }

    /// On an exchange that only buys, whatever its pages do not show and the engine refuses is switched off by the save, so
    /// nothing unseen keeps the bot from starting. What this save switches on itself is refused (`refuse_unsupported`). A bot
    /// that sells is not turned around: `validate` refuses its move.
    pub(super) fn switch_off_unsupported(&mut self, fields: &Map<String, Value>) {
        if !self.candidate.buys_only() { return; }
        let mut off = vec!["limit_ordered".to_string(), "rebalance_enabled".into()];
        for (rule, prefix) in TRIGGERS {
            let (action, mode) = (format!("{prefix}_action"), format!("{prefix}_mode"));
            if self.candidate.text(&action) == Some("start_selling") {
                if fields.contains_key(&mode) { self.unsupported.push(mode); continue; }
                self.candidate.settings.insert(action, json!("pause"));
                off.push(format!("{prefix}ed"));
            }
            if rule != Rule::Price && !self.candidate.candle_rules() { off.extend([format!("{prefix}ed"), format!("sell_{prefix}ed")]); }
        }
        for key in off {
            // As the engine's refusals read a switch: 2.x may have stored 1 or "true".
            if !self.candidate.setting(&key).is_some_and(crate::engine::eligibility::set) { continue; }
            // The price rule itself runs there: one posted on stays on, without its turn to selling.
            if !fields.contains_key(&key) { self.candidate.settings.insert(key, json!(false)); }
            else if key != "price_limited" { self.unsupported.push(key); }
        }
    }

    fn refuse_unsupported(&mut self, locale: &str) {
        for key in std::mem::take(&mut self.unsupported) {
            let reason = format!("{key} on {}", crate::engine::eligibility::ONLY_BUYS);
            self.add("base", i18n::text(locale, "engine.write_refused", &[("reason", i18n::Arg::Text(&reason))]));
        }
    }

    /// PLAN index-as-ingredient slice 4a: the index form's flat fields on a basket stored as one index group, read as an index
    /// bot reads them and written onto its group: a count only when it differs from the one rendered (`hold_all` from the
    /// ceiling the page drew), so an unchanged repost keeps both exactly. On any other basket they are refused.
    fn parse_lone_group(&mut self, fields: &Map<String, Value>) -> Result<(), WebError> {
        if !action_params::LONE_GROUP_SCALARS.iter().any(|key| fields.get(*key).is_some_and(present)) { return Ok(()); }
        let Some(mut group) = super::lone_group_of(&self.candidate.settings) else { return Err(failure("index fields on a bot that follows no single index")) };
        index_edits(&mut group, fields, Some(self.candidate.max_coins()))?;
        let list = self.candidate.settings.get_mut("index_groups").and_then(Value::as_array_mut).ok_or_else(|| failure("index_groups"))?;
        let at = list.iter().position(Value::is_object).ok_or_else(|| failure("index_groups"))?;
        list[at] = Value::Object(group);
        Ok(())
    }

    fn parse_allocations(&mut self, c: &Connection, fields: &Map<String, Value>) -> Result<(), WebError> {
        let mut allocations = self.candidate.settings.get("allocations").and_then(Value::as_object).cloned().unwrap_or_default();
        let mut changed = false;
        if let Some(value) = fields.get("allocations").filter(|v| present(v)) {
            let weights = value.as_object().ok_or_else(|| failure("allocations must be an object"))?;
            if weights.len() > 1000 { return Err(failure("allocation work budget exceeded")); }
            self.sliders = Some(value.clone());
            let stored = std::mem::take(&mut allocations);
            for (key, value) in weights {
                let n = numeric(&json!(text(value).replace(',', ".")), false)?.as_f64().ok_or_else(|| failure("allocation is not numeric"))?;
                // PLAN index-as-ingredient slice 5 (Codex #2): on a grouped basket, the value the page drew for the stored weight
                // keeps it exactly (99.96 % is drawn 100.0 and must not round on an amount edit).
                let drawn = |w: &Value| crate::web::format::float_round(self.candidate.shown_share(key.parse().ok(), None, weight_of(w)) * 100.0, 1);
                if let Some(kept) = stored.get(key).filter(|w| self.candidate.grouped() && drawn(w) == n) { allocations.insert(key.clone(), kept.clone()); continue; }
                allocations.insert(key.clone(), if n < 0.0 { json!(0) } else if n > 100.0 { json!(1) } else { json!(n / 100.0) });
            }
            changed = true;
        }
        for key in ["add_asset_id", "remove_asset_id"] {
            if let Some(value) = fields.get(key).filter(|v| present(v)) {
                let id = numeric(value, true)?.to_string();
                if key == "add_asset_id" { allocations.entry(id).or_insert(json!(0.0)); }
                else { allocations.shift_remove(&id); }
                changed = true;
            }
        }
        // PLAN index-as-ingredient §6.2: a group's fields, by its external id; an id the bot does not hold (a plain basket
        // holds none) is refused, so no post gives a basket its first group.
        let mut groups: Option<Vec<Map<String, Value>>> = self.candidate.settings.get("index_groups").and_then(Value::as_array)
            .map(|list| list.iter().map(|g| g.as_object().cloned().unwrap_or_default()).collect());
        let mut groups_changed = false;
        if let Some(value) = fields.get("index_groups").filter(|v| present(v)) {
            let posted = value.as_object().ok_or_else(|| failure("index_groups must be an object"))?;
            let list = groups.as_mut().ok_or_else(|| failure("index group not in this bot"))?;
            for (id, edits) in posted {
                let edits = edits.as_object().ok_or_else(|| failure("index group fields must be an object"))?;
                let group = list.iter_mut().find(|g| crate::engine::composition::external_id(Some(g)) == id).ok_or_else(|| failure("index group not in this bot"))?;
                if let Some(weight) = edits.get("weight").filter(|v| present(v)) {
                    let n = numeric(&json!(text(weight).replace(',', ".")), false)?.as_f64().ok_or_else(|| failure("index group weight is not numeric"))?;
                    // The drawn value of the stored weight keeps it exactly (Codex slice 5 #2).
                    let stored = crate::engine::composition::Group::from_settings(Some(group)).weight;
                    let drawn = crate::web::format::float_round(self.candidate.shown_share(None, Some(id), stored) * 100.0, 1);
                    if drawn != n { group.insert("weight".into(), if n < 0.0 { json!(0) } else if n > 100.0 { json!(1) } else { json!(n / 100.0) }); }
                }
                // The index form's count rule (slice 5: the sheet posts what it drew), the ceiling read from the index's
                // bound when none is posted.
                let bounded = group_bound(c, group)?;
                index_edits(group, edits, bounded)?;
            }
            groups_changed = true;
        }
        if fields.get("normalize_allocations").is_some_and(|v| matches!(text(v).as_str(), "1" | "true")) {
            match groups.as_mut() {
                None => normalize(&mut allocations)?,
                // Normalize covers every ingredient, the assets' and the groups' weights as one set, each scaled exactly (no
                // rounding to the slider's 0.1 %: 99.96 % and 0.04 % stay apart; Codex slice 3 r2 #4). All zero: equal.
                Some(list) => {
                    let read = |v: Option<&Value>| v.map_or(Ok(0.0), |v| numeric(v, false).map(|n| n.as_f64().unwrap_or(0.0).max(0.0)));
                    let assets = allocations.values().map(|v| read(Some(v))).collect::<Result<Vec<_>, _>>()?;
                    let weights = list.iter().map(|g| read(g.get("weight"))).collect::<Result<Vec<_>, _>>()?;
                    let total = super::float_sum(assets.iter().chain(&weights).copied());
                    let count = (assets.len() + weights.len()) as f64;
                    let scale = |w: f64| if total > 0.0 && total.is_finite() { w / total } else { 1.0 / count };
                    for (value, w) in allocations.values_mut().zip(assets) { *value = json!(scale(w)); }
                    for (group, w) in list.iter_mut().zip(weights) { group.insert("weight".into(), json!(scale(w))); }
                    groups_changed = true;
                }
            }
            changed = true;
        }
        if changed { self.parsed.insert("allocations".into(), Value::Object(allocations)); }
        if groups_changed { self.parsed.insert("index_groups".into(), Value::Array(groups.unwrap_or_default().into_iter().map(Value::Object).collect())); }
        Ok(())
    }

    pub(super) fn refresh(&mut self, c: &Connection) -> Result<(), WebError> {
        let quote = self.candidate.settings.get("quote_asset_id").and_then(Value::as_i64);
        self.candidate.quote_asset = quote.map(|id| Asset::find(c, id)).transpose()?.flatten();
        if self.candidate.kind == Kind::Basket {
            self.candidate.base_assets.clear();
            for (id, _) in self.candidate.allocations() {
                if let Some(asset) = Asset::find(c, id)? { self.candidate.base_assets.push(asset); }
            }
        }
        let ids: Vec<i64> = self.candidate.allocations().iter().map(|(id, _)| *id).chain(self.candidate.memberships.iter().map(|m| m.asset.id)).collect();
        self.candidate.tickers = Ticker::all(c, "t.exchange_id = ?1 AND +t.quote_asset_id IS ?2 AND t.available = 1 AND t.trading_enabled = 1", &[&self.candidate.exchange.id, &quote])?
            // A grouped candidate reads the universe at the quote, as `Bot::find` does (PLAN index-as-ingredient §5).
            .into_iter().filter(|t| self.candidate.kind == Kind::Index || self.candidate.grouped() || ids.contains(&t.base_asset_id)).collect();
        Ok(())
    }

    pub fn error_sentence(&self, locale: &str) -> String {
        let messages: Vec<&str> = self.errors.iter().map(|e| e.message.as_str()).collect();
        sentence(&messages, locale)
    }
}

/// Bot#parse_params of the settings form (and of what BotApi posts for it): the fields `form_field` admits for `kind`, cast
/// as the page's parser casts them; what does not cast is kept as posted with its error. One parser for every kind: the
/// signal bot's rule fields go through it too (D-SIG-CONDITIONS).
pub(super) fn parse_fields(kind: Kind, fields: &Map<String, Value>, zone: &str, now: DateTime<Utc>) -> Result<(Map<String, Value>, Vec<FieldError>), WebError> {
    let (mut parsed, mut errors) = (Map::new(), vec![]);
    // Actual parse_params output, deliberately narrower than stored_attributes / strong params.
    for (key, value) in fields {
        if !form_field(kind, key) { continue; }
        let explicit_null = matches!(key.as_str(), "start_at" | "rebalance_threshold" | "sell_amount" | "sell_quote_amount");
        if key == "rebalance_enabled" { parsed.insert(key.clone(), json!(value.as_str().is_some_and(|s| matches!(s, "1" | "true")))); continue; }
        if key == "start_time_enabled" {
            if !value.is_null() && value.as_str() != Some("") { parsed.insert(key.clone(), json!(super::cast_boolean(Some(value)))); }
            continue;
        }
        if key == "start_at" { parsed.insert(key.clone(), crate::codec::parse_form_time(value, zone, now)?); continue; }
        if !present(value) {
            if explicit_null { parsed.insert(key.clone(), Value::Null); }
            continue;
        }
        let result = if key.ends_with("_mode") && trigger_field(key) {
            let Some(prefix) = key.strip_suffix("_mode") else { continue };
            let action = if value == "flip" { if prefix.starts_with("sell_") { "start_buying" } else { "start_selling" } } else { "pause" };
            parsed.insert(format!("{prefix}_action"), json!(action));
            if !prefix.ends_with("price_drop_limit") { parsed.insert(format!("{prefix}_timing_condition"), json!(if value == "restrict" { "while" } else { "after" })); }
            continue;
        } else if key.ends_with("ed") {
            Ok(json!(value.as_str().is_some_and(|s| matches!(s, "1" | "true"))))
        } else if key.ends_with("_id") || key.ends_with("_period") { numeric(value, true) }
        else if matches!(key.as_str(), "limit_order_pcnt_distance" | "price_drop_limit" | "sell_price_drop_limit" | "rebalance_threshold") { percentage(value) }
        else if matches!(key.as_str(), "quote_amount" | "smart_interval_quote_amount" | "smart_interval_base_amount" | "sell_amount" | "sell_quote_amount" | "quote_amount_limit" | "base_amount_limit") {
            action_params::accounting_numeric(value).map_err(|_| failure("accounting magnitude exceeds 2^53"))
        }
        else if matches!(key.as_str(), "quote_amount" | "smart_interval_quote_amount" | "smart_interval_base_amount" | "sell_amount" | "sell_quote_amount" | "quote_amount_limit" | "base_amount_limit" | "allocation_flattening")
            || key.ends_with("_range_lower_bound") || key.ends_with("_range_upper_bound") || matches!(key.as_str(), "price_limit" | "sell_price_limit" | "indicator_limit" | "sell_indicator_limit") { numeric(value, false) }
        else { Ok(value.clone()) };
        match result {
            Ok(value) => { parsed.insert(key.clone(), value); }
            Err(e) => {
                errors.push(FieldError { field: key.clone(), message: "is outside the supported numeric range or shape".into() });
                let _ = e;
                parsed.insert(key.clone(), value.clone());
            }
        }
    }
    Ok((parsed, errors))
}

/// The scalar settings one bot kind's `parse_params` reads (deliberately narrower than stored_attributes /
/// strong params). The settings form and the MCP adapter both ask this, so their field sets cannot drift.
pub(super) fn form_field(kind: Kind, key: &str) -> bool {
    if kind == Kind::Signal { return signal_rule_field(key); }
    let common = matches!(key, "quote_asset_id" | "quote_amount" | "interval" | "smart_intervaled" | "smart_interval_quote_amount" | "smart_interval_base_amount" |
        "limit_ordered" | "limit_order_pcnt_distance" | "start_time_enabled" | "start_time_mode" | "start_time_of_day" | "start_at" | "rebalance_enabled" | "rebalance_threshold");
    let basket_field = matches!(key, "weighting" | "sell_interval" | "sell_amount" | "sell_quote_amount" | "quote_amount_limited" | "quote_amount_limit" | "base_amount_limited" | "base_amount_limit")
        || trigger_field(key);
    common || (kind == Kind::Basket && basket_field) || (kind == Kind::Index && (key == "allocation_flattening" || index_rule_field(key)))
}

/// D-IDX-CONDITIONS / D-IDX-CAP: an index bot's page and API take the fields of the rules this build runs on it
/// (`conditions::support`): the cap and the buy side's price rule. 2.x's index bot has none.
fn index_rule_field(key: &str) -> bool {
    field_rule(key).is_some_and(|(rule, selling)| support(Kind::Index, rule, selling, "pause") == Support::Implemented)
}

/// D-SIG-CONDITIONS / D-SIG-CAP: a signal bot's page and API take the fields of the rules this build runs on it
/// (`conditions::support`), on both sides, without a subject: its rules watch its own pair.
pub(super) fn signal_rule_field(key: &str) -> bool {
    !key.ends_with("_in_ticker_id") && field_rule(key).is_some_and(|(rule, selling)| support(Kind::Signal, rule, selling, "pause") == Support::Implemented)
}

/// The rule a settings field belongs to, and whether it is the sell side's: the cap's two fields and every trigger field.
pub fn field_rule(key: &str) -> Option<(Rule, bool)> {
    if matches!(key, "quote_amount_limited" | "quote_amount_limit") { return Some((Rule::Cap, false)); }
    if !trigger_field(key) { return None; }
    let (selling, rest) = match key.strip_prefix("sell_") { Some(rest) => (true, rest), None => (false, key) };
    TRIGGERS.iter().filter(|(_, prefix)| rest.starts_with(prefix)).max_by_key(|(_, prefix)| prefix.len()).map(|(rule, _)| (*rule, selling))
}

/// What an index bot reads for a rule field its row lacks: a basket's `after_initialize` defaults
/// (Bot::QuoteAmountLimitable, Bot::PriceLimitable), read, never written; an index bot persists only its subject.
pub(super) fn index_defaults() -> Vec<(&'static str, Value)> {
    vec![("quote_amount_limited", json!(false)), ("quote_amount_limit", json!(1000)), ("price_limited", json!(false)), ("price_limit", json!(1_000_000)),
     ("price_limit_range_lower_bound", json!(0)), ("price_limit_range_upper_bound", json!(1_000_000)), ("price_limit_timing_condition", json!("while")),
     ("price_limit_value_condition", json!("below")),
     ("price_drop_limited", json!(false)), ("price_drop_limit", json!(0.2)), ("price_drop_limit_time_window_condition", json!("ath")),
     ("moving_average_limited", json!(false)), ("moving_average_limit_timing_condition", json!("while")), ("moving_average_limit_value_condition", json!("below")),
     ("moving_average_limit_in_ma_type", json!("sma")), ("moving_average_limit_in_timeframe", json!("one_day")), ("moving_average_limit_in_period", json!(9)),
     ("indicator_limited", json!(false)), ("indicator_limit", json!(30)), ("indicator_limit_timing_condition", json!("while")),
     ("indicator_limit_value_condition", json!("below")), ("indicator_limit_in_indicator", json!("rsi")), ("indicator_limit_in_timeframe", json!("one_day"))]
}

/// D-IDX-SUBJECT-DEFAULT: the ticker an index bot's rule watches when it is switched on with none named: of the members in
/// the index with a pair here (`bot.tickers`), the one with the highest target, ties in the index's order, then the lower
/// ticker id; with no member rows, the first coin `index_preview` shows. None when there is no such pair.
pub(super) fn default_subject(c: &Connection, bot: &Bot) -> Result<Option<i64>, WebError> {
    let pair = |asset: i64| bot.tickers.iter().filter(|t| t.base_asset_id == asset).map(|t| t.id).min();
    let order = |external_id: &str| bot.index.as_ref().and_then(|index| index.top_coins.iter().position(|id| id == external_id)).unwrap_or(usize::MAX);
    let mut members: Vec<(Option<BigDec>, usize, i64)> = bot.memberships.iter().filter(|m| m.in_index)
        .filter_map(|m| pair(m.asset.id).map(|ticker| (m.target_allocation.clone(), order(&m.asset.external_id), ticker))).collect();
    members.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    if let Some((_, _, ticker)) = members.first() { return Ok(Some(*ticker)); }
    if !bot.memberships.is_empty() { return Ok(None); }
    Ok(subject_tickers(c, bot)?.first().map(|t| t.id))
}

/// The tickers an index bot's rule may watch: its members' (composition_tickers), each a member's pair here when its row
/// holds another venue's or quote's (a save moving the bot); with no member rows yet (before the first composition), the
/// pairs here of the coins `index_preview` shows.
pub(super) fn subject_tickers(c: &Connection, bot: &Bot) -> Result<Vec<Ticker>, WebError> {
    let pair = |asset: i64| bot.tickers.iter().filter(|t| t.base_asset_id == asset).min_by_key(|t| t.id).cloned();
    if !bot.memberships.is_empty() {
        let quote = bot.settings.get("quote_asset_id").and_then(Value::as_i64);
        let here = |t: &Ticker| t.exchange_id == bot.exchange.id && Some(t.quote_asset_id) == quote;
        return Ok(bot.composition_tickers().into_iter().filter_map(|t| if here(t) { Some(t.clone()) } else { pair(t.base_asset_id) }).collect());
    }
    Ok(super::settings::index_preview(c, bot)?.iter().filter(|coin| coin.visible).filter_map(|coin| pair(coin.asset_id)).collect())
}

fn trigger_field(key: &str) -> bool {
    let key = key.strip_prefix("sell_").unwrap_or(key);
    for prefix in ["price_limit", "price_drop_limit", "moving_average_limit", "indicator_limit"] {
        if key == format!("{prefix}ed") || key == prefix && prefix != "moving_average_limit" { return true; }
        if let Some(suffix) = key.strip_prefix(prefix) {
            return match prefix {
                "price_limit" => matches!(suffix, "_range_lower_bound" | "_range_upper_bound" | "_value_condition" | "_in_ticker_id" | "_mode"),
                "price_drop_limit" => matches!(suffix, "_time_window_condition" | "_in_ticker_id" | "_mode"),
                "moving_average_limit" => matches!(suffix, "_value_condition" | "_in_ticker_id" | "_in_ma_type" | "_in_timeframe" | "_in_period" | "_mode"),
                _ => matches!(suffix, "_value_condition" | "_in_ticker_id" | "_in_indicator" | "_in_timeframe" | "_mode"),
            };
        }
    }
    false
}

pub(crate) fn normalize(weights: &mut Map<String, Value>) -> Result<(), WebError> {
    if weights.is_empty() { return Ok(()); }
    let mut values = weights.values().map(|v| numeric(v, false).and_then(|n| n.as_f64().ok_or_else(|| failure("allocation"))).map(|n| n.max(0.0))).collect::<Result<Vec<_>, _>>()?;
    values.iter().try_fold(0.0, |sum, value| {
        if *value > f64::MAX - sum { Err(failure("allocation total overflow")) } else { Ok(sum + value) }
    })?;
    let mut total = super::float_sum(values.iter().copied());
    if total <= 0.0 { values.fill(1.0); total = values.len() as f64; }
    let exact: Vec<f64> = values.iter().map(|n| n / total * 1000.0).collect();
    let mut units: Vec<u32> = exact.iter().map(|n| n.floor() as u32).collect();
    let remainder = 1000u32.checked_sub(units.iter().sum()).ok_or_else(|| failure("allocation rounding overflow"))?;
    let mut order: Vec<usize> = (0..values.len()).collect();
    order.sort_by(|a, b| {
        let fraction = |i: &usize| exact.get(*i).zip(units.get(*i)).map_or(0.0, |(e, u)| e - f64::from(*u));
        fraction(b).total_cmp(&fraction(a)).then(a.cmp(b))
    });
    for index in order.into_iter().take(remainder as usize) { if let Some(unit) = units.get_mut(index) { *unit += 1; } }
    for (value, unit) in weights.values_mut().zip(units) { *value = json!(f64::from(unit) / 1000.0); }
    Ok(())
}

/// `Array#to_sentence` in the locale's connectors.
pub(crate) fn sentence(messages: &[&str], locale: &str) -> String {
    let connector = |key: &str, fallback: &str| {
        let value = i18n::text(locale, key, &[]);
        if value.starts_with("Translation missing:") { fallback.to_owned() } else { value }
    };
    match messages {
        [] => String::new(), [one] => (*one).to_owned(), [a, b] => format!("{a}{}{b}", connector("support.array.two_words_connector", " and ")),
        many => match many.split_last() {
            Some((last, rest)) => format!("{}{}{last}", rest.join(&connector("support.array.words_connector", ", ")), connector("support.array.last_word_connector", ", and ")),
            None => String::new(),
        },
    }
}

impl Draft {
    fn add(&mut self, field: &str, message: String) {
        let error = FieldError { field: field.into(), message };
        if !self.errors.contains(&error) { self.errors.push(error); }
    }
    fn error(&mut self, locale: &str, field: &str, code: &str, count: Option<f64>) {
        let count = count.map(|n| if n.fract() == 0.0 { format!("{n:.0}") } else { format::float_to_s(n) });
        let code_key = (field.to_owned(), code.to_owned(), count.clone().unwrap_or_default());
        if self.error_codes.contains(&code_key) { return; }
        self.error_codes.push(code_key);
        let args = count.as_deref().map(|c| vec![("count", i18n::Arg::Text(c))]).unwrap_or_default();
        let kind = match self.candidate.kind { Kind::Basket => "bots/dca_multi_asset", Kind::Index => "bots/dca_index", Kind::Signal => "bots/signal" };
        let keys = vec![format!("activerecord.errors.models.{kind}.attributes.{field}.{code}"), format!("activerecord.errors.models.{kind}.{code}"), format!("activerecord.errors.models.bot.attributes.{field}.{code}"), format!("activerecord.errors.models.bot.{code}"),
            format!("activerecord.errors.messages.{code}"), format!("errors.attributes.{field}.{code}"), format!("errors.messages.{code}")];
        let mut message = None;
        for key in &keys {
            let found = i18n::text(locale, key, &args);
            if !found.starts_with("Translation missing:") { message = Some(found); break; }
        }
        self.errors.push(FieldError { field: field.into(), message: message.unwrap_or_else(|| format!("Translation missing. Options considered were:\n{}", keys.iter().map(|key| format!("- {locale}.{key}")).collect::<Vec<_>>().join("\n"))) });
    }
    fn read(&self, field: &str) -> Value {
        let value = self.candidate.settings.get(field);
        if field.ends_with("_action") { return value.filter(|v| present(v)).cloned().unwrap_or(json!("pause")); }
        if field == "direction" { return value.filter(|v| present(v)).cloned().unwrap_or(json!("buying")); }
        if field == "weighting" { return value.filter(|v| present(v)).cloned().unwrap_or(json!("manual")); }
        if field == "sell_interval" { return value.filter(|v| present(v)).cloned().unwrap_or_else(|| self.read("interval")); }
        if field == "sell_denomination" {
            return if self.candidate.one_asset() { value.filter(|v| present(v)).cloned().unwrap_or(json!("quote")) } else { json!("quote") };
        }
        if field == "rebalance_threshold" { return value.filter(|v| present(v)).map(|v| numeric(v, false).unwrap_or(Value::Null)).unwrap_or(json!(0.05)); }
        if let Some(value) = value.filter(|v| !v.is_null()) { return value.clone(); }
        if matches!(self.candidate.kind, Kind::Index | Kind::Signal) {
            if let Some((_, value)) = index_defaults().into_iter().find(|(key, _)| *key == field) { return value; }
        }
        sell_default(field)
    }
    fn inclusion(&mut self, locale: &str, field: &str, allowed: &[&str]) {
        if !self.read(field).as_str().is_some_and(|s| allowed.contains(&s)) { self.error(locale, field, "inclusion", None); }
    }
    fn boolean(&mut self, locale: &str, field: &str) {
        if !self.read(field).is_boolean() { self.error(locale, field, "inclusion", None); }
    }
    fn number(&mut self, locale: &str, field: &str, lower: Option<(f64, bool)>, upper: Option<f64>, integer: bool) -> Option<f64> {
        let value = self.read(field);
        // Numericality is a strict numeric read. The request parser has already applied 2.x's
        // prefix coercion; a malformed stored value must not become a successful zero here.
        let n = match &value { Value::Number(n) => n.as_f64(), Value::String(s) => s.trim().parse::<f64>().ok(), _ => None }.filter(|n| n.is_finite());
        let Some(n) = n else { self.error(locale, field, "not_a_number", None); return None };
        if integer && n.fract() != 0.0 { self.error(locale, field, "not_an_integer", None); return Some(n); }
        if let Some((bound, inclusive)) = lower {
            if if inclusive { n < bound } else { n <= bound } { self.error(locale, field, if inclusive { "greater_than_or_equal_to" } else { "greater_than" }, Some(bound)); }
        }
        if let Some(bound) = upper { if n > bound { self.error(locale, field, "less_than_or_equal_to", Some(bound)); } }
        Some(n)
    }
    fn presence(&mut self, locale: &str, field: &str) {
        if !present(&self.read(field)) { self.error(locale, field, "blank", None); }
    }
    fn composition_changed(&self) -> bool {
        let keys: &[&str] = if self.candidate.kind == Kind::Basket { &["allocations", "index_groups", "quote_asset_id", "weighting"] }
            else { &["quote_asset_id", "num_coins", "hold_all", "allocation_flattening", "index_type", "index_category_id"] };
        keys.iter().any(|key| !equal_option(self.raw_settings.get(*key), self.candidate.settings.get(*key)))
    }

    /// PLAN index-as-ingredient slice 3: the one composition-change decision of a row stored or saved with `index_groups`.
    /// What the grouped composition was derived from (`engine::composition::digest`: ingredients, weighting, venue, quote,
    /// limit mode) differs between the stored row and `settings` on the candidate's venue. True: the writer forgets
    /// `rust_composed_of` and marks the resync, in its own transaction; a plain row never.
    pub fn regrouped(&self, settings: &Map<String, Value>) -> bool {
        if !(super::stored_groups(&self.raw_settings) || super::stored_groups(settings)) { return false; }
        let limit = |s: &Map<String, Value>, venue: &str| venue == "Exchanges::Hyperliquid" || s.get("limit_ordered") == Some(&json!(true));
        let digest = |s: &Map<String, Value>, venue: &super::Exchange| crate::engine::composition::digest_of("Bots::DcaMultiAsset", Some(s), venue.id, limit(s, &venue.class));
        digest(&self.raw_settings, &self.original.exchange) != digest(settings, &self.candidate.exchange)
    }

    /// Shared writer boundary, after 2.x validation so 2.x refusals keep their order/text.
    /// Returns true only for an additional Rust schedule-range refusal.
    pub fn validate_schedule_bounds(&mut self, locale: &str, now: DateTime<Utc>) -> Result<bool,WebError> {
        if !self.errors.is_empty() { return Ok(false); }
        let bot = &self.candidate;
        let outside = bot.schedule_bounds().is_some() || bot.checkpoints(now)?.is_none_or(|cp| {
            DateTime::from_timestamp_micros(cp.next_us).is_none() || DateTime::from_timestamp_micros(cp.last_us).is_none()
        });
        if !outside { return Ok(false); }
        let field = if bot.effective().is_some_and(|eff| eff.seconds() < super::MIN_SPAN_SECONDS) { "smart_interval_quote_amount" } else { "quote_amount" };
        self.error(locale, field, "greater_than", Some(0.0));
        Ok(true)
    }

    pub fn validate(&mut self, c: &Connection, context: ValidationContext, now: DateTime<Utc>, provider: bool, locale: &str) -> Result<(), WebError> {
        crate::codec::validate_bot_times(&Value::Object(self.candidate.settings.clone()), &Value::Object(self.candidate.transient.clone())).map_err(|e|failure(&format!("{e:?}")))?;
        crate::engine::accounting::validate_stored_amounts(&Value::Object(self.candidate.settings.clone()), &Value::Object(self.candidate.transient.clone()))?;
        self.errors = self.parse_errors.clone();
        self.error_codes.clear();
        let starting = context == ValidationContext::Start;
        if self.candidate.kind == Kind::Basket {
            // PLAN index-as-ingredient §6.2: one asset and no group (BTC 50 % + an index 50 % has one numeric allocation).
            let grouped = self.candidate.grouped();
            if let Some(weights) = self.candidate.settings.get_mut("allocations").and_then(Value::as_object_mut) {
                if weights.len() == 1 && !grouped { for value in weights.values_mut() { *value = json!(1.0); } }
            }
            if self.candidate.grouped() { self.clamp_groups(c)?; }
        } else if let Some(size) = self.candidate.bounded_universe_size() {
            if !self.candidate.holds_whole_universe() {
                if let Some(coins) = self.candidate.settings.get("num_coins").and_then(Value::as_i64) {
                    if coins > size { self.candidate.settings.insert("num_coins".into(), json!(size)); }
                }
            }
        }
        let sells_base = self.candidate.kind == Kind::Basket && self.read("direction") == "selling" && self.read("sell_denomination") == "base";
        if sells_base && self.read("smart_intervaled") == json!(true) && !present(&self.read("smart_interval_base_amount")) && present(&self.read("sell_amount")) {
            let minimum = self.base_minimum();
            let amount = numeric(&self.read("sell_amount"), false)?.as_f64().unwrap_or(0.0);
            self.candidate.settings.insert("smart_interval_base_amount".into(), crate::engine::accounting::default_sell_split(amount, &minimum)?);
        }
        // Inheritance and concern order is observable in errors.messages. Group fields only after
        // every callback, retaining each field's first position and all duplicate messages.
        if starting && self.candidate.exchange.retired() { self.add("base", i18n::text(locale, "errors.exchange_retired", &[])); }
        if self.candidate.label.trim().is_empty() { self.error(locale, "label", "blank", None); }
        self.refuse_unsupported(locale);
        if self.selling_moves_to_buy_only() { self.add("base", i18n::text(locale, "errors.bots.index_switch.buy_first", &[])); }
        if starting && self.original.status == BotStatus::Archived { self.add("status", i18n::text(locale, "errors.bots.archived", &[])); }
        // #507: Bot#trading_key_ready runs in the start validation context, before subclass fields.
        if starting {
            // #710: the bot's account's key while it stays on its exchange; on another exchange, that exchange's account.
            let user: Option<i64> = c.query_row("SELECT user_id FROM bots WHERE id=?1", [self.candidate.id], |row| row.get(0)).optional()?;
            let key: Option<i64> = match user {
                None => None,
                Some(user) => {
                    let account = match (self.account, crate::identity::Account::of_bot(c, self.candidate.id)?) {
                        (Some(account), _) => account,
                        (None, Some(account)) if account.exchange_id == self.candidate.exchange.id => account,
                        _ => crate::identity::Account::first(c, user, self.candidate.exchange.id)?,
                    };
                    c.query_row(&format!("SELECT k.status FROM api_keys k WHERE {} AND k.key_type=0 ORDER BY k.id LIMIT 1", account.keys("k")), [], |row| row.get(0)).optional()?
                }
            };
            if key != Some(crate::enums::ApiKeyStatus::Correct as i64) {
                self.add("base", i18n::text(locale, "engine.api_key_not_ready", &[]));
            }
        }
        self.presence(locale, "quote_amount");
        self.number(locale, "quote_amount", Some((0.0, false)), None, false);
        if self.candidate.kind == Kind::Basket {
            self.inclusion(locale, "weighting", &["manual", "market_cap"]);
            if self.candidate.grouped() { self.groups_validation(c, starting, provider, locale)?; }
        }
        else {
            self.presence(locale, "num_coins");
            let max = if self.candidate.holds_whole_universe() {
                self.candidate.max_coins().max(self.candidate.settings.get("num_coins").and_then(Value::as_i64).unwrap_or(0))
            } else { self.candidate.bounded_universe_size().unwrap_or(100) };
            self.number(locale, "num_coins", Some((2.0, true)), Some(max as f64), false);
            self.presence(locale, "allocation_flattening");
            self.number(locale, "allocation_flattening", Some((0.0, true)), Some(1.0), false);
            self.presence(locale, "index_type"); self.inclusion(locale, "index_type", &["top", "category"]);
            if self.candidate.exchange.id != 0 && !matches!(self.candidate.status, BotStatus::Stopped | BotStatus::Deleted | BotStatus::Archived)
                && (starting || self.candidate.exchange.id != self.original.exchange.id || self.candidate.settings.get("quote_asset_id") != self.raw_settings.get("quote_asset_id"))
                && self.candidate.tickers.is_empty() {
                self.add("exchange", i18n::text(locale, "errors.bots.exchange_asset_mismatch", &[("exchange_name", i18n::Arg::Text(&self.candidate.exchange.label().plain()))]));
            }
        }
        if context == ValidationContext::Update {
            if self.candidate.quote_asset.is_none() { self.error(locale, "quote_asset_id", "invalid", None); }
            if self.original.has_orders && self.raw_settings.get("quote_asset_id") != self.candidate.settings.get("quote_asset_id") { self.error(locale, "quote_asset_id", "unchangeable", None); }
            if self.original.working() && self.raw_settings.get("interval") != self.candidate.settings.get("interval") { self.add("settings", "Interval cannot be changed while the bot is running".into()); }
            // A reversal's cancels go out through the bot's own account: a move waits for that pass to end.
            if self.moves(c)? && crate::engine::reversal::barred(&crate::engine::model::load_bot(c, self.candidate.id)?) {
                self.add("exchange", i18n::text(locale, "errors.bots.exchange_change_busy", &[]));
            }
        }
        if self.candidate.kind == Kind::Basket {
            if starting {
                let quote = self.candidate.settings.get("quote_asset_id").and_then(Value::as_i64);
                for (id, _) in self.candidate.allocations() {
                    // A grouped bot's rows wait for the engine's resync after a venue or quote change: only a pair here counts.
                    let here = |t: &&Ticker| !self.candidate.grouped() || t.exchange_id == self.candidate.exchange.id && Some(t.quote_asset_id) == quote;
                    let existing = self.candidate.memberships.iter().filter(|m| m.in_index).filter_map(|m| m.ticker.as_ref()).filter(here).find(|t| t.base_asset_id == id).cloned();
                    let ticker = match existing { Some(t) => Some(t), None => Ticker::all(c, "t.exchange_id = ?1 AND t.base_asset_id = ?2 AND t.quote_asset_id IS ?3", &[&self.candidate.exchange.id, &id, &quote])?.into_iter().next() };
                    if !ticker.is_some_and(|t| t.tradable()) { self.error(locale, "allocations", "invalid", None); break; }
                }
            }
            if self.candidate.grouped() { self.grouped_subjects(c, locale)?; }
            let ids: Vec<i64> = self.candidate.allocations().iter().map(|(id, _)| *id).collect();
            let quote = self.candidate.settings.get("quote_asset_id").and_then(Value::as_i64);
            let allowed: Vec<i64> = Ticker::all(c, "t.exchange_id = ?1 AND +t.quote_asset_id IS ?2", &[&self.candidate.exchange.id, &quote])?.into_iter().filter(|t| ids.contains(&t.base_asset_id)).map(|t| t.id).collect();
            if !allowed.is_empty() && !self.candidate.grouped() {
                for prefix in trigger_prefixes() {
                    if self.read(&format!("{prefix}ed")) != json!(true) { continue; }
                    if let Some(watched) = self.candidate.settings.get(&format!("{prefix}_in_ticker_id")).filter(|v| present(v)) {
                        let id = numeric(watched, true)?.as_i64();
                        if !id.is_some_and(|id| allowed.contains(&id)) { self.add("settings", i18n::text(locale, "errors.bots.multi_asset.condition_subject", &[])); }
                    }
                }
            }
        } else if starting && !provider { self.add("base", i18n::text(locale, "errors.bots.market_data_required", &[])); }
        self.boolean(locale, "smart_intervaled");
        if self.read("smart_intervaled") == json!(true) && self.read("direction") != "selling" {
            if let Some(amount) = self.number(locale, "smart_interval_quote_amount", None, None, false) {
                let minimum = start::smart_interval_minimum(&self.candidate);
                if amount < minimum.value.to_f() {
                    if let Some(message) = start::smart_interval_minimum_message(&self.candidate, &minimum, locale) { self.add("smart_interval_quote_amount", message); }
                    else { self.error(locale, "smart_interval_quote_amount", "greater_than_or_equal_to", Some(minimum.value.to_f())); }
                }
            }
        }
        if sells_base && self.read("smart_intervaled") == json!(true) && present(&self.read("sell_amount")) {
            if let Some(amount) = self.number(locale, "smart_interval_base_amount", None, None, false) {
                let minimum = self.base_minimum();
                if amount < minimum.value.to_f() {
                    let mut base = self.candidate.clone();
                    base.quote_asset = base.base_assets.first().cloned();
                    if let Some(message) = start::smart_interval_minimum_message(&base, &minimum, locale) { self.add("smart_interval_base_amount", message); }
                    else { self.error(locale, "smart_interval_base_amount", "greater_than_or_equal_to", Some(minimum.value.to_f())); }
                }
            }
        }
        self.boolean(locale, "limit_ordered");
        if !matches!(self.read("limit_ordered"), Value::Null | Value::Bool(false)) { self.number(locale, "limit_order_pcnt_distance", Some((0.0, true)), Some(1.0), false); }
        // Bot::LimitOrderable#limit_ordered_required_for_exchange, including legacy rows on the settings page.
        if self.candidate.exchange.class == "Exchanges::Hyperliquid" && self.read("limit_ordered") == json!(false) {
            self.error(locale, "limit_ordered", "inclusion", None);
        }
        if self.candidate.kind == Kind::Index {
            // D-IDX-CAP / D-IDX-CONDITIONS: a basket's validations of the rules an index bot runs, in its concerns' order.
            self.cap(c, starting, locale)?;
            self.index_conditions(c, locale)?;
        }
        if self.candidate.kind == Kind::Basket {
            self.cap(c, starting, locale)?;
            self.boolean(locale, "base_amount_limited");
            if self.candidate.one_asset() && self.read("base_amount_limited") == json!(true) && self.read("direction") == "selling" {
                self.number(locale, "base_amount_limit", Some((0.0, false)), None, false);
                if starting && self.base_cap_reached(c, now)? { self.error(locale, "settings", "base_amount_limit_reached", None); }
            }
            self.conditions(locale);
        }
        self.presence(locale, "interval"); self.inclusion(locale, "interval", &["hour", "day", "week", "month"]);
        if starting && self.candidate.start_time_enabled() {
            match self.candidate.text("start_time_mode") {
                Some("date") => {
                    let at = crate::codec::optional_time(self.candidate.settings.get("start_at")).map_err(|e|failure(&format!("{e:?}")))?;
                    if at.is_none() { self.error(locale, "start_at", "blank", None); }
                    else if at.is_some_and(|at| at <= now) { self.error(locale, "start_at", "must_be_future", None); }
                }
                Some(mode) if start::MODES.contains(&mode) => {
                    if !start::hhmm(self.candidate.text("start_time_of_day")) { self.error(locale, "start_time_of_day", "invalid", None); }
                }
                _ => self.error(locale, "start_time_mode", "inclusion", None),
            }
        }
        let carry = self.candidate.transient.get("missed_quote_amount");
        if let Some(value) = carry.filter(|v| present(v)) {
            if numeric(value, false)?.as_f64().is_some_and(|n| n < 0.0) { self.error(locale, "missed_quote_amount", "greater_than_or_equal_to", Some(0.0)); }
        }
        self.number(locale, "rebalance_threshold", Some((0.0, false)), Some(1.0), false);
        if self.candidate.kind == Kind::Basket {
            self.allocations_validation(c, context, locale)?;
            self.inclusion(locale, "direction", &["buying", "selling"]);
            self.inclusion(locale, "sell_denomination", &["base", "quote"]);
            for field in ["sell_amount", "sell_quote_amount"] {
                if present(&self.read(field)) {
                    // 2.x readers call to_d (an invalid stored string becomes zero).
                    if numeric(&self.read(field), false)?.as_f64().is_some_and(|v| v <= 0.0) { self.error(locale, field, "greater_than", Some(0.0)); }
                }
            }
            self.inclusion(locale, "sell_interval", &["hour", "day", "week", "month"]);
            if context == ValidationContext::Update && self.original.working() && self.read("direction") == "selling" && self.original.settings.get("sell_interval") != self.candidate.settings.get("sell_interval") {
                self.add("settings", "Sell interval cannot be changed while the bot is selling".into());
            }
        }
        // An index rebalance's remaining money is its account's too: a pending one holds the bot on it (an exchange change is
        // refused just below).
        if self.candidate.kind == Kind::Index && context == ValidationContext::Update && self.candidate.transient.get("rebalance_pending").is_some_and(present)
            && self.original.exchange.id == self.candidate.exchange.id && self.moves(c)? {
            self.add("exchange", i18n::text(locale, "errors.bots.multi_asset.locked_while_running", &[]));
        }
        // The action contract also freezes index composition while running or pending.
        // 2.x currently applies this lock only to baskets; retain its recorded message.
        if self.candidate.kind == Kind::Index && context == ValidationContext::Update
            && (self.original.working() || self.candidate.transient.get("rebalance_pending").is_some_and(present))
            && (self.composition_changed() || self.original.exchange.id != self.candidate.exchange.id) {
            self.add("allocations", i18n::text(locale, "errors.bots.multi_asset.locked_while_running", &[]));
        }
        self.added = self.errors.clone();
        let mut fields = Vec::<String>::new();
        for e in &self.errors { if !fields.contains(&e.field) { fields.push(e.field.clone()); } }
        self.errors.sort_by_key(|e| fields.iter().position(|f| f == &e.field));
        Ok(())
    }

    /// Bot::Reversible#clamp_smart_interval_splits, before changing direction.
    pub(crate) fn clamp_smart_interval_splits(&mut self) {
        if !self.candidate.on("smart_intervaled") { return; }
        let quote = start::smart_interval_minimum(&self.candidate).value.to_f();
        if self.candidate.number("smart_interval_quote_amount").map_or(0.0, |n| n.to_f()) < quote {
            self.candidate.settings.insert("smart_interval_quote_amount".into(), json!(quote));
        }
        let base = self.base_minimum().value.to_f();
        let sell_amount = self.candidate.settings.get("sell_amount").is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|t| !t.trim().is_empty()));
        if sell_amount && self.candidate.number("smart_interval_base_amount").map_or(0.0, |n| n.to_f()) < base {
            self.candidate.settings.insert("smart_interval_base_amount".into(), json!(base));
        }
    }

    pub(super) fn base_minimum(&self) -> start::Minimum {
        let Some(decimals) = self.candidate.tickers.iter().map(|t| t.base_decimals).min() else {
            return start::Minimum { value: format::Num::Int(0), reason: start::Reason::None, decimals: 0 };
        };
        let interval = self.read("sell_interval");
        let seconds = match interval.as_str() { Some("hour") => 3600.0, Some("day") => 86400.0, Some("week") => 604800.0, Some("month") => 2629746.0, _ => 0.0 };
        let amount = numeric(&self.read("sell_amount"), false).ok().and_then(|v| v.as_f64()).unwrap_or(0.0);
        crate::engine::accounting::sell_minimum(amount, seconds, decimals)
    }

    fn base_cap_reached(&self, c: &Connection, now: DateTime<Utc>) -> Result<bool, WebError> {
        numeric(&self.read("base_amount_limit"), false)?;
        crate::engine::accounting::web_base_cap_reached(c, &self.candidate, now, self.writes_basis().then_some(now))
    }

    /// A14b (D-SPLIT-BASE-CAP): whether this save writes a new basis for the base cap (accounting::BASIS_KEY): the saved state
    /// has the switch on, and the switch turns on, the number changes by value (2.x's numeric equality: 10 is 10.0), or the
    /// one asset changes. Anything else leaves the basis, or its absence, as it is.
    fn writes_basis(&self) -> bool {
        let on = |s: &Map<String, Value>| s.get("base_amount_limited") == Some(&json!(true));
        let asset = |s: &Map<String, Value>| crate::engine::accounting::one_asset_id(Some(s));
        // Only a basis the tally can count: a number of shares of one asset.
        let countable = self.candidate.settings.get("base_amount_limit").is_some_and(Value::is_number) && asset(&self.candidate.settings).is_some();
        countable && on(&self.candidate.settings) && (!on(&self.raw_settings)
            || !equal_option(self.raw_settings.get("base_amount_limit"), self.candidate.settings.get("base_amount_limit"))
            || asset(&self.raw_settings) != asset(&self.candidate.settings))
    }

    /// Bot::QuoteAmountLimitable's validations: the cap at no less than the quote's smallest amount, and a start refused
    /// with the cap spent or its spend unknown.
    fn cap(&mut self, c: &Connection, starting: bool, locale: &str) -> Result<(), WebError> {
        self.boolean(locale, "quote_amount_limited");
        if self.read("quote_amount_limited") == json!(true) {
            self.number(locale, "quote_amount_limit", Some((start::minimum_quote_amount_limit(&self.candidate), true)), None, false);
            if starting && self.read("direction") != "selling" {
                match start::amount_limit(c, &self.candidate)? {
                    Some(limit) if limit.left.is_none() => self.error(locale, "settings", "quote_amount_spent_unknown", None),
                    Some(limit) if limit.reached => self.error(locale, "settings", "quote_amount_limit_reached", None),
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// An index bot's price rule, buy side (Bot::PriceLimitable's buy-side validations). Its flip has nothing to act on there
    /// (conditions::support) and is refused by name. The subject is one of the members, or the one it watches now (a former
    /// member); a rule switched on with no member to watch is refused (D-IDX-SUBJECT-DEFAULT).
    fn index_conditions(&mut self, c: &Connection, locale: &str) -> Result<(), WebError> {
        for (rule, prefix) in crate::engine::conditions::TRIGGERS {
            if support(Kind::Index, rule, false, "pause") != Support::Implemented { continue; }
            self.shared_condition(rule, false, locale);
            if self.read(&format!("{prefix}ed")) != json!(true) { continue; }
            let key = format!("{prefix}_in_ticker_id");
            match self.remapped_subject(c, prefix)? {
                Some(subject) if subject.is_null() => { self.add(&key, i18n::text(locale, "engine.condition_no_subject", &[])); continue; }
                Some(_) => continue,
                None => {}
            }
            match self.candidate.settings.get(&key).filter(|v| present(v)).map(|v| numeric(v, true).ok().and_then(|n| n.as_i64())) {
                None => self.add(&key, i18n::text(locale, "engine.condition_no_subject", &[])),
                Some(_) if !self.parsed.contains_key(&key) => {}
                Some(id) => {
                    let stored = self.raw_settings.get(&key).and_then(|v| numeric(v, true).ok()).and_then(|n| n.as_i64());
                    let member = subject_tickers(c, &self.candidate)?.iter().any(|t| Some(t.id) == id);
                    if !member && (id.is_none() || id != stored || self.moved().is_some()) { self.add("settings", i18n::text(locale, "errors.bots.multi_asset.condition_subject", &[])); }
                }
            }
        }
        Ok(())
    }

    /// D-SIG-CONDITIONS / D-SIG-CAP: a signal bot's rule fields as its settings form (or BotApi, in the page's dialect)
    /// posts them, through the one settings parser (`parse_fields`), onto the candidate.
    pub(super) fn parse_signal(&mut self, fields: &Map<String, Value>, now: DateTime<Utc>) -> Result<(), WebError> {
        self.submitted = fields.clone();
        let (parsed, errors) = parse_fields(Kind::Signal, fields, self.callback_zone.as_deref().unwrap_or("UTC"), now)?;
        self.candidate.settings.extend(parsed.clone());
        self.parsed = parsed;
        self.parse_errors = errors;
        Ok(())
    }

    /// A signal bot's rules, validated as a basket's are (Bot::QuoteAmountLimitable; Bot::PriceLimitable on each side,
    /// without a subject). A flip has no direction to act on there (conditions::support) and is refused by name.
    pub(super) fn validate_signal(&mut self, c: &Connection, locale: &str) -> Result<(), WebError> {
        crate::engine::accounting::validate_stored_amounts(&Value::Object(self.candidate.settings.clone()), &Value::Object(self.candidate.transient.clone()))?;
        self.errors = self.parse_errors.clone();
        self.error_codes.clear();
        self.refuse_unsupported(locale);
        if support(Kind::Signal, Rule::Cap, false, "pause") == Support::Implemented { self.cap(c, false, locale)?; }
        for selling in [false, true] {
            for (rule, _) in crate::engine::conditions::TRIGGERS {
                if support(Kind::Signal, rule, selling, "pause") == Support::Implemented { self.shared_condition(rule, selling, locale); }
            }
        }
        Ok(())
    }

    /// The trigger validations shared by index and signal forms; these kinds have no flip action.
    fn shared_condition(&mut self, rule: Rule, selling: bool, locale: &str) {
        let prefix = rule.prefix(selling);
        self.boolean(locale, &format!("{prefix}ed"));
        let on = self.read(&format!("{prefix}ed")) == json!(true);
        match rule {
            Rule::Price if on => for suffix in ["", "_range_lower_bound", "_range_upper_bound"] { self.number(locale, &format!("{prefix}{suffix}"), Some((0.0, true)), None, false); },
            Rule::PriceDrop => {
                if on { self.number(locale, prefix, Some((0.0, true)), Some(1.0), false); }
                self.inclusion(locale, &format!("{prefix}_time_window_condition"), if selling { &["twenty_four_hours", "seven_days"] } else { &["ath", "twenty_four_hours"] });
            }
            Rule::MovingAverage => {
                if on { self.number(locale, &format!("{prefix}_in_period"), Some((0.0, false)), None, true); }
                self.inclusion(locale, &format!("{prefix}_in_ma_type"), &["sma", "ema"]);
            }
            Rule::Indicator => {
                if on { self.number(locale, prefix, None, None, false); }
                self.inclusion(locale, &format!("{prefix}_in_indicator"), &["rsi"]);
            }
            _ => {}
        }
        if rule != Rule::PriceDrop {
            self.inclusion(locale, &format!("{prefix}_timing_condition"), &["while", "after"]);
            self.inclusion(locale, &format!("{prefix}_value_condition"), if rule == Rule::Price { &["above", "below", "between"] } else { &["above", "below"] });
        }
        if matches!(rule, Rule::MovingAverage | Rule::Indicator) {
            self.inclusion(locale, &format!("{prefix}_in_timeframe"), &["one_hour", "four_hours", "one_day", "three_days", "one_week", "one_month"]);
        }
        let action = text(&self.read(&format!("{prefix}_action")));
        if support(self.candidate.kind, rule, selling, &action) == Support::Inapplicable { self.add("base", i18n::text(locale, "engine.flip_basket_only", &[])); }
        else { self.inclusion(locale, &format!("{prefix}_action"), &["pause"]); }
    }

    /// Whether this save moves the bot to another venue or quote: Some(requoted).
    fn moved(&self) -> Option<bool> {
        let quote = |settings: &Map<String, Value>| settings.get("quote_asset_id").and_then(Value::as_i64);
        let requoted = quote(&self.candidate.settings) != quote(&self.raw_settings);
        (self.candidate.exchange.id != self.original.exchange.id || requoted).then_some(requoted)
    }

    /// D-IDX-SUBJECT: what an index bot's price-rule subject becomes when a save moves it to another venue or quote and posts
    /// no subject: the same asset's pair there; else, on a new venue, the default subject; on a new quote, none (null). A
    /// posted subject that is the stored one and no subject at the destination is remapped too, with no default (null).
    fn remapped_subject(&self, c: &Connection, prefix: &str) -> Result<Option<Value>, WebError> {
        let key = format!("{prefix}_in_ticker_id");
        if self.candidate.kind != Kind::Index { return Ok(None); }
        let Some(requoted) = self.moved() else { return Ok(None) };
        let Some(old) = self.raw_settings.get(&key).filter(|v| present(v)) else { return Ok(None) };
        let id = numeric(old, true)?.as_i64().unwrap_or(0);
        let posted = self.parsed.contains_key(&key);
        if posted {
            let posted_id = self.candidate.settings.get(&key).and_then(|v| numeric(v, true).ok()).and_then(|n| n.as_i64());
            if posted_id != Some(id) || subject_tickers(c, &self.candidate)?.iter().any(|t| t.id == id) { return Ok(None); }
        }
        let old = Ticker::all(c, "t.id = ?1", &[&id])?.into_iter().next();
        // The candidate's tickers are its venue's at its quote.
        let mapped = old.and_then(|old| self.candidate.tickers.iter().find(|t| t.base_asset_id == old.base_asset_id).map(|t| t.id));
        Ok(Some(json!(match mapped { Some(id) => Some(id), None if requoted || posted => None, None => default_subject(c, &self.candidate)? })))
    }

    fn conditions(&mut self, locale: &str) {
        // Follow each concern's declaration order, including the intentionally asymmetric
        // price/sell-price validations in 2.x.
        self.boolean(locale, "price_limited");
        for sell in [false, true] {
            let prefix = if sell { "sell_price_limit" } else { "price_limit" };
            if self.read(&format!("{prefix}ed")) == json!(true) {
                for suffix in ["", "_range_lower_bound", "_range_upper_bound"] { self.number(locale, &format!("{prefix}{suffix}"), Some((0.0, true)), None, false); }
            }
            if !sell {
                self.inclusion(locale, "price_limit_timing_condition", &["while", "after"]);
                self.inclusion(locale, "price_limit_value_condition", &["above", "below", "between"]);
            }
            self.inclusion(locale, &format!("{prefix}_action"), if sell { &["pause", "start_buying"] } else { &["pause", "start_selling"] });
        }
        self.boolean(locale, "price_drop_limited");
        if self.read("price_drop_limited") == json!(true) { self.number(locale, "price_drop_limit", Some((0.0, true)), Some(1.0), false); }
        self.inclusion(locale, "price_drop_limit_time_window_condition", &["ath", "twenty_four_hours"]);
        self.inclusion(locale, "sell_price_drop_limit_time_window_condition", &["twenty_four_hours", "seven_days"]);
        self.inclusion(locale, "price_drop_limit_action", &["pause", "start_selling"]);
        if self.read("sell_price_drop_limited") == json!(true) { self.number(locale, "sell_price_drop_limit", Some((0.0, true)), Some(1.0), false); }
        self.inclusion(locale, "sell_price_drop_limit_action", &["pause", "start_buying"]);
        for base in ["moving_average_limit", "indicator_limit"] {
            for sell in [false, true] {
                let prefix = if sell { format!("sell_{base}") } else { base.to_owned() };
                self.boolean(locale, &format!("{prefix}ed"));
                if base == "indicator_limit" && self.read(&format!("{prefix}ed")) == json!(true) { self.number(locale, &prefix, None, None, false); }
                self.inclusion(locale, &format!("{prefix}_timing_condition"), &["while", "after"]);
                self.inclusion(locale, &format!("{prefix}_value_condition"), &["above", "below"]);
                self.inclusion(locale, &format!("{prefix}_in_{}", if base == "moving_average_limit" { "ma_type" } else { "indicator" }), if base == "moving_average_limit" { &["sma", "ema"] } else { &["rsi"] });
                self.inclusion(locale, &format!("{prefix}_in_timeframe"), super::TIMEFRAMES);
                if base == "moving_average_limit" && self.read(&format!("{prefix}ed")) == json!(true) { self.number(locale, &format!("{prefix}_in_period"), Some((0.0, false)), None, true); }
                self.inclusion(locale, &format!("{prefix}_action"), if sell { &["pause", "start_buying"] } else { &["pause", "start_selling"] });
            }
        }
    }

    fn allocations_validation(&mut self, c: &Connection, context: ValidationContext, locale: &str) -> Result<(), WebError> {
        let weights = self.candidate.settings.get("allocations").and_then(Value::as_object).cloned().unwrap_or_default();
        // PLAN index-as-ingredient §6.2: the ingredients are the assets and the index groups.
        let groups = if self.candidate.grouped() { crate::engine::composition::Composition::of("Bots::DcaMultiAsset", Some(&self.candidate.settings)).map(|c| c.groups).unwrap_or_default() } else { vec![] };
        if weights.is_empty() && groups.is_empty() { self.add("allocations", i18n::text(locale, "errors.bots.multi_asset.min_assets", &[])); }
        if !weights.values().all(|v| v.as_f64().is_some_and(|n| (0.0..=1.0).contains(&n))) { self.error(locale, "allocations", "invalid", None); }
        let quote = self.candidate.settings.get("quote_asset_id").and_then(Value::as_i64);
        if quote.is_some_and(|id| weights.contains_key(&id.to_string())) { self.error(locale, "allocations", "invalid", None); }
        let mut known = std::collections::HashSet::new();
        let mut ids = vec![];
        for key in weights.keys() {
            let id = numeric(&json!(key), true)?.as_i64().unwrap_or(0);
            ids.push(id);
            if Asset::find(c, id)?.is_some() { known.insert(id); }
        }
        if known.len() != weights.len() { self.error(locale, "allocations", "invalid", None); }
        if context == ValidationContext::Start {
            let ingredients = weights.len() + groups.len();
            if ingredients > super::MAX_ASSETS { self.add("base", i18n::text(locale, "bot.dca_multi_asset.too_many_assets", &[("count", i18n::Arg::Count((ingredients - super::MAX_ASSETS) as i64))])); }
            let total = super::float_sum(weights.values().filter_map(Value::as_f64).chain(groups.iter().map(|g| g.weight)));
            if self.read("weighting") != "market_cap" && (total - 1.0).abs() > 0.001 { self.add("allocations", i18n::text(locale, "bot.dca_multi_asset.normalize_first", &[])); }
        }
        let exchange_changed = self.candidate.exchange.id != self.original.exchange.id;
        if self.candidate.exchange.id != 0 && (self.composition_changed() || exchange_changed) {
            if self.exchange_missing { self.error(locale, "exchange", "invalid", None); }
            else {
                let mut missing = vec![];
                for id in ids {
                    if !self.candidate.tickers.iter().any(|t| t.base_asset_id == id) {
                        if let Some(asset) = Asset::find(c, id)? { missing.push((id, asset.symbol().to_owned())); }
                        else { missing.push((id, String::new())); }
                    }
                }
                if !missing.is_empty() {
                    missing.sort_by_key(|(id, _)| *id);
                    let symbols: Vec<&str> = missing.iter().filter(|(_, symbol)| !symbol.is_empty()).map(|(_, symbol)| symbol.as_str()).collect();
                    let symbols = sentence(&symbols, locale);
                    self.add("allocations", i18n::text(locale, "errors.bots.multi_asset.pair_missing", &[("assets", i18n::Arg::Text(&symbols)), ("exchange_name", i18n::Arg::Text(&self.candidate.exchange.label().plain()))]));
                }
            }
        }
        let pending = self.candidate.transient.get("rebalance_pending").is_some_and(present);
        if context == ValidationContext::Update {
            // A rebalance's remaining money is its account's: not carried to another account of the exchange either.
            if pending && (exchange_changed || self.moves(c)?) { self.add("exchange", i18n::text(locale, "errors.bots.multi_asset.locked_while_running", &[])); }
            if (self.original.working() || pending) && (self.composition_changed() || exchange_changed) { self.add("allocations", i18n::text(locale, "errors.bots.multi_asset.locked_while_running", &[])); }
        }
        Ok(())
    }

    /// The one rule of a grouped bot's rule subjects (Codex slice 3a r1, 3b r3), every rule, on or off, either side, from
    /// `Bot::subject_pool` of the final candidate (its named assets and current members at its venue and quote): a posted
    /// subject outside it is refused (an empty pool refuses every one); a subject this save did not post is kept only as
    /// stored before it (the engine keeps watching a member that left); one `fill_defaults` supplied is chosen again from the
    /// pool, or left missing.
    fn grouped_subjects(&mut self, c: &Connection, locale: &str) -> Result<(), WebError> {
        let pool: Vec<(i64, String)> = self.candidate.subject_pool().map(|t| (t.id, t.base.clone())).collect();
        for prefix in trigger_prefixes() {
            let key = format!("{prefix}_in_ticker_id");
            let Some(value) = self.candidate.settings.get(&key).filter(|v| present(v)).cloned() else { continue };
            let id = numeric(&value, true)?.as_i64();
            let stored = self.raw_settings.get(&key).filter(|v| present(v)).and_then(|v| numeric(v, true).ok()).and_then(|n| n.as_i64());
            // A posted subject is the pool's, or the one already stored (a departed member the engine still watches: an
            // unchanged repost keeps it; slice 4a).
            if self.parsed.contains_key(&key) && !(stored.is_some() && stored == id && self.moved().is_none()) {
                if !id.is_some_and(|id| pool.iter().any(|(t, _)| *t == id)) { self.add("settings", i18n::text(locale, "errors.bots.multi_asset.condition_subject", &[])); }
                continue;
            }
            if stored.is_some() && stored == id {
                if self.moved().is_none() { continue; }
                // Moved to another venue or quote: the same asset's pair there, if the pool holds it (`save_effects` never
                // remaps a grouped bot's subject through the destination's whole list).
                let base = Ticker::all(c, "t.id = ?1", &[&stored])?.into_iter().next().map(|t| t.base_asset_id);
                let mapped = base.and_then(|base| self.candidate.subject_pool().filter(|t| t.base_asset_id == base).map(|t| t.id).min());
                if let Some(mapped) = mapped { self.candidate.settings.insert(key, json!(mapped)); continue; }
            }
            // Never a default (Codex 4a r1): a subject neither posted nor stored stays absent, so an enabled rule keeps pausing
            // the engine until the owner picks one; `fill_defaults` only draws one on the page.
            self.candidate.settings.shift_remove(&key);
        }
        Ok(())
    }

    /// A `Bots::DcaIndex`'s `num_coins` clamp (above), per group on its own index row.
    fn clamp_groups(&mut self, c: &Connection) -> Result<(), WebError> {
        let Some(list) = self.candidate.settings.get_mut("index_groups").and_then(Value::as_array_mut) else { return Ok(()) };
        for group in list.iter_mut().filter_map(Value::as_object_mut) {
            let Some(size) = group_bound(c, group)? else { continue };
            if super::cast_boolean(group.get("hold_all")) { continue; }
            if crate::engine::composition::num_coins(Some(group)).is_some_and(|n| n > size) { group.insert("num_coins".into(), json!(size)); }
        }
        Ok(())
    }

    /// PLAN index-as-ingredient §6.2, a grouped candidate: each group's fields as a `Bots::DcaIndex`'s top-level ones (count,
    /// flattening, index type) on its own index row, its weight 0..1; the index arm's venue checks; and the members the
    /// groups may expand to (§5): at most 1000 with the named assets, judged only on a composition change that grows the
    /// sum, so a bot its `hold_all` groups grew past it can always shrink (Codex slice 3 r1 #7). Never at a refresh.
    fn groups_validation(&mut self, c: &Connection, starting: bool, provider: bool, locale: &str) -> Result<(), WebError> {
        use crate::engine::composition as codec;
        let list: Vec<Map<String, Value>> = self.candidate.settings.get("index_groups").and_then(Value::as_array).into_iter().flatten()
            .map(|g| g.as_object().cloned().unwrap_or_default()).collect();
        for group in &list {
            let bounded = group_bound(c, group)?;
            let hold_all = super::cast_boolean(group.get("hold_all")) && bounded.unwrap_or(0) > 0;
            match codec::num_coins(Some(group)) {
                None => self.error(locale, "index_groups", "not_a_number", None),
                Some(n) => {
                    let max = if hold_all { bounded.unwrap_or(0).max(n) } else { bounded.unwrap_or(index_create::MAX_COINS) };
                    if n < index_create::MIN_COINS { self.error(locale, "index_groups", "greater_than_or_equal_to", Some(index_create::MIN_COINS as f64)); }
                    // Never past the engine's 1000-member bound, whatever `hold_all` allows (Codex slice 3 r1 #5).
                    let max = max.min(1000);
                    if n > max { self.error(locale, "index_groups", "less_than_or_equal_to", Some(max as f64)); }
                }
            }
            if !codec::flattening(Some(group)).is_some_and(|f| (0.0..=1.0).contains(&f)) { self.error(locale, "index_groups", "invalid", None); }
            if !matches!(codec::index_type(Some(group)), Some("top" | "category")) { self.error(locale, "index_groups", "inclusion", None); }
            let weight = match group.get("weight") { Some(Value::Number(n)) => n.as_f64(), Some(Value::String(w)) => w.trim().parse().ok(), _ => None };
            if !weight.is_some_and(|w: f64| (0.0..=1.0).contains(&w)) { self.error(locale, "index_groups", "invalid", None); }
        }
        if self.candidate.exchange.id != 0 && !matches!(self.candidate.status, BotStatus::Stopped | BotStatus::Deleted | BotStatus::Archived)
            && (starting || self.candidate.exchange.id != self.original.exchange.id || self.candidate.settings.get("quote_asset_id") != self.raw_settings.get("quote_asset_id"))
            && self.candidate.tickers.is_empty() {
            self.add("exchange", i18n::text(locale, "errors.bots.exchange_asset_mismatch", &[("exchange_name", i18n::Arg::Text(&self.candidate.exchange.label().plain()))]));
        }
        if starting && !provider { self.add("base", i18n::text(locale, "errors.bots.market_data_required", &[])); }
        // An invalid group has its refusal already; no sum is taken over it.
        if self.composition_changed() && !self.errors.iter().any(|e| e.field == "index_groups") {
            let (before, after) = (expansion(c, &self.raw_settings)?, expansion(c, &self.candidate.settings)?);
            if after > 1000 && after > before { self.error(locale, "index_groups", "less_than_or_equal_to", Some(1000.0)); }
        }
        Ok(())
    }

    /// A bot that sells, moved to an exchange that only buys: refused, and drawn as stored, with the switch back to buying.
    fn selling_moves_to_buy_only(&self) -> bool {
        self.candidate.selling() && self.candidate.buys_only() && self.candidate.exchange.id != self.original.exchange.id
    }

    /// `@bot.exchange.nil? || @bot.quote_asset.nil? || @bot.interval_duration.nil?` on the candidate:
    /// a reference 2.x cannot draw, so a refused update shows the bot as stored.
    pub fn undrawable(&self) -> bool {
        self.exchange_missing || self.candidate.quote_asset.is_none() || self.candidate.interval().is_none() || self.selling_moves_to_buy_only()
    }

    pub fn check(&self) -> start::Check {
        let mut check = start::Check { invalid: !self.errors.is_empty(), errors: self.errors.clone(),
            rejected: self.parse_errors.iter().filter_map(|e| self.submitted.get(&e.field).map(|v| (e.field.clone(), v.clone()))).collect(), ..Default::default() };
        for error in &self.errors {
            match error.field.as_str() {
                "smart_interval_quote_amount" if check.smart_interval_quote_amount.is_none() => check.smart_interval_quote_amount = Some(error.message.clone()),
                "start_at" => check.start_at = Some(if self.candidate.setting("start_at").is_some() { "must_be_future" } else { "blank" }),
                "start_time_mode" => check.start_time_mode = true, "start_time_of_day" => check.start_time_of_day = true, _ => {},
            }
        }
        check
    }

    pub fn save_effects(&self, c: &Connection, now: DateTime<Utc>) -> Result<SaveEffects, WebError> {
        let mut settings = self.candidate.settings.clone();
        let mut transient = self.candidate.transient.clone();
        // D-IDX-CONDITIONS: an index bot's rules take a basket's callbacks (its row holds only the rules it runs).
        if !equal(&json!(settings), &json!(self.raw_settings)) {
            for prefix in ["quote_amount_limit", "base_amount_limit"].into_iter().chain(trigger_prefixes()) {
                let key = format!("{prefix}ed");
                let current = self.read(&key);
                if self.raw_settings.get(&key).unwrap_or(&Value::Null) != &current {
                    callback_set(&mut transient, format!("{prefix}_enabled_at"), if current == json!(true) { json!(match &self.callback_zone {
                        Some(zone) => crate::web::timezone::local(now, zone).to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                        None => now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    }) } else { Value::Null });
                    if prefix != "quote_amount_limit" && prefix != "base_amount_limit" { callback_set(&mut transient, format!("{prefix}_condition_met_at"), Value::Null); }
                }
            }
            // A14b: the base cap's basis, under the stamp this save leaves; a save that switches the cap off removes it.
            let basis = crate::engine::accounting::BASIS_KEY;
            if self.writes_basis() {
                transient.insert(basis.into(), json!({ "at": now.to_rfc3339_opts(chrono::SecondsFormat::Micros, true), "limit": self.candidate.settings.get("base_amount_limit"),
                    "asset_id": crate::engine::accounting::one_asset_id(Some(&self.candidate.settings)),
                    "enabled_at": transient.get("base_amount_limit_enabled_at").cloned().unwrap_or(Value::Null) }));
            } else if self.candidate.settings.get("base_amount_limited") != Some(&json!(true)) || crate::engine::accounting::one_asset_id(Some(&self.candidate.settings)).is_none() {
                transient.remove(basis);
            }
            for prefix in ["price_limit", "sell_price_limit"] {
                let timing = format!("{prefix}_timing_condition");
                let condition = format!("{prefix}_value_condition");
                if self.raw_settings.get(&timing) != Some(&self.read(&timing)) && self.read(&timing) != "while" && self.read(&condition) == "between" { callback_set(&mut settings, condition, json!("above")); }
            }
        }
        // A grouped bot's subjects are already the ones `grouped_subjects` judged on the destination (Codex slice 3 r1 #3).
        if self.candidate.kind == Kind::Basket && !self.candidate.grouped() && self.candidate.exchange.id != self.original.exchange.id {
            let first = self.candidate.subject_pool().min_by(|a, b| a.base.as_bytes().cmp(b.base.as_bytes())).map(|t| t.id);
            // Each concern's before_save, in include order. A store_accessor's `_was` reads nil while the settings column is
            // unchanged, so a concern that runs before any setting moved takes the default subject, and the ones after it map
            // their stored subject onto the new venue.
            for prefix in ["price_limit", "price_drop_limit", "moving_average_limit", "indicator_limit"] {
                let key = format!("{prefix}_in_ticker_id");
                let sell_key = format!("sell_{key}");
                let dirty = !equal(&Value::Object(self.raw_settings.clone()), &Value::Object(settings.clone()));
                let old_subject = |key: &str| -> Result<Option<Ticker>, WebError> {
                    let Some(id) = self.raw_settings.get(key).filter(|v| dirty && present(v)) else { return Ok(None) };
                    let id = numeric(id, true)?.as_i64().unwrap_or(0);
                    Ok(Ticker::all(c, "t.id = ?1", &[&id])?.into_iter().next())
                };
                let mapped = |ticker: &Ticker| self.candidate.tickers.iter().find(|t| t.base_asset_id == ticker.base_asset_id && t.quote_asset_id == ticker.quote_asset_id).map(|t| t.id);
                let (buy, sell) = if let Some(old) = old_subject(&key)? {
                    (mapped(&old), old_subject(&sell_key)?.as_ref().map_or(first, mapped))
                } else { (first, first) };
                callback_set(&mut settings, key, json!(buy));
                callback_set(&mut settings, sell_key, json!(sell));
            }
        }
        // D-IDX-SUBJECT: on a new venue or quote the rule watches the same asset there.
        for (_, prefix) in crate::engine::conditions::TRIGGERS {
            if let Some(subject) = self.remapped_subject(c, prefix)? { callback_set(&mut settings, format!("{prefix}_in_ticker_id"), subject); }
        }
        // D-SUBJECT-CHANGE-CLEARS-LATCH: a rule whose subject the save changes forgets what the old one latched.
        for prefix in trigger_prefixes() {
            let key = format!("{prefix}_in_ticker_id");
            let Some(before) = self.raw_settings.get(&key).filter(|v| present(v)) else { continue };
            if !equal(before, settings.get(&key).unwrap_or(&Value::Null)) { callback_set(&mut transient, format!("{prefix}_condition_met_at"), Value::Null); }
        }
        Ok(SaveEffects { settings: changes(&self.raw_settings, &settings), transient: changes(&self.raw_transient, &transient),
            settings_changed: !equal(&Value::Object(self.candidate.settings.clone()), &Value::Object(self.baseline.clone())), composition_changed: self.composition_changed() })
    }
}

/// A group's bounded size as the engine reads its index: the current provider's newest ranked row (`index::ranked_row`),
/// a data-api row publishing its whole membership (Codex slice 3a r1: never the lowest-id catalogue row).
pub(super) fn group_bound(c: &Connection, group: &Map<String, Value>) -> Result<Option<i64>, WebError> {
    let Some(row) = crate::engine::index::ranked_row(c, crate::engine::composition::external_id(Some(group)))? else { return Ok(None) };
    let n = row.top_coins.as_deref().and_then(|t| serde_json::from_str::<Vec<Value>>(t).ok()).map_or(0, |v| v.len() as i64);
    Ok((row.source.as_deref() == Some("deltabadger") && n > 0).then_some(n))
}

/// The members a composition may expand to: its named assets and each group's count (a group holding its whole bounded
/// index: that index's size).
pub(crate) fn expansion(c: &Connection, settings: &Map<String, Value>) -> Result<i64, WebError> {
    let mut sum = settings.get("allocations").and_then(Value::as_object).map_or(0, |a| a.len() as i64);
    for group in settings.get("index_groups").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object) {
        let bounded = group_bound(c, group)?.unwrap_or(0);
        sum = sum.saturating_add(if super::cast_boolean(group.get("hold_all")) && bounded > 0 { bounded } else { crate::engine::composition::num_coins(Some(group)).unwrap_or(0).max(0) });
    }
    Ok(sum)
}

fn trigger_prefixes() -> [&'static str; 8] {
    ["price_limit", "price_drop_limit", "moving_average_limit", "indicator_limit", "sell_price_limit", "sell_price_drop_limit", "sell_moving_average_limit", "sell_indicator_limit"]
}
fn changes(before: &Map<String, Value>, after: &Map<String, Value>) -> JsonChanges {
    if equal(&json!(before), &json!(after)) { return JsonChanges::default(); }
    JsonChanges { set: after.iter().filter(|(key, value)| before.get(*key) != Some(*value)).map(|(key, value)| (key.clone(), value.clone())).collect(),
        remove: before.keys().filter(|key| !after.contains_key(*key)).cloned().collect() }
}

// 2.x's Hash equality compares Numbers by value, but distinguishes an absent key from JSON null.
fn equal_option(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) { (Some(a), Some(b)) => equal(a, b), (None, None) => true, _ => false }
}
pub(crate) fn equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Object(a), Value::Object(b)) => a.len() == b.len() && a.iter().all(|(key, value)| equal_option(Some(value), b.get(key))),
        (Value::Array(a), Value::Array(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| equal(a, b)),
        (Value::Number(a), Value::Number(b)) if a.is_i64() != b.is_i64() => {
            let pair = a.as_i64().zip(b.as_f64()).or_else(|| b.as_i64().zip(a.as_f64()));
            pair.is_some_and(|(i, f)| f.fract() == 0.0 && f >= i64::MIN as f64 && f < -(i64::MIN as f64) && f as i64 == i)
        }
        _ => a == b,
    }
}

// ActiveRecord store_accessor writers do not materialize an absent key when assigned nil.
// Direct settings.merge from parse_params does: keep those two operations distinct.
fn callback_set(values: &mut Map<String, Value>, key: String, value: Value) {
    if !equal(values.get(&key).unwrap_or(&Value::Null), &value) { values.insert(key, value); }
}

impl Draft {
    /// Startable#initial_start_at for the candidate: `start::initial_start_at` in the owner's zone.
    pub fn initial_start_at(&self, now: DateTime<Utc>, name: &str) -> Result<Option<DateTime<Utc>>, WebError> {
        if !self.candidate.start_time_enabled() { return Ok(None); }
        let text=|key:&str| self.candidate.text(key);
        start::initial_start_at(text("start_time_mode"), text("start_time_of_day"), text("start_at"), now, name).map(Some).map_err(failure)
    }
}

/// What 2.x's readers give a sell-side setting the row lacks (`value.nil? ? default : value`, the concerns' sell fallbacks):
/// `field` with its `sell_` prefix. Null where the reader has no fallback.
pub(super) fn sell_default(field: &str) -> Value {
    if field == "base_amount_limited" || field.starts_with("sell_") && field.ends_with("ed") { return json!(false); }
    let Some(field) = field.strip_prefix("sell_") else { return Value::Null };
    match field {
        "price_limit" => json!(1_000_000), "price_limit_range_lower_bound" => json!(0), "price_limit_range_upper_bound" => json!(1_000_000),
        "price_drop_limit" => json!(0.2), "price_drop_limit_time_window_condition" => json!("twenty_four_hours"),
        "indicator_limit" => json!(70), "indicator_limit_in_indicator" => json!("rsi"),
        "moving_average_limit_in_period" => json!(9), "moving_average_limit_in_ma_type" => json!("sma"),
        key if key.ends_with("_value_condition") => json!("above"),
        key if key.ends_with("_timing_condition") => json!("while"),
        key if key.ends_with("_in_timeframe") => json!("one_day"), _ => Value::Null,
    }
}

/// A stored weight as the page reads it (a number, or a numeric string), else 0.
fn weight_of(value: &Value) -> f64 { value.as_f64().or_else(|| value.as_str().and_then(|s| s.trim().parse().ok())).unwrap_or(0.0) }

/// The index form's count and flattening fields onto `group` (PLAN index-as-ingredient slices 4a, 5): a count only when it
/// differs from the one the form drew (`num_coins_rendered`), `hold_all` from the ceiling it drew (`num_coins_ceiling`, else
/// `default_ceiling`; none: false), so an unchanged repost keeps both exactly; a flattening only when it differs, as decoded
/// (`"0.5"` reads 0.5), from the stored one and from the stored one rounded to the slider's step.
fn index_edits(group: &mut Map<String, Value>, fields: &Map<String, Value>, default_ceiling: Option<i64>) -> Result<(), WebError> {
    if let Some(coins) = fields.get("num_coins").filter(|v| present(v)) {
        let count = numeric(coins, true)?;
        let rendered = fields.get("num_coins_rendered").filter(|v| present(v)).map(|v| numeric(v, true)).transpose()?;
        if rendered.as_ref() != Some(&count) {
            let ceiling = fields.get("num_coins_ceiling").filter(|v| present(v)).map(|v| numeric(v, true)).transpose()?.and_then(|v| v.as_i64()).or(default_ceiling);
            group.insert("hold_all".into(), json!(ceiling.zip(count.as_i64()).is_some_and(|(ceiling, n)| n >= ceiling)));
            group.insert("num_coins".into(), count);
        }
    }
    if let Some(flattening) = fields.get("allocation_flattening").filter(|v| present(v)) {
        let posted = numeric(flattening, false)?;
        // The range steps by 0.01, so a stored 0.333 is posted back as 0.33: the value the page drew keeps the stored one
        // (Codex slice 5 branch r1), as a drawn weight does.
        let stored = crate::engine::composition::flattening(Some(&*group));
        let drawn = stored.map(|f| crate::web::format::float_round(f, 2));
        if posted.as_f64() != stored && posted.as_f64() != drawn { group.insert("allocation_flattening".into(), posted); }
    }
    Ok(())
}
