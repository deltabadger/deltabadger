//! The orders feed of the bot page: BotActivityFeed, bots/show.turbo_stream.erb and the three rows
//! it appends (orders/_order, _order_timeline, _activity), ten at a time behind a cursor.
use super::status::humanized_error;
use super::Bot;
use crate::codec::{format_time, parse_time};
use crate::v2::{to_sentence, BigDec};
use crate::web::auth::User;
use crate::web::bots::CASH;
use crate::web::format::{self, Num};
use crate::web::i18n::{self, escape, Arg};
use crate::web::layout::Ctx;
use crate::engine::v2_unrecorded::{self, ObligationView};
use crate::web::{turbo, WebError};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;
use std::collections::HashMap;

/// BotActivityFeed: rows per page.
pub const PAGE: usize = 10;

/// D-PENDING-MARKET-HIDDEN: an accepted market order the venue has not finished (unknown or open). 2.x finishes a market
/// order within its run, so its log only ever shows the outcome; a zero fill still settling (ZERO_FILL_SETTLE) outlives the
/// run here. The log leaves such a row out until it is final, and the status bar says "Setting orders…" meanwhile
/// (D-PENDING-MARKET-SETTING). A limit order keeps its "Open order" row: resting is real. NULL-safe, so `NOT` keeps old rows.
pub const PENDING_MARKET: &str = "IFNULL(status = 0 AND external_status IN (0, 1) AND order_type = 0, 0)";

struct Order {
    id: i64,
    created_at: DateTime<Utc>,
    /// 0 submitted, 1 failed, 2 skipped.
    status: Option<i64>,
    /// 0 unknown, 1 open, 2 closed, 3 cancelled, 4 abandoned.
    external_status: Option<i64>,
    sell: bool,
    price: Option<BigDec>,
    amount: Option<BigDec>,
    quote_amount: Option<BigDec>,
    amount_exec: Option<BigDec>,
    quote_amount_exec: Option<BigDec>,
    base: Option<String>,
    quote: Option<String>,
    base_asset_id: Option<i64>,
    quote_asset_id: Option<i64>,
    error_messages: Vec<String>,
    /// order_type market_order (0).
    market: bool,
}

impl Order {
    /// Reads the row's five amounts. One that this build does not read fails as `bot::Unreadable`: the handler answers the 501 page.
    fn read(&mut self, c: &Connection) -> Result<(), WebError> {
        [self.price, self.amount, self.quote_amount, self.amount_exec, self.quote_amount_exec] = crate::figures::fill::display_amounts(c,self.id)
            .map_err(WebError::Engine)?;
        Ok(())
    }

    fn submitted(&self) -> bool { self.status == Some(0) }
    fn failed(&self) -> bool { self.status == Some(1) }
    fn skipped(&self) -> bool { self.status == Some(2) }
    fn open(&self) -> bool { self.external_status == Some(1) }
    fn pending(&self) -> bool { matches!(self.external_status, Some(0 | 1)) }
    fn closed(&self) -> bool { self.external_status == Some(2) }
    fn stopped(&self) -> bool { matches!(self.external_status, Some(3 | 4)) }
    /// Transaction#other?: no column of its own in the table; shown as its sentence under "Other".
    fn other(&self) -> bool { !self.submitted() || self.stopped() }
    /// PENDING_MARKET, of the row as read.
    fn pending_market(&self) -> bool { self.market && self.submitted() && self.pending() }
    /// `failed? ? 'text-danger' : (inactive_order_row? ? 'text-inactive' : '')`.
    fn row_class(&self) -> &'static str {
        if self.failed() { "text-danger" } else if self.skipped() || (self.submitted() && self.stopped()) { "text-inactive" } else { "" }
    }
}

struct Log {
    id: i64,
    created_at: DateTime<Utc>,
    event: String,
    message: Option<String>,
    details: Value,
}

enum Item {
    Order(Box<Order>),
    Log(Log),
}

impl Item {
    fn key(&self) -> (DateTime<Utc>, i64, i64) {
        // Newest first; at one instant an activity row before a transaction; then the higher id.
        match self { Item::Log(log) => (log.created_at, 0, log.id), Item::Order(order) => (order.created_at, -1, order.id) }
    }
}

/// BotActivityFeed::Cursor: `<created_at, UTC, six decimals>|<activity|transaction>|<id>`.
struct Cursor {
    at: DateTime<Utc>,
    activity: bool,
    id: i64,
}

fn cursor(value: Option<&str>) -> Option<Cursor> {
    let mut parts = value?.splitn(3, '|');
    let (at, kind, id) = (parts.next()?, parts.next()?, parts.next().unwrap_or(""));
    let activity = match kind { "activity" => true, "transaction" => false, _ => return None };
    // A malformed request cursor is ignored, as 2.x does; this is not stored data.
    let at = match parse_time(at) {Ok(at)=>at,Err(_)=>return None};
    // `id.to_i`, which 2.x writes into the query as it is: past the column's range it compares as the range's end does.
    let id = format::to_i(id).clamp(i128::from(i64::MIN), i128::from(i64::MAX));
    Some(Cursor { at, activity, id: i64::try_from(id).unwrap_or(0) })
}

/// The cursor's condition on one table, as BotActivityFeed#cursor_predicate words it.
fn before(cursor: Option<&Cursor>, activity: bool) -> (String, Vec<rusqlite::types::Value>) {
    let Some(cursor) = cursor else { return (String::new(), vec![]) };
    let at = rusqlite::types::Value::Text(format_time(cursor.at));
    if activity == cursor.activity {
        (" AND (created_at < ?2 OR (created_at = ?2 AND id < ?3))".into(), vec![at, rusqlite::types::Value::Integer(cursor.id)])
    } else if !activity {
        // A transaction ranks after an activity of the same instant.
        (" AND created_at <= ?2".into(), vec![at])
    } else {
        (" AND created_at < ?2".into(), vec![at])
    }
}

const ORDER_COLUMNS: &str = "id, created_at, status, external_status, side, base, quote, base_asset_id, quote_asset_id, error_messages, order_type";

fn time(text: String) -> Result<DateTime<Utc>, rusqlite::Error> { parse_time(&text).map_err(|e| rusqlite::Error::InvalidColumnName(format!("{e:?}"))) }

/// One `transactions` row as `ORDER_COLUMNS` reads it, its amounts still unread (`Order::read`).
fn order_row(r: &rusqlite::Row) -> Result<Order, rusqlite::Error> {
    let messages: Option<String> = r.get(9)?;
    Ok(Order {
        id: r.get(0)?, created_at: time(r.get(1)?)?, status: r.get(2)?, external_status: r.get(3)?, sell: r.get::<_, Option<i64>>(4)? == Some(1),
        price: None, amount: None, quote_amount: None, amount_exec: None, quote_amount_exec: None,
        base: r.get(5)?, quote: r.get(6)?, base_asset_id: r.get(7)?, quote_asset_id: r.get(8)?,
        error_messages: messages.and_then(|text| serde_json::from_str::<Vec<Value>>(&text).ok()).unwrap_or_default().iter()
            .map(|m| m.as_str().map_or_else(|| m.to_string(), str::to_string)).collect(),
        market: r.get::<_, Option<i64>>(10)? == Some(0),
    })
}

/// One `bot_activity_logs` row as `id, created_at, event, message, details`.
fn log_row(r: &rusqlite::Row) -> Result<Log, rusqlite::Error> {
    Ok(Log { id: r.get(0)?, created_at: time(r.get(1)?)?, event: r.get(2)?, message: r.get(3)?,
             details: r.get::<_, Option<String>>(4)?.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or(Value::Null) })
}

fn load(c: &Connection, bot: &Bot, cursor: Option<&Cursor>) -> Result<Vec<Item>, WebError> {
    let mut items = vec![];
    let (condition, mut values) = before(cursor, false);
    values.insert(0, rusqlite::types::Value::Integer(bot.id));
    let mut orders = c.prepare(&format!("SELECT {ORDER_COLUMNS} FROM transactions WHERE bot_id = ?1 AND NOT {PENDING_MARKET}{condition} ORDER BY created_at DESC, id DESC LIMIT {}", PAGE + 1))?;
    let rows = orders.query_map(rusqlite::params_from_iter(values), order_row)?.collect::<Result<Vec<_>, _>>()?;
    items.extend(rows.into_iter().map(|order| Item::Order(Box::new(order))));
    let (condition, mut values) = before(cursor, true);
    values.insert(0, rusqlite::types::Value::Integer(bot.id));
    let mut logs = c.prepare(&format!("SELECT id, created_at, event, message, details FROM bot_activity_logs WHERE bot_id = ?1 AND event NOT IN ('order_skipped', 'order_ignored'){condition} \
                                       ORDER BY created_at DESC, id DESC LIMIT {}", PAGE + 1))?;
    let rows = logs.query_map(rusqlite::params_from_iter(values), log_row)?.collect::<Result<Vec<_>, _>>()?;
    items.extend(rows.into_iter().map(Item::Log));
    items.sort_by_key(|item| std::cmp::Reverse(item.key()));
    Ok(items)
}

/// What every row of one response shares.
struct Rows<'a> {
    ctx: &'a Ctx,
    bot: &'a Bot,
    zone: &'a str,
    hidden: bool,
    /// BotsController#composition_decimals: the precision of each asset, by its id and by its symbols.
    decimals: HashMap<String, u8>,
    /// A broadcast has no session: its Cancel form carries no token, and Turbo sends the receiving page's.
    broadcast: bool,
    /// A28-2a: the page's `v2_order_open`/`listed` lines' obligations, read at once (`with_obligations`).
    obligations: HashMap<i64, ObligationView>,
}

const NO_VALUE: &str = "<span class=\"no-value\">—</span>";

/// BotHelper#round_amount, printed: money to the cent, anything else at its ticker's precision,
/// and as it is when the precision is not known.
fn round_amount(value: &BigDec, decimals: Option<u8>, currency: Option<&str>) -> String {
    if currency.is_some_and(|currency| CASH.contains(&currency)) {
        return format::number_with_precision(&Num::Dec(value.clone()), 2, false).unwrap_or_default();
    }
    decimals.map_or_else(|| value.to_s_f(), |decimals| value.round(decimals).to_s_f())
}

impl<'a> Rows<'a> {
    fn new(ctx: &'a Ctx, bot: &'a Bot, user: &'a User) -> Self {
        let mut decimals = HashMap::new();
        // BotsController#pair_decimals: a signal bot's two assets, by id and by symbol, at its ticker's precisions.
        if bot.kind == super::Kind::Signal {
            if let Some(ticker) = bot.tickers.first() {
                for (asset, precision) in [(bot.base_asset(), ticker.base_decimals), (bot.quote_asset.as_ref(), ticker.quote_decimals)] {
                    let Some(asset) = asset else { continue };
                    decimals.insert(asset.id.to_string(), precision);
                    decimals.insert(asset.symbol().to_string(), precision);
                }
            }
            return Rows { ctx, bot, zone: &user.time_zone, hidden: user.hide_balances, decimals, broadcast: false, obligations: HashMap::new() };
        }
        if let (Some(quote), Some(precision)) = (bot.quote_asset.as_ref(), bot.quote_decimals()) {
            decimals.insert(quote.id.to_string(), precision);
            decimals.insert(quote.symbol().to_string(), precision);
        }
        // Holdings that left the composition still appear in the feed and keep their ticker's precision.
        for membership in &bot.memberships {
            let Some(ticker) = membership.ticker.as_ref() else { continue };
            decimals.insert(membership.asset.id.to_string(), ticker.base_decimals);
            decimals.insert(ticker.base.clone(), ticker.base_decimals);
            if let Some(symbol) = membership.asset.symbol.as_deref().filter(|symbol| !symbol.is_empty()) { decimals.entry(symbol.to_string()).or_insert(ticker.base_decimals); }
        }
        Rows { ctx, bot, zone: &user.time_zone, hidden: user.hide_balances, decimals, broadcast: false, obligations: HashMap::new() }
    }

    fn t(&self, key: &str, args: &[(&str, Arg)]) -> String {
        i18n::t(self.ctx.locale, key, args)
    }

    /// BotHelper#order_decimals: by the asset's id, else by the symbol the row recorded.
    fn decimals_of(&self, asset_id: Option<i64>, symbol: Option<&str>) -> Option<u8> {
        asset_id.and_then(|id| self.decimals.get(&id.to_string())).or_else(|| symbol.and_then(|symbol| self.decimals.get(symbol))).copied()
    }

    fn base(&self, order: &Order, value: &BigDec) -> String {
        round_amount(value, self.decimals_of(order.base_asset_id, order.base.as_deref()), order.base.as_deref())
    }

    fn quote(&self, order: &Order, value: &BigDec) -> String {
        round_amount(value, self.decimals_of(order.quote_asset_id, order.quote.as_deref()), order.quote.as_deref())
    }

    /// ApplicationHelper#table_when: the date, and the clock behind it in `<small>`.
    fn when(&self, at: DateTime<Utc>) -> String {
        format!("{} <small>{}</small>", format::table_date(at, self.zone), format::table_clock(at, self.zone, self.ctx.locale))
    }

    /// The Cancel button of an open order. Its form is the only thing in the feed that carries the
    /// session's token, so a feed without one leaves the session as it was.
    fn cancel(&self, order: &Order) -> String {
        if !order.open() { return "\n  ".to_string(); }
        format!("\n      <div data-controller=\"class-toggle\" data-class-toggle-toggle-classes-value='[\"hidden\"]'>\n        \
                 <form class=\"button_to\" method=\"post\" action=\"{}\"><input type=\"hidden\" name=\"_method\" value=\"delete\" /><button class=\"sinput sinput--small sinput--hover-warning\" \
                 data-class-toggle-target=\"togglable\" data-action=\"click-&gt;class-toggle#toggle\" type=\"submit\">{}</button>{}</form>\n        \
                 <div class=\"loader--small hidden\" style=\"position: unset; float: right; margin-right: 0.5rem;\" data-class-toggle-target=\"togglable\"></div>\n      </div>\n  ",
                escape(&self.ctx.path(&format!("/bots/{}/transactions/{}", self.bot.id, order.id))), self.t("bot.cancel_order", &[]),
                if self.broadcast { String::new() } else { format!("<input type=\"hidden\" name=\"authenticity_token\" value=\"{}\" />", escape(&self.ctx.csrf_token())) })
    }

    /// orders/_order.html.erb: the columnar row of an accepted order.
    fn order(&self, order: &Order) -> String {
        let executed = order.submitted() && order.closed();
        let amount = if executed { order.amount_exec.clone().or_else(|| order.amount.clone()) } else { order.amount.clone() };
        // D-WAITING-RESERVE-ZERO-QUOTE: a waiting limit order's quote of 0 (KuCoin's `funds "0"`) shows as amount × price.
        let requested = order.quote_amount.clone().filter(BigDec::is_positive);
        let mut quote_amount = if executed { order.quote_amount_exec.clone().or(requested) } else { requested };
        if quote_amount.is_none() {
            if let (Some(price), Some(amount)) = (&order.price, &amount) { quote_amount = Some(price * amount); }
        }
        let small = |symbol: &Option<String>| format!("<small>{}</small>", escape(symbol.as_deref().unwrap_or("")));
        let mut cells = String::new();
        if !self.hidden {
            cells.push_str(&format!("    <td>{} {}</td>\n", amount.as_ref().map_or_else(|| NO_VALUE.to_string(), |amount| escape(&self.base(order, amount))), small(&order.base)));
            cells.push_str(&format!("    <td>{} {}</td>\n", quote_amount.as_ref().map_or_else(|| NO_VALUE.to_string(), |amount| escape(&self.quote(order, amount))), small(&order.quote)));
        }
        let unit_price = match (&amount, &quote_amount) { (Some(amount), Some(quote_amount)) => quote_amount.div(amount), _ => None };
        let price = unit_price.map_or_else(|| NO_VALUE.to_string(), |price| format!("{} {}", escape(&self.quote(order, &price)), small(&order.quote)));
        let tab = if order.submitted() && order.pending() { " data-order-type=\"waiting\"" } else if executed { " data-order-type=\"successful\"" } else { "" };
        format!("<tr id=\"transaction_{}\" class=\"{}\" data-hw-animate-in-prepend=\"animate-order-in\" data-order-filter-target=\"row\"{tab}>\n  <td scope=\"row\" class=\"table__when\">{}</td>\n\n{cells}\n  <td>{price}</td>\n\n  <td>{}</td>\n</tr>",
                order.id, order.row_class(), self.when(order.created_at), self.cancel(order))
    }

    /// BotHelper#transaction_summary: the order as a sentence.
    fn summary(&self, order: &Order) -> String {
        let (base, quote) = (order.base.as_deref().unwrap_or(""), order.quote.as_deref().unwrap_or(""));
        let sentence = |key: &str, amount: &str, quote_amount: &str| i18n::text(self.ctx.locale, &format!("bot_activity.transactions.{key}"), &[
            ("amount", Arg::Text(amount)), ("base", Arg::Text(base)), ("quote_amount", Arg::Text(quote_amount)), ("quote", Arg::Text(quote)),
        ]);
        if order.failed() {
            let error = humanized_error(self.bot, &order.error_messages, self.ctx.locale);
            // The attempted amounts are the only money in a failed row; with balances hidden the error alone remains.
            let amounts = if self.hidden { (None, None) } else { (order.amount.as_ref().map(|a| self.base(order, a)), order.quote_amount.as_ref().map(|a| self.quote(order, a))) };
            return match (amounts, error) {
                ((None, None), Some(error)) => i18n::text(self.ctx.locale, "bot_activity.transactions.failed_with_error", &[("error", Arg::Text(&error))]),
                ((None, None), None) => i18n::text(self.ctx.locale, "bot_activity.transactions.failed", &[]),
                ((amount, quote_amount), error) => {
                    let summary = sentence(if order.sell { "failed_sell" } else { "failed_buy" }, amount.as_deref().unwrap_or(""), quote_amount.as_deref().unwrap_or(""));
                    error.map_or(summary.clone(), |error| format!("{summary}: {error}"))
                }
            };
        }
        if order.skipped() { return i18n::text(self.ctx.locale, "bot_activity.transactions.skipped", &[]); }
        if order.stopped() { return i18n::text(self.ctx.locale, "bot_activity.transactions.cancelled", &[]); }
        // BotHelper#display_amount: what was asked while the order waits, what was executed once it is done.
        let pending = order.pending();
        let shown = |executed: &Option<BigDec>, requested: &Option<BigDec>| {
            if !pending && executed.as_ref().is_some_and(BigDec::is_positive) { executed.clone() } else { requested.clone() }
        };
        let amount = shown(&order.amount_exec, &order.amount).map(|amount| self.base(order, &amount)).unwrap_or_default();
        let quote_amount = shown(&order.quote_amount_exec, &order.quote_amount).map(|amount| self.quote(order, &amount)).unwrap_or_default();
        let key = match (order.sell, pending) { (true, true) => "open_sell", (true, false) => "sold", (false, true) => "open_buy", (false, false) => "bought" };
        sentence(key, &amount, &quote_amount)
    }

    /// orders/_order_timeline.html.erb: the same order as a sentence, for "All" and "Other".
    fn timeline(&self, order: &Order) -> String {
        if self.hidden && !order.other() {
            // Nothing to show while balances are hidden, but the row must exist: a later broadcast replaces it by id.
            return format!("<tr id=\"timeline_transaction_{}\" data-order-filter-target=\"row\" data-order-type=\"\"></tr>", order.id);
        }
        let tab = if self.hidden { "other" } else if order.other() { "all other" } else { "all" };
        format!("<tr id=\"timeline_transaction_{}\" class=\"{}\" data-hw-animate-in-prepend=\"animate-order-in\" data-order-filter-target=\"row\" data-order-type=\"{tab}\">\n    <td scope=\"row\" class=\"table__when\">{}</td>\n    \
                 <td colspan=\"{}\" class=\"table__sentence\">{}</td>\n    <td>{}</td>\n</tr>",
                order.id, order.row_class(), self.when(order.created_at), if self.hidden { 1 } else { 3 }, escape(&self.summary(order)), self.cancel(order))
    }

    /// BotHelper#bot_activity_summary.
    fn activity_summary(&self, log: &Log) -> Result<String,WebError> {
        if let Some(message) = log.message.as_deref().filter(|message| !message.trim().is_empty()) { return Ok(message.to_string()); }
        let detail = |key: &str| match log.details.get(key) {
            Some(Value::String(text)) => text.clone(),
            None | Some(Value::Null) => String::new(),
            Some(other) => other.to_string(),
        };
        let event = |name: &str, args: &[(&str, Arg)]| i18n::text(self.ctx.locale, &format!("bot_activity.events.{name}"), args);
        Ok(match log.event.as_str() {
            "market_closed" => {
                // R9: a present unreadable stored activity timestamp refuses the read.
                let value = detail("next_market_open_at");
                let time = parse_time(&value).map_err(|e|super::data(format!("{e:?}")))?;
                let time = format!("{} {}", format::table_date(time, self.zone), format::table_clock(time, self.zone, self.ctx.locale));
                event("market_closed", &[("time", Arg::Text(&time))])
            }
            "merged" => {
                let labels: Vec<String> = match log.details.get("source_labels") {
                    Some(Value::Array(labels)) => labels.iter().map(|label| label.as_str().map_or_else(|| label.to_string(), str::to_string)).collect(),
                    Some(Value::String(label)) => vec![label.clone()],
                    _ => vec![],
                };
                event("merged", &[("labels", Arg::Text(&to_sentence(&labels)))])
            }
            "split" => event("split", &[("label", Arg::Text(&detail("source_label")))]),
            "limit_paused" => event("limit_paused", &[("limit", Arg::Text(&detail("limit_type").replace('_', " ")))]),
            // D-SIG-COND-LINE / D-SIG-CAP: this engine's own signal lines (locale data under `engine.`).
            "signal_condition_unmet" => i18n::text(self.ctx.locale, "engine.signal_condition_unmet", &[("limit", Arg::Text(&detail("limit_type").replace('_', " ")))]),
            "signal_quote_amount_limit_reached" => i18n::text(self.ctx.locale, "engine.signal_quote_amount_limit_reached", &[]),
            // The stored error, named as execution_failed names it; a row without one keeps the bare line.
            "execution_failed" | "execution_retrying" => match humanized_error(self.bot, &[detail("error")], self.ctx.locale) {
                Some(error) => event(&format!("{}_with_error", log.event), &[("error", Arg::Text(&error))]),
                None => event(&log.event, &[]),
            },
            "stopped" => match detail("stop_message_key") {
                key if key.trim().is_empty() => event("stopped", &[]),
                // A set-aside stop's line carries its reasons (PLAN-B2 r1.12); other keys take no argument.
                key => event("stopped_with_reason", &[("reason", Arg::Text(&i18n::text(self.ctx.locale, &key, &[("reason", Arg::Text(&detail("reason")))])))]),
            },
            "liquidation_failed" | "redeploy_failed" => event(&log.event, &[("error", Arg::Text(&detail("reason")))]),
            // D-LIQUIDATION-ONE-LINE: the stored reason, named; a legacy row with none, or an unknown one, keeps the shared line.
            "liquidation_skipped" | "redeploy_skipped" => i18n::text_chain(self.ctx.locale, &[format!("engine.{}.{}", log.event, detail("reason"))], &[("base", Arg::Text(&detail("base")))])
                .unwrap_or_else(|| event(&log.event, &[])),
            // `reason`: a code, an array of one code, or a staleness sentence; only a known code is named.
            "liquidation_not_started" | "redeploy_not_started" => {
                let code = match log.details.get("reason") { Some(Value::String(code)) => Some(code.as_str()), Some(Value::Array(codes)) if codes.len() == 1 => codes[0].as_str(), _ => None };
                code.and_then(|code| i18n::text_chain(self.ctx.locale, &[format!("engine.{}.{code}", log.event)], &[])).unwrap_or_else(|| event(&log.event, &[]))
            }
            "liquidation_batch_cut_short" =>event(&log.event, &[("bases", Arg::Text(&detail("bases")))]),
            "orders_below_minimum" => event(&log.event, &[("count", Arg::Count(log.details.get("count").and_then(Value::as_i64).unwrap_or(0))), ("bases", Arg::Text(&detail("bases")))]),
            "wash_sale_locked" => event(&log.event, &[("base", Arg::Text(&detail("base"))), ("until", Arg::Text(&detail("until")))]),
            // The owner's answer about an order whose reply was lost, and what came of it (engine::run::run_answers).
            "order_confirmed_placed" | "order_answer_unread" | "order_answer_unreached" | "order_answer_mismatch" => event(&log.event, &[("exchange", Arg::Text(&detail("venue")))]),
            "order_abandoned" => event(&log.event, &[("order_id", Arg::Text(&detail("order_id")))]),
            // The previous account's orders (engine::polling::UNVERIFIED_KEY); their ids stay in the details, for the logs.
            "orders_cancelled_new_key" => event(&log.event, &[]),
            // An exchange or account change, or a merge, left these orders on another account (engine::polling::left_orders).
            "orders_cancelled_left_account" => event(&log.event, &[("account", Arg::Text(&detail("account"))), ("destination", Arg::Text(&detail("destination")))]),
            // PLAN-B2 C3, C4 (B2-6): a takeover's lines for 2.x's queued work.
            "upgrade_signal_unresolved" => event(&log.event, &[("call", Arg::Text(&detail("call")))]),
            "upgrade_command_dropped" => event(&log.event, &[("action", Arg::Text(&detail("action")))]),
            // A28-1: 2.x's unrecorded-order candidates (engine::v2_unrecorded).
            "v2_order_candidates" => {
                let one = log.details.get("count").and_then(Value::as_i64) == Some(1);
                event(if one { "v2_order_candidate" } else { "v2_order_candidates" },
                      &[("when", Arg::Text(&detail("when"))), ("venue", Arg::Text(&detail("venue"))), ("trades", Arg::Text(&detail("trades")))])
            }
            // A28-3: the venue's own orders (engine::v2_unrecorded::merged).
            "v2_order_open" => event(&log.event, &[("when", Arg::Text(&detail("when"))), ("venue", Arg::Text(&detail("venue"))), ("orders", Arg::Text(&detail("orders")))]),
            "v2_order_listed" => {
                let one = log.details.get("count").and_then(Value::as_i64) == Some(1);
                event(if one { "v2_order_listed_one" } else { "v2_order_listed" },
                      &[("when", Arg::Text(&detail("when"))), ("venue", Arg::Text(&detail("venue"))), ("orders", Arg::Text(&detail("orders")))])
            }
            // A28-2: the owner's booking of one of those orders, and what follows it (engine::v2_unrecorded).
            "v2_order_recovered" => event(&log.event, &[("order", Arg::Text(&detail("order")))]),
            "v2_order_not_added" => event(&format!("v2_order_not_added_{}", detail("reason")), &[("venue", Arg::Text(&detail("venue")))]),
            "v2_order_not_mine" => event(&log.event, &[]),
            "v2_order_unsettled" | "v2_order_settled_lower" => event(&log.event, &[("venue", Arg::Text(&detail("venue"))), ("placed", Arg::Text(&detail("placed")))]),
            "v2_order_none_seen" => event(&log.event, &[("when", Arg::Text(&detail("when"))), ("venue", Arg::Text(&detail("venue")))]),
            "v2_order_unchecked" => event(&format!("v2_order_unchecked_{}", detail("reason")), &[("when", Arg::Text(&detail("when"))), ("venue", Arg::Text(&detail("venue")))]),
            "asset_split" => match detail("ratio") {
                ratio if ratio.trim().is_empty() => event("asset_split_unknown_ratio", &[("base", Arg::Text(&detail("base")))]),
                ratio => event("asset_split", &[("base", Arg::Text(&detail("base"))), ("ratio", Arg::Text(&ratio))]),
            },
            other => event(other, &[]),
        })
    }

    /// orders/_activity.html.erb.
    fn activity(&self, log: &Log) -> Result<String,WebError> {
        Ok(format!("<tr id=\"bot_activity_log_{}\" class=\"text-inactive\" data-hw-animate-in-prepend=\"animate-order-in\" data-order-filter-target=\"row\" data-order-type=\"{}\">\n  \
                 <td scope=\"row\" class=\"table__when\">{}</td>\n  <td colspan=\"{}\" class=\"table__sentence\">{}{}</td>\n</tr>",
                log.id, if self.hidden { "other" } else { "all" }, self.when(log.created_at), if self.hidden { 1 } else { 3 }, escape(&self.activity_summary(log)?), self.v2_order_answers(log)))
    }

    /// A28-2a (PLAN-A28-2 §1, r1.7): the owner's answers under a `v2_order_open`/`listed` line whose group is undecided:
    /// one form per offer and one "none"; "Checking…" while a request waits; nothing once decided, or on any other line.
    fn v2_order_answers(&self, log: &Log) -> String {
        if !matches!(log.event.as_str(), "v2_order_open" | "v2_order_listed") || self.broadcast { return String::new(); }
        let Some(view) = log.details.get("obligation").and_then(Value::as_i64).and_then(|id| self.obligations.get(&id)) else { return String::new() };
        if view.resolved { return String::new(); }
        let venue = log.details.get("venue").and_then(Value::as_str).unwrap_or_default();
        if view.pending {
            return format!("\n    <span class=\"text-inactive\">{}</span>", escape(&i18n::text(self.ctx.locale, "bot.v2_orders.checking", &[("venue", Arg::Text(venue))])));
        }
        let t = |key: &str, args: &[(&str, Arg)]| i18n::text(self.ctx.locale, &format!("bot.v2_orders.{key}"), args);
        let action = escape(&self.ctx.path(&format!("/bots/{}/v2_orders", self.bot.id)));
        let token = format!("<input type=\"hidden\" name=\"authenticity_token\" value=\"{}\" />", escape(&self.ctx.csrf_token()));
        let quote = self.bot.quote_asset.as_ref().map(|asset| asset.symbol().to_string()).unwrap_or_default();
        let amount = |value: &BigDec| round_amount(value, self.decimals.get(&quote).copied(), Some(&quote));
        let form = |confirm: &str, label: &str, fields: &str| format!("\n    <form class=\"button_to\" data-turbo-confirm=\"{}\" method=\"post\" action=\"{action}\">\
            <button class=\"sinput sinput--small\" type=\"submit\">{}</button><input type=\"hidden\" name=\"obligation\" value=\"{}\" />{fields}{token}</form>",
            escape(confirm), escape(label), view.obligation);
        let mut out = String::new();
        for offer in &view.offers {
            let confirm = match (&offer.carry_before, &offer.carry_after) {
                (Some(before), Some(after)) if before != after => t("book_confirm", &[("order", Arg::Text(&offer.order)), ("before", Arg::Text(&amount(before))),
                                                                                    ("after", Arg::Text(&amount(after))), ("quote", Arg::Text(&quote))]),
                _ => t("book_confirm_unaffected", &[("order", Arg::Text(&offer.order))]),
            };
            out.push_str(&form(&confirm, &t("book", &[]), &format!("<input type=\"hidden\" name=\"offer\" value=\"{}\" />", offer.id)));
        }
        out.push_str(&form(&t("none_confirm", &[]), &t("none", &[]), "<input type=\"hidden\" name=\"none\" value=\"1\" />"));
        out
    }

    /// The obligations of `items`' first page of `v2_order_open`/`listed` lines, in one `offers_for` call.
    fn with_obligations(mut self, c: &Connection, items: &[Item]) -> Result<Self, WebError> {
        let ids: Vec<i64> = items.iter().take(PAGE).filter_map(|item| match item {
            Item::Log(log) if matches!(log.event.as_str(), "v2_order_open" | "v2_order_listed") => log.details.get("obligation").and_then(Value::as_i64),
            _ => None,
        }).collect();
        if !ids.is_empty() {
            self.obligations = v2_unrecorded::offers_for(c, self.bot.id, &ids, self.ctx.now)?.into_iter().map(|view| (view.obligation, view)).collect();
        }
        Ok(self)
    }
}

/// `CGI.escape`, as `to_query` writes a value into a URL.
fn query_escape(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

/// GET /bots/:id.turbo_stream for the `orders_pagination` frame: the next ten rows appended to the
/// list, and the frame replaced by one that asks for the ten after them, while there are more.
/// A sale, a liquidation, a redeploy or a rebalance leg is the same row as a buy: the partials read
/// the order's status, its venue status and its side, never its type. 2.x picks the merged page
/// first (BotActivityFeed#page) and reads on from there, so only the ten rows that are shown are
/// read: the rows after them belong to a later page. D-LAZY-ORDERS-FEED: the frame (and the bot page's first one) is
/// `loading="lazy"`, so the next page is asked for only when it is scrolled into view; 2.x asks for every page at once.
pub fn feed(c: &Connection, ctx: &Ctx, bot: &Bot, user: &User) -> Result<String, WebError> {
    let cursor = cursor(ctx.params.query("before"));
    let mut items = load(c, bot, cursor.as_ref())?;
    for item in items.iter_mut().take(PAGE) {
        if let Item::Order(order) = item { order.read(c)?; }
    }
    let rows = Rows::new(ctx, bot, user).with_obligations(c, &items)?;
    let mut appended = String::new();
    for item in items.iter().take(PAGE) {
        match item {
            Item::Order(order) => {
                if order.submitted() { appended.push_str(&format!("\n        {}", rows.order(order))); }
                appended.push_str(&format!("\n        {}", rows.timeline(order)));
            }
            Item::Log(log) => appended.push_str(&format!("\n        {}", rows.activity(log)?)),
        }
    }
    if !appended.is_empty() { appended.push('\n'); }
    let mut body = format!("{}\n\n", turbo::stream("append", "orders_list", &appended));
    if let (true, Some(last)) = (items.len() > PAGE, items.get(PAGE - 1)) {
        let (at, kind, id) = match last { Item::Order(order) => (order.created_at, "transaction", order.id), Item::Log(log) => (log.created_at, "activity", log.id) };
        let next = format!("{}|{kind}|{id}", at.format("%Y-%m-%dT%H:%M:%S%.6fZ"));
        let frame = format!("<turbo-frame id=\"orders_pagination\" loading=\"lazy\" src=\"{}.turbo_stream?before={}\"></turbo-frame>", escape(&ctx.path(&format!("/bots/{}", bot.id))), query_escape(&next));
        body.push_str(&turbo::stream("replace", "orders_pagination", &format!("\n    {frame}\n")));
    }
    Ok(body)
}

/// D-LIQUIDATION-ONE-LINE: the bot's activity lines above `after`, as the feed selects them, prepended oldest first (Turbo's
/// prepend drops a child of the same id, so a line the feed also loaded is not doubled), then the filters. `before`: only the
/// lines older than it, in id order up to the first that is not (an order about to be prepended goes above them; the rest
/// wait for a later event). A28-2's `v2_order_open`/`listed` lines are not broadcast: their answers need the session's
/// token, and a prepend would replace the feed's row carrying them. The highest id passed, or `after`.
pub fn new_lines(c: &Connection, ctx: &Ctx, bot: &Bot, user: &User, after: i64, before: Option<DateTime<Utc>>) -> Result<(Vec<(String, String)>, i64), WebError> {
    let mut s = c.prepare("SELECT id, created_at, event, message, details FROM bot_activity_logs WHERE bot_id = ?1 AND id > ?2 AND event NOT IN ('order_skipped', 'order_ignored') ORDER BY id")?;
    let mut logs = s.query_map([bot.id, after], log_row)?.collect::<Result<Vec<_>, _>>()?;
    if let Some(before) = before { if let Some(at) = logs.iter().position(|log| log.created_at >= before) { logs.truncate(at); } }
    let Some(last) = logs.last().map(|log| log.id) else { return Ok((vec![], after)) };
    logs.retain(|log| !matches!(log.event.as_str(), "v2_order_open" | "v2_order_listed"));
    if logs.is_empty() { return Ok((vec![], last)); }
    let rows = Rows { broadcast: true, ..Rows::new(ctx, bot, user) };
    let page = super::page::page_stream(bot);
    let mut out = vec![(page.clone(), turbo::remove("orders_list_placeholder"))];
    for log in &logs { out.push((page.clone(), turbo::stream("prepend", "orders_list", &rows.activity(log)?))); }
    out.push((format!("user_{}:bot_updates", user.id), super::page::filters_broadcast(c, ctx, bot, user.hide_balances)?));
    Ok((out, last))
}

/// One of the bot's orders, its amounts read; None once it is gone.
fn load_one(c: &Connection, bot: &Bot, id: i64) -> Result<Option<Order>, WebError> {
    let order = c.query_row(&format!("SELECT {ORDER_COLUMNS} FROM transactions WHERE bot_id = ?1 AND id = ?2"), [bot.id, id], order_row).optional()?;
    let Some(mut order) = order else { return Ok(None) };
    order.read(c)?;
    Ok(Some(order))
}

/// Bot#broadcast_new_order: the placeholder goes, the order's sentence
/// row and, for an accepted order, its columnar row are prepended on the bot's page stream, then the filters are replaced.
pub fn new_order(c: &Connection, ctx: &Ctx, bot: &Bot, user: &User, id: i64) -> Result<Vec<(String, String)>, WebError> {
    let Some(order) = load_one(c, bot, id)? else { return Ok(vec![]) };
    // D-PENDING-MARKET-HIDDEN: shown once final, by updated_order.
    if order.pending_market() { return Ok(vec![(format!("user_{}:bot_updates", user.id), super::page::filters_broadcast(c, ctx, bot, user.hide_balances)?)]); }
    let rows = Rows { broadcast: true, ..Rows::new(ctx, bot, user) };
    let page = super::page::page_stream(bot);
    // 2.x removes it with the bot's first transaction. Here every new row removes it: rows a tick inserted together are
    // rendered once all are in, so none would read as the first, and Turbo's remove of a target no longer on the page
    // does nothing (StreamElement#targetElementsById answers [], @hotwired/turbo).
    let mut out = vec![(page.clone(), turbo::remove("orders_list_placeholder"))];
    out.push((page.clone(), turbo::stream("prepend", "orders_list", &rows.timeline(&order))));
    if order.submitted() { out.push((page, turbo::stream("prepend", "orders_list", &rows.order(&order)))); }
    out.push((format!("user_{}:bot_updates", user.id), super::page::filters_broadcast(c, ctx, bot, user.hide_balances)?));
    Ok(out)
}

/// Bot#broadcast_updated_order: both rows of the order replaced, then the filters.
pub fn updated_order(c: &Connection, ctx: &Ctx, bot: &Bot, user: &User, id: i64) -> Result<Vec<(String, String)>, WebError> {
    let Some(order) = load_one(c, bot, id)? else { return Ok(vec![]) };
    // D-PENDING-MARKET-HIDDEN: a market order still pending is not on the page; one now final may not be either, so it is
    // prepended as a new order is (Turbo's prepend drops a child of the same id first). The bar it held at "Setting orders…"
    // (D-PENDING-MARKET-SETTING) is redrawn by the caller.
    if order.market { return if order.pending_market() { Ok(vec![]) } else { new_order(c, ctx, bot, user, id) }; }
    let rows = Rows { broadcast: true, ..Rows::new(ctx, bot, user) };
    let stream = format!("user_{}:bot_updates", user.id);
    Ok(vec![
        (stream.clone(), turbo::stream("replace", &format!("transaction_{id}"), &rows.order(&order))),
        (stream.clone(), turbo::stream("replace", &format!("timeline_transaction_{id}"), &rows.timeline(&order))),
        (stream, super::page::filters_broadcast(c, ctx, bot, user.hide_balances)?),
    ])
}
