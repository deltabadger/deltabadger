//! The settings column of the bot page: the main form of each bot type and every rule form 2.x
//! renders under it, switched on or not (bots/dca_multi_assets/_settings, bots/dca_indexes/_settings
//! and bots/settings/*). The forms render; submitting them is not served yet.
//!
//! Each rule is a sentence from the locale file with form controls in its placeholders, so the
//! controls are built here as markup, the way 2.x's form helpers build them, and handed to the
//! translation as already-safe arguments.
use super::{start, Asset, Bot, Kind, Ticker, MIN_COINS};
use crate::web::format::{self, input_value, Num};
use crate::web::i18n::{self, escape, Arg};
use crate::web::layout::Ctx;
use crate::web::{colors, WebError};
use crate::v2::BigDec;
use askama::Template;
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;

const AUTOWIDTH: &str = "data-controller=\"autowidth-input\" data-action=\"input-&gt;form--submit-after-delay#submit input-&gt;autowidth-input#resize\" data-form--move-cursor-to-end-target=\"input\"";
const SUBMIT_ON_CHANGE: &str = "data-action=\"change-&gt;form--submit#submit\"";
const NARROW: &str = "style=\"margin-left: 0.125rem; width: 50px;\"";

/// What every form of the column shares.
pub struct Forms<'a> {
    pub ctx: &'a Ctx,
    pub csrf: &'a str,
    pub bot: &'a Bot,
    /// `bot_path(bot)`: every form PATCHes it.
    pub path: String,
    /// BotHelper#hide_balances?: money figures are not shown; a running bot's money fields are still posted, but hidden.
    pub hide_balances: bool,
    /// The bot's user's zone name, for the starting-time rule.
    pub time_zone: &'a str,
    /// What the start validation left on the bot, when the status button ran it before these forms.
    pub check: Option<&'a start::Check>,
    /// bots/settings/_rebalance_info as the figures render it (`figure::rebalance`), or None while they are not ready: the
    /// note alone, and the readout follows on the figures' stream (D-REB-DRIFT-LATE).
    pub rebalance_info: Option<&'a str>,
    /// The side the rule forms are drawn for, when it is not the bot's own direction: a signal bot draws both (D-INFO-SIDE).
    pub selling: Option<bool>,
}

/// bots/settings/_amount_limit_info of a seller: what is left of "Don't sell more than N BASE", or nothing (balances hidden,
/// the cap off or not positive). Also Bot::BaseAmountLimitable#broadcast_base_amount_limit_update's content.
pub fn base_amount_limit_info(c: &Connection, locale: &str, bot: &Bot, hide_balances: bool, now: chrono::DateTime<chrono::Utc>) -> Result<String, WebError> {
    let active = bot.one_asset() && bot.on("base_amount_limited");
    if hide_balances || !active || !bot.number("base_amount_limit").is_some_and(|limit| limit.is_positive()) { return Ok(String::new()); }
    let Some((left, reached)) = crate::engine::accounting::web_base_cap(c, bot, now)? else { return Ok(String::new()) };
    let text = if reached {
        format!("<span class=\"text-success\">\n          {}\n        </span>", i18n::t(locale, "bot.settings.extra_amount_limit.sell_info.sold", &[]))
    } else {
        // `round(bot.decimals[:base] || 8)`: the first current member's base precision, while the bot has a quote one.
        let decimals = bot.quote_decimals().and_then(|_| bot.composition_tickers().first().map(|t| t.base_decimals)).unwrap_or(8);
        let base = bot.base_asset().and_then(|asset| asset.symbol.as_deref()).unwrap_or("");
        i18n::t(locale, "bot.settings.extra_amount_limit.sell_info.left", &[("amount", Arg::Text(&left.round(decimals).to_s())), ("base", Arg::Text(base))])
    };
    Ok(format!("<span id=\"settings-amount-limit-info\">\n      {text}\n    </span>\n"))
}

/// bots/settings/_rebalance_info while the rule is on: the note, then, unless a halted swap reads none, the drift readout,
/// green when it is above the threshold and a trade can be made (`below_minimum` is Bot::Rebalanceable#rebalance_below_minimum?).
pub fn rebalance_info(locale: &str, ambiguous: bool, drift: Option<&BigDec>, threshold: Option<&BigDec>, below_minimum: bool) -> String {
    let readout = match (drift, threshold) {
        (Some(drift), Some(threshold)) if !ambiguous => {
            let tripped = drift > threshold;
            let blocked = tripped && below_minimum;
            let shown = (drift * &BigDec::from_i64(100)).round(1).to_s_f();
            format!("<div class=\"{}\">\n          {}\n          {}\n        </div>", if tripped && !blocked { "text-success" } else { "" },
                    i18n::t(locale, "bot.settings.rebalance.drift", &[("drift", Arg::Text(&shown))]),
                    if blocked { i18n::t(locale, "bot.settings.rebalance.below_minimum", &[]) } else { String::new() })
        }
        _ => String::new(),
    };
    format!("<small id=\"settings-rebalance-info\" class=\"small-info\">\n    <div>{}</div>\n    {readout}\n  </small>\n", i18n::t(locale, "bot.settings.rebalance.note", &[]))
}

/// 2.x's inline form errors: a field whose attribute has an error is followed by the message, its first letter raised.
fn error_line(message: &str) -> String {
    let mut characters = message.chars();
    let raised: String = characters.next().map(|first| first.to_uppercase().chain(characters).collect()).unwrap_or_default();
    format!("\n             <div class=\"form__info form__info--invalid\">{}</div>\n", escape(&raised))
}

fn disabled(on: bool) -> &'static str {
    if on { " disabled=\"disabled\"" } else { "" }
}

/// `disabled` on a field with an error: 2.x's inline form errors have Nokogiri write the tag again, and it
/// writes a boolean attribute bare. A working bot's fields are disabled, and the start validation runs for it too.
fn disabled_field(on: bool, invalid: bool) -> &'static str {
    match (on, invalid) { (true, true) => " disabled", (on, _) => disabled(on) }
}

impl Forms<'_> {
    fn rejected(&self, field: &str) -> Option<String> {
        self.check?.rejected.get(field).map(rejected_value)
    }

    fn field_error(&self, field: &str) -> Option<String> {
        let errors: Vec<&str> = self.check?.errors.iter().filter(|e| e.field == field).map(|e| e.message.as_str()).collect();
        (!errors.is_empty()).then(|| errors.join(", "))
    }

    fn key(&self) -> &'static str {
        self.bot.param_key()
    }

    fn t(&self, key: &str, args: &[(&str, Arg)]) -> String {
        i18n::t(self.ctx.locale, key, args)
    }

    fn locked(&self) -> bool {
        self.bot.working()
    }

    /// Hide balances hides a money input only while the bot runs: a stopped bot's inputs stay editable.
    fn hide_inputs(&self) -> bool {
        self.hide_balances && self.locked()
    }

    /// The side these forms are for: the explicit one, else the bot's direction.
    fn selling(&self) -> bool {
        self.selling.unwrap_or_else(|| self.bot.selling())
    }

    /// `form_with model: bot, url: path, method: :patch, class: "widget rule …"` with the class-toggle wiring.
    fn open_rule(&self, active: bool) -> String {
        format!("<form class=\"widget rule {}\" data-controller=\"class-toggle form--submit form--submit-after-delay form--move-cursor-to-end form--html5-validations\" \
                 data-class-toggle-target=\"togglable\" data-class-toggle-toggle-classes-value=\"[&quot;rule--active&quot;,&quot;rule--inactive&quot;]\" data-turbo-stream=\"true\" \
                 action=\"{}\" accept-charset=\"UTF-8\" method=\"post\"><input type=\"hidden\" name=\"_method\" value=\"patch\" /><input type=\"hidden\" name=\"authenticity_token\" value=\"{}\" />",
                if active { "rule--active" } else { "rule--inactive" }, escape(&self.path), escape(self.csrf))
    }

    /// `f.check_box name`: the hidden "0" and the box.
    fn check_box(&self, name: &str, checked: bool, locked: bool) -> String {
        let key = self.key();
        format!("<input name=\"{key}[{name}]\"{locked} type=\"hidden\" value=\"0\" /><input data-action=\"change-&gt;form--submit#submit change-&gt;class-toggle#toggle\"{locked} type=\"checkbox\" value=\"1\"{checked} name=\"{key}[{name}]\" id=\"{key}_{name}\" />",
                locked = disabled(locked), checked = if checked { " checked=\"checked\"" } else { "" })
    }

    /// `f.select name, options, { selected: }, data: { action: … }, disabled: bot.working?`.
    fn select(&self, name: &str, options: &[(String, String)], selected: &str) -> String {
        if let Some(error) = self.field_error(name) { return self.invalid_select(name, options, selected, &error); }
        let key = self.key();
        let options: Vec<String> = options.iter().map(|(label, value)| {
            format!("<option{} value=\"{}\">{}</option>", if value == selected { " selected=\"selected\"" } else { "" }, escape(value), escape(label))
        }).collect();
        format!("<select {SUBMIT_ON_CHANGE}{} name=\"{key}[{name}]\" id=\"{key}_{name}\">{}</select>", disabled(self.locked()), options.join("\n"))
    }

    /// A select whose attribute has an error, as 2.x's inline form errors leave it:
    /// Nokogiri writes the tag again, with the class it was given last and its boolean attribute bare,
    /// and the message follows.
    fn invalid_select(&self, name: &str, options: &[(String, String)], selected: &str, message: &str) -> String {
        let key = self.key();
        let options: Vec<String> = options.iter().map(|(label, value)| {
            format!("<option{} value=\"{}\">{}</option>", if value == selected { " selected" } else { "" }, escape(value), escape(label))
        }).collect();
        format!("<select {SUBMIT_ON_CHANGE}{} name=\"{key}[{name}]\" id=\"{key}_{name}\" class=\" is-invalid\">{}</select>{}", disabled_field(self.locked(), true), options.join("\n"), error_line(message))
    }

    /// The pill a select sits in: the chosen option's words, and the select over them.
    fn pill(&self, words: &str, select: &str) -> String {
        format!("<div class=\"sinput sinput--select {}\">            {}\n            {select}\n</div>", if self.locked() { "sinput--disabled" } else { "" }, escape(words))
    }

    /// `f.number_field name, value:, class: 'sinput numeric-input', step:, size: 2, …`.
    fn number(&self, name: &str, value: Option<&str>, step: &str, extra: &str, locked: bool) -> String {
        let key = self.key();
        let rejected = self.rejected(name);
        let value = rejected.as_deref().or(value).map(|value| format!("value=\"{}\" ", escape(value))).unwrap_or_default();
        let error = self.field_error(name);
        let class = if error.is_some() { " is-invalid" } else { "" };
        let mut out = format!("<input {value}{extra}class=\"sinput numeric-input{class}\" step=\"{step}\" size=\"2\" {AUTOWIDTH} {NARROW}{} type=\"number\" name=\"{key}[{name}]\" id=\"{key}_{name}\" />", disabled_field(locked, error.is_some()));
        if let Some(error) = error { out.push_str(&error_line(&error)); }
        out
    }

    /// BotHelper#amount_field: a number field, or with balances hidden a hidden field that still posts the value.
    fn amount(&self, name: &str, value: Option<&str>, extra: &str) -> String {
        if !self.hide_inputs() { return self.number(name, value, "any", extra, self.locked()); }
        let key = self.key();
        let rejected = self.rejected(name);
        let value = rejected.as_deref().or(value).map(|value| format!("value=\"{}\" ", escape(value))).unwrap_or_default();
        format!("<input {value}type=\"hidden\" name=\"{key}[{name}]\" id=\"{key}_{name}\" />")
    }

    /// One rule: its switch, and its sentence inside a label for that switch.
    fn rule(&self, active: bool, switch: &str, checked: bool, switch_locked: bool, body: &str) -> String {
        let key = self.key();
        format!("{}\n  <div class=\"toggle-group\">\n    <div class=\"toggle\">\n      {}\n      <div class=\"toggle__style\"></div>\n    </div>\n    <div class=\"toggle-group__info\">\n      \
                 <div class=\"toggle-group__info__label\">\n        <label class=\"conversational conversational--small conversational--disabled\" for=\"{key}_{switch}\">\n{body}</label>      </div>\n    </div>\n  </div>\n</form>",
                self.open_rule(active), self.check_box(switch, checked, switch_locked))
    }

    fn quote(&self) -> &str {
        self.bot.quote_symbol().unwrap_or("USD")
    }

    /// bots/settings/_smart_intervals.html.erb, with its info line.
    pub fn smart_intervals(&self) -> String {
        let bot = self.bot;
        if bot.sells_base_amount() { return self.smart_intervals_sell(); }
        let minimum = start::smart_interval_minimum(bot);
        let stored = bot.number("smart_interval_quote_amount");
        // `[amount, min_amount].max.to_d`: the stored amount unless the floor is above it.
        let value = self.rejected("smart_interval_quote_amount").or_else(|| stored.as_ref().and_then(|amount| input_value(if minimum.value.to_f() > amount.to_f() { &minimum.value } else { amount })));
        let message = start::smart_interval_minimum_message(bot, &minimum, self.ctx.locale)
            .map(|message| format!(" data-html5-range-underflow-message=\"{}\"", escape(&message))).unwrap_or_default();
        let error = self.check.and_then(|check| check.smart_interval_quote_amount.as_deref());
        let key = self.key();
        let shown = value.as_ref().map(|value| format!("value=\"{}\" ", escape(value))).unwrap_or_default();
        let mut field = if self.hide_inputs() {
            format!("<input {shown}{}type=\"hidden\" name=\"{key}[smart_interval_quote_amount]\" id=\"{key}_smart_interval_quote_amount\" />", if error.is_some() { "class=\" is-invalid\" " } else { "" })
        } else {
            // The number field carries the floor and its message.
            format!("<input {shown}min=\"{}\" class=\"sinput numeric-input{}\" step=\"any\" size=\"2\" {AUTOWIDTH}{message} {NARROW}{} type=\"number\" name=\"{key}[smart_interval_quote_amount]\" id=\"{key}_smart_interval_quote_amount\" />",
                    minimum.value.to_s(), if error.is_some() { " is-invalid" } else { "" }, disabled_field(self.locked(), error.is_some()))
        };
        if let Some(error) = error { field.push_str(&error_line(error)); }
        let sentence = self.t("bot.settings.smart_intervals.sentence_html", &[("amount_html", Arg::Html(&format!("<div>              {field}\n</div>"))), ("quote", Arg::Text(self.quote()))]);
        let active = bot.on("smart_intervaled");
        let mut info = String::new();
        if let (false, true, Some(amount), Some(quote_amount), Some(effective)) = (self.hide_balances, active, stored.filter(Num::is_positive), bot.number("quote_amount").filter(Num::is_positive), bot.effective().filter(|e| e.seconds().is_finite() && (0.0..=super::MAX_SPAN_SECONDS).contains(&e.seconds()))) {
            let decimals = bot.quote_decimals().unwrap_or(2);
            let interval = i18n::text(self.ctx.locale, &format!("bot.{}", bot.text("interval").unwrap_or("")), &[]);
            let words = format::distance_of_time_in_words(effective.seconds(), self.ctx.now, self.ctx.locale);
            info = format!("<small id=\"settings-smart-intervals-info\" class=\"small-info\">\n    {}\n  </small>\n", self.t("bot.settings.smart_intervals.info", &[
                ("quote_amount", Arg::Text(&quote_amount.round(decimals).to_s())), ("quote", Arg::Text(self.quote())), ("interval", Arg::Text(&interval)),
                ("amount", Arg::Text(&amount.round(decimals).to_s())), ("smart_interval", Arg::Text(&words)),
            ]));
        }
        self.rule(active, "smart_intervaled", active, self.locked(), &format!("            {sentence}\n            {info}\n"))
    }

    /// bots/settings/_smart_intervals.html.erb while selling a base amount: the sell amount split into base units.
    fn smart_intervals_sell(&self) -> String {
        let bot = self.bot;
        let minimum = bot.base_minimum();
        let base = bot.base_asset().and_then(|asset| asset.symbol.as_deref()).unwrap_or("");
        let stored = bot.number("smart_interval_base_amount");
        let sell_amount = bot.number("sell_amount").and_then(|n| n.to_d());
        // `smart_interval_base_amount.presence || (sell_amount.present? ? sell_amount / 10 : min_amount)`, then `[current.to_d, min_amount.to_d].max`.
        let current = stored.as_ref().and_then(Num::to_d).or_else(|| sell_amount.as_ref().and_then(|amount| amount.div(&BigDec::from_i64(10))))
            .or_else(|| minimum.value.to_d());
        let floor = minimum.value.to_d();
        let value = match (current, floor) { (Some(current), Some(floor)) if floor > current => Some(floor), (current, floor) => current.or(floor) };
        let value = value.and_then(|value| input_value(&Num::Dec(value)));
        let mut as_base = bot.clone();
        as_base.quote_asset = bot.base_asset().cloned();
        let message = start::smart_interval_minimum_message(&as_base, &minimum, self.ctx.locale)
            .map(|message| format!(" data-html5-range-underflow-message=\"{}\"", escape(&message))).unwrap_or_default();
        let key = self.key();
        let shown = value.as_ref().map(|value| format!("value=\"{}\" ", escape(value))).unwrap_or_default();
        let error = self.field_error("smart_interval_base_amount");
        let mut field = if self.hide_inputs() {
            format!("<input {shown}{}type=\"hidden\" name=\"{key}[smart_interval_base_amount]\" id=\"{key}_smart_interval_base_amount\" />", if error.is_some() { "class=\" is-invalid\" " } else { "" })
        } else {
            format!("<input {shown}min=\"{}\" class=\"sinput numeric-input{}\" step=\"any\" size=\"2\" {AUTOWIDTH}{message} {NARROW}{} type=\"number\" name=\"{key}[smart_interval_base_amount]\" id=\"{key}_smart_interval_base_amount\" />",
                    minimum.value.to_s(), if error.is_some() { " is-invalid" } else { "" }, disabled_field(self.locked(), error.is_some()))
        };
        if let Some(error) = error { field.push_str(&error_line(&error)); }
        let sentence = self.t("bot.settings.smart_intervals.sell_sentence_html", &[("amount_html", Arg::Html(&format!("<div>              {field}\n</div>"))), ("base", Arg::Text(base))]);
        let active = bot.on("smart_intervaled");
        let mut info = String::new();
        let decimals = bot.tickers.iter().map(|ticker| ticker.base_decimals).min().unwrap_or(8);
        if let (false, true, Some(split), Some(amount), Some(effective)) = (self.hide_balances, active, stored.and_then(|n| n.to_d()).filter(BigDec::is_positive), sell_amount.filter(BigDec::is_positive), bot.effective()) {
            let interval = i18n::text(self.ctx.locale, &format!("bot.{}", bot.sell_interval().unwrap_or("")), &[]);
            let words = format::distance_of_time_in_words(effective.seconds(), self.ctx.now, self.ctx.locale);
            info = format!("<small id=\"settings-smart-intervals-info\" class=\"small-info\">\n    {}\n  </small>\n", self.t("bot.settings.smart_intervals.sell_info", &[
                ("base_amount", Arg::Text(&Num::Dec(amount).round(decimals).to_s())), ("base", Arg::Text(base)), ("interval", Arg::Text(&interval)),
                ("amount", Arg::Text(&Num::Dec(split).round(decimals).to_s())), ("smart_interval", Arg::Text(&words)),
            ]));
        }
        self.rule(active, "smart_intervaled", active, self.locked(), &format!("            {sentence}\n            {info}\n"))
    }

    /// bots/settings/_limit_orders.html.erb: Hyperliquid locks the switch on; working locks the distance too.
    pub fn limit_orders(&self) -> String {
        let bot = self.bot;
        let limit_locked = bot.exchange.class == "Exchanges::Hyperliquid";
        let active = limit_locked || bot.on("limit_ordered");
        let error = self.field_error("limit_ordered").filter(|_| limit_locked);
        let distance = bot.number("limit_order_pcnt_distance");
        let value = distance.as_ref().and_then(Num::to_d).and_then(|share| input_value(&Num::Dec(&share * &BigDec::from_i64(100))));
        let mut field = self.number("limit_order_pcnt_distance", value.as_deref(), "any", "", self.locked());
        // field_error_proc also processes the limit_ordered label, marking its first nested input invalid.
        if error.is_some() {
            field = field.replace("class=\"sinput numeric-input\"", "class=\"sinput numeric-input is-invalid\"")
                .replace(" disabled=\"disabled\"", " disabled").replace(" />", ">");
        }
        // A sell limit order sits above the price, so the sentence turns round.
        let sentence = self.t(if bot.selling() { "bot.settings.limit_orders.sentence_sell_html" } else { "bot.settings.limit_orders.sentence_html" }, &[("amount_html", Arg::Html(&format!("<div>            {field}\n</div>")))]);
        let mut info = String::new();
        if active && distance.is_some_and(|d| d.is_positive()) && bot.number("quote_amount").is_some_and(|q| q.is_positive()) {
            info = format!("<small id=\"settings-limit-orders-info\" class=\"small-info\">\n    {}\n  </small>\n", self.t("bot.settings.limit_orders.info", &[
                ("exchange", Arg::Text(&bot.exchange.name)), ("maker_fee", Arg::Text(bot.exchange.maker_fee.as_deref().unwrap_or(""))),
            ]));
        }
        if !limit_locked { return self.rule(active, "limit_ordered", active, self.locked(), &format!("          {sentence}\n            {info}\n")); }
        let key = self.key();
        let (checkbox, label_indent, label_error) = if let Some(error) = error {
            // Nokogiri serializes the invalid checkbox and label; their boolean attributes become bare.
            info = info.replace("&#39;", "'").replace("&quot;", "\"");
            let checkbox = format!("<input name=\"{key}[limit_ordered]\" disabled=\"disabled\" type=\"hidden\" value=\"0\" />             \
                <input data-action=\"change-&gt;form--submit#submit change-&gt;class-toggle#toggle\" disabled type=\"checkbox\" value=\"1\" checked \
                name=\"{key}[limit_ordered]\" id=\"{key}_limit_ordered\" class=\" is-invalid\">{}", error_line(&error));
            (checkbox, "             ", error_line(&error))
        } else { (self.check_box("limit_ordered", true, true), "", String::new()) };
        let tooltip = self.t("bot.settings.limit_orders.locked_tooltip", &[]);
        format!("{}\n  <div class=\"toggle-group\">\n    <div class=\"toggle\" data-controller=\"tooltip\" data-action=\"mouseenter-&gt;tooltip#showTooltip mouseleave-&gt;tooltip#hideTooltip\" data-tooltip-fixed-value=\"true\">\n      \
                 {checkbox}\n      <div class=\"toggle__style\"></div>\n        <div class=\"tooltip tooltip--smart-allocation\">{tooltip}</div>\n</div>    <div class=\"toggle-group__info\">\n      \
                 <div class=\"toggle-group__info__label\">\n        {label_indent}<label class=\"conversational conversational--small conversational--disabled\" for=\"{key}_limit_ordered\">\n          \
                 {sentence}\n            {info}\n</label>{label_error}      </div>\n    </div>\n  </div>\n</form>", self.open_rule(active))
    }

    /// bots/settings/_starting_time.html.erb: a weekday or "every day" with a clock time, or a date and time, in the user's zone.
    pub fn starting_time(&self) -> Result<String,WebError> {
        let (bot, key) = (self.bot, self.key());
        let zone = if self.time_zone.trim().is_empty() { "UTC" } else { self.time_zone };
        let (default_mode, default_time) = format::default_start_time_selection(self.ctx.now, zone).unwrap_or(("monday", "09:30".to_string()));
        let mode = bot.text("start_time_mode").filter(|mode| !mode.trim().is_empty()).unwrap_or(default_mode);
        let options: Vec<(String, String)> = start::MODES.iter().map(|m| (i18n::text(self.ctx.locale, &format!("bot.settings.starting_time.modes.options.{m}"), &[]), m.to_string())).collect();
        // The start validation's one error on the mode: the rule is on and no mode was ever chosen. Only a bot that is not working is validated.
        let select = if self.check.is_some_and(|check| check.start_time_mode) {
            self.invalid_select("start_time_mode", &options, mode, &i18n::text(self.ctx.locale, "activerecord.errors.models.bot.attributes.start_time_mode.inclusion", &[]))
        } else {
            self.select("start_time_mode", &options, mode)
        };
        let pill = format!("<div class=\"sinput sinput--select {}\">\n            {}\n            {select}\n          </div>", if self.locked() { "sinput--disabled" } else { "" },
                           self.t(&format!("bot.settings.starting_time.modes.display.{mode}"), &[]));
        let field = if mode == "date" {
            // The stored start is UTC; the field shows it in the user's zone. Without one: today, at the default time.
            let stored = crate::codec::optional_time(bot.settings.get("start_at")).map_err(|e|super::data(format!("{e:?}")))?.map(|at| format::datetime_local(at, zone));
            let value = stored.unwrap_or_else(|| format!("{}T{default_time}", format::datetime_local(self.ctx.now, zone).split('T').next().unwrap_or("")));
            let error = self.check.and_then(|check| check.start_at);
            format!("<input value=\"{}\" class=\"sinput sinput--datetime{}\" {SUBMIT_ON_CHANGE}{} type=\"datetime-local\" name=\"{key}[start_at]\" id=\"{key}_start_at\" />{}", escape(&value),
                    if error.is_some() { " is-invalid" } else { "" }, disabled_field(self.locked(), error.is_some()),
                    error.map(|kind| error_line(&i18n::text(self.ctx.locale, &format!("activerecord.errors.models.bot.attributes.start_at.{kind}"), &[]))).unwrap_or_default())
        } else {
            let value = bot.text("start_time_of_day").filter(|time| !time.trim().is_empty()).map_or_else(|| if mode == "hour" { "00:00".to_string() } else { default_time.clone() }, str::to_string);
            let error = self.check.is_some_and(|check| check.start_time_of_day);
            format!("<input value=\"{}\" class=\"sinput{}\" {SUBMIT_ON_CHANGE}{} type=\"time\" name=\"{key}[start_time_of_day]\" id=\"{key}_start_time_of_day\" />{}", escape(&value),
                    if error { " is-invalid" } else { "" }, disabled_field(self.locked(), error),
                    if error { error_line(&i18n::text(self.ctx.locale, "activerecord.errors.models.bot.attributes.start_time_of_day.invalid", &[])) } else { String::new() })
        };
        let active = bot.start_time_enabled();
        Ok(format!("{}\n  <div class=\"toggle-group\">\n    <div class=\"toggle\">\n      {}\n      <div class=\"toggle__style\"></div>\n    </div>\n    <div class=\"toggle-group__info\">\n      <div class=\"toggle-group__info__label\">\n        \
                 <div class=\"conversational conversational--small conversational--disabled\">\n          {pill}\n\n            {field}\n          <span>{}</span>\n        </div>\n      </div>\n    </div>\n  </div>\n</form>",
                self.open_rule(active), self.check_box("start_time_enabled", active, self.locked()), escape(&format::zone_abbreviation(self.ctx.now, zone))))
    }

    /// bots/settings/_amount_limit.html.erb, buying: "Don't spend more than N QUOTE", and what is left of it.
    pub fn amount_limit(&self, c: &Connection) -> Result<String, WebError> {
        let bot = self.bot;
        if bot.selling() {
            // "Don't sell more than N BASE", and what is left of it (Bots::DcaMultiAsset#base_amount_limited?: a one-asset basket's).
            let active = bot.one_asset() && bot.on("base_amount_limited");
            let value = bot.number("base_amount_limit").as_ref().and_then(input_value);
            let field = self.amount("base_amount_limit", value.as_deref(), "");
            let base = bot.base_asset().and_then(|asset| asset.symbol.as_deref()).unwrap_or("");
            let sentence = self.t("bot.settings.extra_amount_limit.sell_sentence_html", &[("value_html", Arg::Html(&format!("<div>            {field}\n</div>"))), ("base", Arg::Text(base))]);
            let info = base_amount_limit_info(c, self.ctx.locale, bot, self.hide_balances, self.ctx.now)?;
            return Ok(self.rule(active, "base_amount_limited", active, self.locked(), &format!("            {sentence}\n          {info}\n")));
        }
        let active = bot.on("quote_amount_limited");
        let value = bot.number("quote_amount_limit").as_ref().and_then(input_value);
        let field = self.amount("quote_amount_limit", value.as_deref(), "");
        let sentence = self.t("bot.settings.extra_amount_limit.sentence_html", &[("value_html", Arg::Html(&format!("<div>            {field}\n</div>"))), ("quote", Arg::Text(bot.quote_symbol().unwrap_or("")))]);
        let mut info = String::new();
        if !self.hide_balances && active && bot.number("quote_amount_limit").is_some_and(|limit| limit.is_positive()) {
            if let Some(limit) = start::amount_limit(c, bot)? {
                info = match &limit.left {
                    // An unknown spend (a closed buy that never reported its cost): the figure is left out, and every line of that branch is ERB code.
                    None => "<span id=\"settings-amount-limit-info\">\n  </span>\n".to_string(),
                    Some(left) => {
                        let text = if limit.reached {
                            format!("<span class=\"text-success\">\n          {}\n        </span>", self.t("bot.settings.extra_amount_limit.info.spent", &[]))
                        } else {
                            // 2.x rounds to `decimals[:quote]`; without a ticker it has none and raises.
                            let decimals = bot.quote_decimals().ok_or_else(|| WebError::Config(format!("bot {}: a spending cap and no ticker to round it by", bot.id)))?;
                            self.t("bot.settings.extra_amount_limit.info.left", &[("amount", Arg::Text(&left.round(decimals).to_s())), ("quote", Arg::Text(bot.quote_symbol().unwrap_or("")))])
                        };
                        format!("<span id=\"settings-amount-limit-info\">\n      {text}\n  </span>\n")
                    }
                };
            }
        }
        Ok(self.rule(active, "quote_amount_limited", active, self.locked(), &format!("            {sentence}\n          {info}\n")))
    }

    /// bots/settings/_rebalance.html.erb. Unlike its siblings it is never locked: the rule is its own leg, independent of
    /// the schedule.
    pub fn rebalance(&self) -> String {
        // Bot::Rebalanceable#rebalance_threshold, shown as a percentage.
        let threshold = self.bot.rebalance_threshold();
        let value = threshold.and_then(|share| input_value(&Num::Dec(&share * &BigDec::from_i64(100))));
        let field = self.number("rebalance_threshold", value.as_deref(), "any", "", false);
        let sentence = self.t("bot.settings.rebalance.sentence_html", &[("value_html", Arg::Html(&format!("<div>            {field}\n</div>")))]);
        let active = self.bot.rebalance_enabled();
        let info = match self.rebalance_info {
            _ if !active => String::new(),
            Some(info) => info.to_string(),
            None => rebalance_info(self.ctx.locale, false, None, None, false),
        };
        self.rule(active, "rebalance_enabled", active, false, &format!("          {sentence}\n          {info}\n"))
    }

    /// BotHelper#trigger_mode_select_options and #trigger_mode_for, buying: "Buy only", "Start buying", and for a basket the flip.
    /// BotHelper#trigger_prefix: a condition's keys, or their sell-side mirror while selling.
    fn k(&self, name: &str) -> String {
        if self.selling() { format!("sell_{name}") } else { name.to_string() }
    }

    fn side(&self) -> &'static str {
        if self.selling() { "selling" } else { "buying" }
    }

    /// BotHelper#trigger_mode_select_options and #trigger_mode_for, on the active side: "Buy only"/"Sell only", "Start buying"/"Start selling", and for a basket the flip.
    fn trigger_mode(&self, rule: &str) -> (Vec<(String, String)>, &'static str) {
        let tokens: &[&str] = if rule == "price_drop_limit" { &["start", "flip"] } else { &["restrict", "start", "flip"] };
        // D-COND-FORMS-INDEX: no flip where the bot has no direction to flip (conditions::support).
        let flip = if self.selling() { "start_buying" } else { "start_selling" };
        let flips = crate::engine::conditions::TRIGGERS.iter().find(|(_, prefix)| *prefix == rule)
            .is_none_or(|(r, _)| crate::engine::conditions::support(self.bot.kind, *r, self.selling(), flip) != crate::engine::conditions::Support::Inapplicable);
        let side = self.side();
        let flips = flips && !self.bot.buys_only();
        let options = tokens.iter().filter(|token| flips || **token != "flip").map(|token| (i18n::text(self.ctx.locale, &format!("bot.settings.trigger_mode.{token}_{side}"), &[]), token.to_string())).collect();
        let keys = self.k(rule);
        let current = if matches!(self.bot.text(&format!("{keys}_action")), Some("start_selling" | "start_buying")) { "flip" }
            else if rule == "price_drop_limit" { "start" }
            else if self.bot.text(&format!("{keys}_timing_condition")) == Some("while") { "restrict" } else { "start" };
        (options, current)
    }

    fn mode_pill(&self, rule: &str) -> String {
        let (options, current) = self.trigger_mode(rule);
        self.pill(&i18n::text(self.ctx.locale, &format!("bot.settings.trigger_mode.{current}_{}", self.side()), &[]), &self.select(&format!("{}_mode", self.k(rule)), &options, current))
    }

    /// The stored id of the member a condition watches, as a string for comparing with option values.
    fn watched(&self, rule: &str) -> String {
        self.bot.setting(&format!("{}_in_ticker_id", self.k(rule))).map(|value| value.as_i64().map_or_else(|| value.as_str().unwrap_or("").to_string(), |id| id.to_string())).unwrap_or_default()
    }

    /// The member a condition names: a select over `options` (label, ticker id) when there are several, else the one's label.
    fn subject(&self, rule: &str, options: &[(String, String)]) -> String {
        if let Some(label) = lone_subject(options) { return label; }
        let watched = self.watched(rule);
        let label = options.iter().find(|(_, id)| *id == watched).map(|(label, _)| label.as_str()).unwrap_or("");
        format!("<div class=\"sinput sinput--select {}\">              {}\n              {}\n</div>", if self.locked() { "sinput--disabled" } else { "" }, escape(label), self.select(&format!("{}_in_ticker_id", self.k(rule)), options, &watched))
    }

    fn stored(&self, name: &str) -> Option<String> {
        self.bot.number(name).as_ref().and_then(input_value)
    }

    /// The loader an active condition shows until its reading arrives (`bots/settings/_*_info`, cold); the price rule's
    /// reading once the engine has one for the active side within its 20 s (`bot.price_limit_info_from_cache`).
    fn info_loader(&self, rule: &str) -> String {
        let side = crate::engine::conditions::side_of(self.selling());
        let target = info_target(self.bot, rule, side).unwrap_or_default();
        {
            if let Some(info) = crate::engine::conditions::live_info(self.bot.transient.get(crate::engine::conditions::INFO_KEY), rule, side, self.ctx.now) {
                return condition_info(self.ctx.locale, self.bot, rule, self.selling(), info, &target);
            }
        }
        // D-INFO-SIDE: a side that is not the bot's active one is named in the request.
        let named = if side == crate::engine::conditions::side_of(self.bot.selling()) { String::new() } else { format!(",&quot;side&quot;:&quot;{side}&quot;") };
        format!("<small id=\"{target}\" class=\"small-info\">\n      <div data-controller=\"broadcast--on-connect\" data-broadcast--on-connect-method-value=\"{rule}_info_update\" \
                 data-broadcast--on-connect-method-args-value=\"{{&quot;bot_id&quot;:{}{named}}}\" class=\"loader--small\" style=\"position: unset; float: left; margin-top: 1rem;\"></div>\n  </small>",
                self.bot.id)
    }

    /// The four conditions of a basket (bots/settings/_price_limit, _price_drop_limit, _moving_average_limit, _indicator_limit).
    /// `members` are BotHelper#base_select_options, `pairs` #ticker_select_options: (label, ticker id), sorted by label.
    pub fn conditions(&self, members: &[(String, String)], pairs: &[(String, String)]) -> String {
        self.conditions_with_subjects(|rule| if matches!(rule, "price_limit" | "price_drop_limit") { members } else { pairs })
    }

    /// Each rule receives its own subjects; an index rule may keep only its own departed member.
    fn conditions_with_subjects<'a>(&self, subjects: impl Fn(&str) -> &'a [(String, String)]) -> String {
        let price = self.price_limit(subjects("price_limit"));
        self.other_conditions(subjects, price)
    }

    /// bots/settings/_price_limit on the active side; `members` (label, ticker id) are the subjects it can watch.
    pub fn price_limit(&self, members: &[(String, String)]) -> String {
        let (bot, locale) = (self.bot, self.ctx.locale);
        // BotHelper#trigger_prefix: the sell side's mirror of every key while selling.
        let k = |name: &str| self.k(name);
        let quote = bot.quote_symbol().unwrap_or("");
        let words = |key: String| i18n::text(locale, &key, &[]);
        let boxed = |field: String| format!("<div>            {field}\n</div>");
        let timing = bot.text(&k("price_limit_timing_condition")).unwrap_or("");
        let condition = bot.text(&k("price_limit_value_condition")).unwrap_or("");
        let conditions: Vec<(String, String)> = ["above", "below", "between"].iter().filter(|name| **name != "between" || timing == "while")
            .map(|name| (words(format!("bot.settings.extra_price_limit.value_condition.{name}")), name.to_string())).collect();
        let condition_pill = self.pill(&words(format!("bot.settings.extra_price_limit.value_condition.{condition}")), &self.select(&k("price_limit_value_condition"), &conditions, condition));
        let price = if condition == "between" {
            let lower = boxed(self.number(&k("price_limit_range_lower_bound"), self.stored(&k("price_limit_range_lower_bound")).as_deref(), "any", "", self.locked()));
            let upper = boxed(self.number(&k("price_limit_range_upper_bound"), self.stored(&k("price_limit_range_upper_bound")).as_deref(), "any", "", self.locked()));
            self.t("bot.settings.extra_price_limit.price_limit_range_input_html", &[("lower_bound_value_html", Arg::Html(&lower)), ("upper_bound_value_html", Arg::Html(&upper)), ("quote", Arg::Text(quote))])
        } else {
            let value = boxed(self.number(&k("price_limit"), self.stored(&k("price_limit")).as_deref(), "any", "", self.locked()));
            self.t("bot.settings.extra_price_limit.price_limit_input_html", &[("value_html", Arg::Html(&value)), ("quote", Arg::Text(quote))])
        };
        let active = bot.on(&k("price_limited"));
        let sentence = self.t("bot.settings.extra_price_limit.sentence_html", &[
            ("timing_condition_html", Arg::Html(&self.mode_pill("price_limit"))), ("value_condition_html", Arg::Html(&condition_pill)), ("price_input_html", Arg::Html(&price)),
            ("base_html", Arg::Html(&self.subject("price_limit", members))), ("quote", Arg::Text(quote)), ("count", Arg::Count(members.len() as i64)),
        ]);
        format!("  \n{}\n", self.rule(active, &k("price_limited"), active, self.locked(), &format!("          {sentence}\n          {}\n", if active { self.info_loader("price_limit") } else { String::new() })))
    }

    /// The rest of a basket's conditions, after its price rule (`out`).
    fn other_conditions<'a>(&self, subjects: impl Fn(&str) -> &'a [(String, String)], mut out: String) -> String {
        if !self.bot.candle_rules() { return out; }
        let (bot, locale) = (self.bot, self.ctx.locale);
        let k = |name: &str| self.k(name);
        let side = self.side();
        let words = |key: String| i18n::text(locale, &key, &[]);
        let boxed = |field: String| format!("<div>            {field}\n</div>");

        // Price drop limit.
        let members = subjects("price_drop_limit");
        let window = bot.text(&k("price_drop_limit_time_window_condition")).unwrap_or("");
        // BotHelper#price_drop_limit_time_window_condition_select_options: a high to fall from while buying, a low to rise from while selling.
        let (window_names, namespace): (&[&str], &str) = if self.selling() { (&["twenty_four_hours", "seven_days"], "sell_time_window_condition") } else { (&["ath", "twenty_four_hours"], "time_window_condition") };
        let windows: Vec<(String, String)> = window_names.iter().map(|name| (words(format!("bot.settings.extra_price_drop_limit.{namespace}.{name}")), name.to_string())).collect();
        let window_pill = self.pill(&words(format!("bot.settings.extra_price_drop_limit.{namespace}.{window}")), &self.select(&k("price_drop_limit_time_window_condition"), &windows, window));
        let drop = bot.number(&k("price_drop_limit")).and_then(|share| share.to_d()).and_then(|share| input_value(&Num::Dec(&share * &BigDec::from_i64(100))));
        let active = bot.on(&k("price_drop_limited"));
        let (mode_options, mode) = self.trigger_mode("price_drop_limit");
        let mode_pill = format!("<div class=\"sinput sinput--select {}\">              {}\n              {}\n</div>", if self.locked() { "sinput--disabled" } else { "" },
                                escape(&words(format!("bot.settings.trigger_mode.{mode}_{side}"))), self.select(&k("price_drop_limit_mode"), &mode_options, mode));
        let sentence = self.t(if self.selling() { "bot.settings.extra_price_drop_limit.sell_mode_sentence_html" } else { "bot.settings.extra_price_drop_limit.mode_sentence_html" }, &[
            ("mode_html", Arg::Html(&mode_pill)), ("base_html", Arg::Html(&self.subject("price_drop_limit", members))),
            ("value_html", Arg::Html(&boxed(self.number(&k("price_drop_limit"), drop.as_deref(), "any", "", self.locked())))),
            ("time_window_condition_html", Arg::Html(&window_pill)), ("count", Arg::Count(members.len() as i64)),
        ]);
        out.push_str(&format!("  \n{}\n", self.rule(active, &k("price_drop_limited"), active, self.locked(), &format!("          {sentence}\n          {}\n", if active { self.info_loader("price_drop_limit") } else { String::new() }))));

        // Moving average limit.
        let pairs = subjects("moving_average_limit");
        const TIMEFRAMES: [&str; 6] = ["one_hour", "four_hours", "one_day", "three_days", "one_week", "one_month"];
        let above_below = |rule: &str| -> String {
            let current = bot.text(&format!("{}_value_condition", k(rule))).unwrap_or("");
            // Both rules take their "above"/"below" option labels from the indicator's keys, as BotHelper does.
            let options: Vec<(String, String)> = ["above", "below"].iter().map(|name| (words(format!("bot.settings.extra_indicator_limit.value_condition.{name}")), name.to_string())).collect();
            let namespace = if rule == "indicator_limit" { "extra_indicator_limit" } else { "extra_moving_average_limit" };
            self.pill(&words(format!("bot.settings.{namespace}.value_condition.{current}")), &self.select(&format!("{}_value_condition", k(rule)), &options, current))
        };
        let timeframe = |rule: &str, namespace: &str| -> String {
            let current = bot.text(&format!("{}_in_timeframe", k(rule))).unwrap_or("");
            let options: Vec<(String, String)> = TIMEFRAMES.iter().map(|name| (words(format!("bot.settings.{namespace}.timeframe.{name}")), name.to_string())).collect();
            format!("<div class=\"sinput sinput--select {}\">              {}\n              {}\n</div>", if self.locked() { "sinput--disabled" } else { "" },
                    escape(&words(format!("bot.settings.{namespace}.timeframe.{current}"))), self.select(&format!("{}_in_timeframe", k(rule)), &options, current))
        };
        let ma_type = bot.text(&k("moving_average_limit_in_ma_type")).unwrap_or("");
        let ma_pill = format!("<div class=\"sinput sinput--select {}\">              {}\n              {}\n</div>", if self.locked() { "sinput--disabled" } else { "" }, escape(&ma_type.to_uppercase()),
                              self.select(&k("moving_average_limit_in_ma_type"), &[("SMA".to_string(), "sma".to_string()), ("EMA".to_string(), "ema".to_string())], ma_type));
        let period = bot.setting(&k("moving_average_limit_in_period")).map(|value| value.as_i64().map_or_else(|| value.to_string(), |n| n.to_string()));
        let watched = self.watched("moving_average_limit");
        // The sentence names the watched pair's base only when there is a choice of pairs.
        let base = if pairs.len() > 1 { bot.tickers.iter().find(|ticker| ticker.id.to_string() == watched).and_then(|ticker| ticker.base_symbol.clone()).unwrap_or_default() } else { String::new() };
        let active = bot.on(&k("moving_average_limited"));
        let sentence = self.t("bot.settings.extra_moving_average_limit.sentence_html", &[
            ("timing_condition_html", Arg::Html(&self.mode_pill("moving_average_limit"))), ("base", Arg::Text(&base)), ("value_condition_html", Arg::Html(&above_below("moving_average_limit"))),
            ("ma_html", Arg::Html(&ma_pill)), ("ma_period_html", Arg::Html(&boxed(self.number(&k("moving_average_limit_in_period"), period.as_deref(), "1", "", self.locked())))),
            ("ticker_html", Arg::Html(&self.subject("moving_average_limit", pairs))), ("timeframe_html", Arg::Html(&timeframe("moving_average_limit", "extra_moving_average_limit"))),
            ("count", Arg::Count(pairs.len() as i64)),
        ]);
        let info = if active && period.is_some() { self.info_loader("moving_average_limit") } else { String::new() };
        out.push_str(&format!("  \n{}\n", self.rule(active, &k("moving_average_limited"), active, self.locked(), &format!("          {sentence}\n          {info}\n"))));

        // Indicator limit. There is one indicator, so it is named, not chosen.
        let pairs = subjects("indicator_limit");
        let active = bot.on(&k("indicator_limited"));
        let sentence = self.t("bot.settings.extra_indicator_limit.sentence_html", &[
            ("timing_condition_html", Arg::Html(&self.mode_pill("indicator_limit"))), ("value_condition_html", Arg::Html(&above_below("indicator_limit"))),
            ("value_html", Arg::Html(&boxed(self.number(&k("indicator_limit"), self.stored(&k("indicator_limit")).as_deref(), "any", "", self.locked())))),
            ("ticker_html", Arg::Html(&self.subject("indicator_limit", pairs))), ("indicator_html", Arg::Html("RSI")),
            ("timeframe_html", Arg::Html(&timeframe("indicator_limit", "extra_indicator_limit"))), ("count", Arg::Count(pairs.len() as i64)),
        ]);
        let info = if active && bot.setting(&k("indicator_limit")).is_some() { self.info_loader("indicator_limit") } else { String::new() };
        out.push_str(&format!("  \n{}\n", self.rule(active, &k("indicator_limited"), active, self.locked(), &format!("          {sentence}\n          {info}\n"))));
        out
    }
}

/// D-INFO-SIDE: the element a rule's status line on `side` replaces, None when the page has none for it. The active side's
/// is 2.x's `settings-<rule>-info`; a signal bot's sell group (both sides on one page) is `settings-sell-<rule>-info`.
pub fn info_target(bot: &super::Bot, rule: &str, side: &str) -> Option<String> {
    let rule = rule.replace('_', "-");
    if side == crate::engine::conditions::side_of(bot.selling()) { return Some(format!("settings-{rule}-info")); }
    (bot.kind == super::Kind::Signal && side == crate::engine::conditions::SELLING).then(|| format!("settings-sell-{rule}-info"))
}

/// bots/settings/_price_limit_info with an info (`target`: info_target): "Current BTC price is … EUR", green when met.
pub fn price_limit_info(locale: &str, info: &Value, target: &str) -> String {
    let text = i18n::text(locale, "bot.settings.extra_price_limit.info", &[("current_price", Arg::Text(info["price"].as_str().unwrap_or(""))),
        ("base", Arg::Text(info["base"].as_str().unwrap_or(""))), ("quote", Arg::Text(info["quote"].as_str().unwrap_or("")))]);
    format!("<small id=\"{target}\" class=\"small-info\">\n      <div class=\"{}\">\n        {}\n      </div>\n  </small>",
            if info["condition_met"] == Value::Bool(true) { "text-success" } else { "" }, escape(&text))
}

/// The stored, read-only status of a trigger, rendered with the requested side's settings.
pub fn condition_info(locale: &str, bot: &Bot, rule: &str, selling: bool, info: &Value, target: &str) -> String {
    if rule == "price_limit" { return price_limit_info(locale, info, target); }
    let prefix = format!("{}{rule}", if selling { "sell_" } else { "" });
    let setting = |suffix: &str| bot.setting(&format!("{prefix}{suffix}")).map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string)).unwrap_or_default();
    let namespace = format!("bot.settings.extra_{rule}");
    let value = info["value"].as_str().unwrap_or("");
    let text = if rule == "price_drop_limit" {
        let window = setting("_time_window_condition");
        let window = i18n::text(locale, &format!("{namespace}.{}.{window}", if selling { "sell_time_window_condition" } else { "time_window_condition" }), &[]);
        i18n::text(locale, &format!("{namespace}.info"), &[("base", Arg::Text(info["base"].as_str().unwrap_or(""))),
            ("quote", Arg::Text(info["quote"].as_str().unwrap_or(""))), ("condition_high", Arg::Text(info["reference"].as_str().unwrap_or(""))), ("time_window_condition", Arg::Text(&window))])
    } else {
        let timeframe = i18n::text(locale, &format!("{namespace}.timeframe.{}", setting("_in_timeframe")), &[]);
        let selected = setting("_in_ticker_id");
        let ticker = bot.tickers.iter().find(|t| t.id.to_string() == selected).or_else(|| bot.tickers.first());
        let label = if bot.tickers.len() > 1 { ticker.map(|t| format!("{}{}", t.base_symbol.as_deref().unwrap_or(""), t.quote_symbol.as_deref().unwrap_or(""))).unwrap_or_default() } else { String::new() };
        let ma = setting("_in_ma_type").to_uppercase();
        let period = setting("_in_period");
        let indicator = setting("_in_indicator").to_uppercase();
        i18n::text(locale, &format!("{namespace}.info"), &[("ma_type", Arg::Text(&ma)), ("ma_period", Arg::Text(&period)), ("indicator", Arg::Text(&indicator)),
            ("timeframe", Arg::Text(&timeframe)), ("ticker", Arg::Text(&label)), ("value", Arg::Text(value)), ("quote", Arg::Text(bot.quote_symbol().unwrap_or("")))])
    };
    format!("<small id=\"{target}\" class=\"small-info\">\n      <div class=\"{}\">\n        {}\n      </div>\n  </small>",
        if info["condition_met"] == Value::Bool(true) { "text-success" } else { "" }, escape(&text))
}

/// The subject of a condition that has no choice of one, as markup: the label of the only option,
/// escaped, and `None` when there are several. The sentence takes its subject as markup (it is a
/// select when there is a choice), and a label is an asset's symbol out of the database, escaped here
/// as 2.x escapes it (`h(...)`, bots/settings/_price_limit.html.erb and its three siblings). No
/// sentence prints it today, because the form of the sentence for one member names no subject in
/// any locale, but one edited translation would.
pub fn lone_subject(options: &[(String, String)]) -> Option<String> {
    (options.len() <= 1).then(|| options.first().map(|(label, _)| escape(label)).unwrap_or_default())
}

struct Pill {
    symbol: String,
    class: &'static str,
    color: String,
    asset_id: i64,
}

fn pill(asset: &Asset) -> Result<Pill, WebError> {
    Ok(Pill {
        symbol: asset.symbol().to_string(), class: colors::ticker_class(asset.category.as_deref(), asset.color.as_deref()),
        color: colors::pill_color(asset.color.as_deref()).ok_or_else(|| WebError::Config(format!("asset {}: its colour is not a colour", asset.id)))?, asset_id: asset.id,
    })
}

struct Slider {
    pill: Pill,
    /// The asset's logo, as the wizard's selection draws it beside the pill.
    logo: String,
    /// The weight as a percentage rounded to one decimal, printed as the Float it is ("60.0").
    percent: String,
}

#[derive(Template)]
#[template(path = "bots/settings/_main_basket.html")]
struct BasketMain<'a> {
    /// Its exchange sells (Bot::buys_only): the direction control is drawn.
    sells: bool,
    v: &'a Ctx,
    csrf: &'a str,
    path: &'a str,
    locked: bool,
    composition_locked: bool,
    weights_locked: bool,
    quote: &'a str,
    quote_asset_id: Option<i64>,
    amount_field: String,
    interval_words: String,
    interval_select: String,
    /// A one-asset basket reads like the pair bot it replaces: the asset in the sentence, no weights.
    lone: Option<Pill>,
    reverse_confirm: Option<String>,
    /// 0 buying, 1 selling N base, 2 selling for N quote.
    sell: u8,
    sliders: Vec<Slider>,
    several: bool,
    balanced: bool,
    total: String,
    /// D-ADD-ASSETS: "Add assets +", the one sheet adding an asset or an index.
    add_path: Option<String>,
    /// PLAN index-as-ingredient slice 5, a grouped basket only: a row per index, its composition.
    groups: Vec<GroupSlider>,
    composition: String,
}

pub(super) struct Coin {
    color: String,
    market_cap: String,
    pub(super) asset_id: i64,
    symbol: String,
    pub(super) visible: bool,
    /// The asset's logo, drawn beside its pill as a basket's asset row draws it.
    logo: String,
}

#[derive(Template)]
#[template(path = "bots/settings/_main_index.html")]
struct IndexMain<'a> {
    /// As BasketMain's.
    sells: bool,
    v: &'a Ctx,
    csrf: &'a str,
    path: &'a str,
    locked: bool,
    /// D-INDEX-RETIRED-KEPT: the allocation is frozen; the sliders are drawn disabled.
    frozen: bool,
    quote: &'a str,
    quote_asset_id: Option<i64>,
    amount_field: String,
    interval_words: String,
    interval_select: String,
    index_name: String,
    /// The posted root of the index's fields: `bots_dca_index`, or a lone grouped basket's `bots_dca_multi_asset` (its stored
    /// class); the sheet of a group, `bots_dca_multi_asset[index_groups][<id>]` (`_index_sliders`).
    field: String,
    field_id: String,
    /// A grouped basket's sliders carry their labels and the preview a keyboard toggle (PLAN index-as-ingredient slice 5).
    labelled: bool,
    /// A lone grouped basket: "Add assets +" and its composition, under the sliders.
    lone_extras: String,
    /// A lone grouped basket: the basket's direction control, and its sell sentence while it sells for quote (`sell` 2).
    grouped: bool,
    sell: u8,
    reverse_confirm: Option<String>,
    /// A17-4 r18: " (Retired)" after the name, red, while the provider has retired the index (engine::index::retired).
    retired: Option<String>,
    num_coins: i64,
    max_coins: i64,
    num_coins_progress: i64,
    flattening: String,
    flattening_progress: i64,
    coins: Vec<Coin>,
    fewer_note: String,
}

/// `[t("bot.hour"), "hour"], …`: BotHelper#bot_intervals_select_options.
fn intervals(locale: &str) -> Vec<(String, String)> {
    ["hour", "day", "week", "month"].iter().map(|name| (i18n::text(locale, &format!("bot.{name}"), &[]), name.to_string())).collect()
}

/// Bots::DcaIndex#current_index_preview: the index's members that trade here in the bot's quote, in index order, each with
/// the market cap it is weighted by, read as the engine's composition reads it (engine::index): the row `ranked_row`
/// selects when there is one, weighed on a `coingecko` ranking by its own caps only (zero kept), else the asset's own cap
/// and then the weight the index carries for it (data-api, and a row no provider ranked yet, as before). A retired index
/// shows the membership this engine composed from it (D-INDEX-RETIRED-KEPT), or nothing without that provenance.
pub(super) fn index_preview(c: &Connection, bot: &Bot) -> Result<Vec<Coin>, WebError> {
    let Some(index) = bot.index.as_ref() else { return Ok(vec![]) };
    if bot.setting("quote_asset_id").is_none() { return Ok(vec![]); }
    match frozen(c, bot)? {
        Some(true) => return Ok(retired_preview(bot)?.0),
        Some(false) => return Ok(vec![]),
        None => {}
    }
    // bot.index is the row ranked_row selects (web::bot::index_row), with the provider that ranked it.
    let own_caps = index.ranked_by.as_deref() == Some("coingecko");
    let (top_coins, weights) = (&index.top_coins, &index.weights);
    let limit = 1000;
    let mut coins = vec![];
    let num_coins = shown_coins(bot);
    // Looked up once: a member is asked for among every listing of the venue.
    let listed: std::collections::HashSet<i64> = bot.tickers.iter().map(|ticker| ticker.base_asset_id).collect();
    for external_id in top_coins.iter().take(limit) {
        if coins.len() as i64 >= bot.max_coins() { break; }
        let Some(asset) = Asset::find_by_external_id(c, external_id)? else { continue };
        if crate::engine::index::stablecoin(asset.category.as_deref(), external_id) { continue; }
        let cap = if own_caps {
            // The ranking's own cap, 2.x's to_f (missing or null: 0.0), never the asset's, never skipped for zero.
            let cap = crate::engine::index::to_f(weights.get(external_id));
            if !cap.is_finite() || cap < 0.0 { return Ok(vec![]); } // the composition refuses it too
            cap
        } else {
            // MarketData.get_top_coins: a real market cap when there is one, else the index's weight; a member with neither is skipped.
            let own = asset.market_cap.map_or(0.0, |cap| cap as f64);
            let cap = if own > 0.0 { own } else { weights.get(external_id).and_then(Value::as_f64).unwrap_or(0.0) };
            if cap <= 0.0 { continue; }
            cap
        };
        if !listed.contains(&asset.id) { continue; }
        // A grouped bot holds a ranking's repeated member once (D-INDEX-DISTINCT-SEATS); an index bot's preview stays 2.x's.
        if bot.grouped() && coins.iter().any(|coin: &Coin| coin.asset_id == asset.id) { continue; }
        coins.push(Coin {
            color: colors::pill_color(asset.color.as_deref()).ok_or_else(|| WebError::Config(format!("asset {}: its colour is not a colour", asset.id)))?,
            market_cap: format::float_to_s(cap), asset_id: asset.id, symbol: asset.symbol().to_string(), visible: (coins.len() as i64) < num_coins, logo: String::new(),
        });
    }
    Ok(coins)
}

/// D-INDEX-RETIRED-KEPT: Some(true) for a retired index whose membership this engine composed (its allocation is frozen),
/// Some(false) for a retired one without that provenance (nothing composes), None while the index is not retired.
fn frozen(c: &Connection, bot: &Bot) -> Result<Option<bool>, WebError> {
    let followed = crate::web::wizard::index::followed(Some(&bot.settings));
    if !crate::engine::index::retired(c, &followed).map_err(|e| super::data(format!("{e:?}")))? { return Ok(None); }
    // A grouped basket's provenance is its group rows (engine::index::composed_here), an index bot's its marker.
    if bot.grouped() {
        return Ok(Some(c.query_row("SELECT EXISTS (SELECT 1 FROM rust_bot_group_members WHERE bot_id = ?1 AND index_external_id = ?2 AND composed = 1)",
                                   rusqlite::params![bot.id, followed], |r| r.get(0))?));
    }
    Ok(Some(bot.transient.get(crate::engine::index::COMPOSED_KEY).and_then(Value::as_str) == Some(followed.as_str())))
}

/// D-INDEX-RETIRED-KEPT: the stored in-index membership, largest first, and the flattening its disabled slider is drawn at.
/// The page's blend (index_allocation_controller.js, on connect, from the slider values: `cap/Σcap × (1 − f) + f/n` over
/// the n shown, n = the membership as the disabled count slider shows it) turns each "cap" back into its stored target:
/// `(target − f/n) / (1 − f)` at the stored flattening f. Where that cannot reproduce the targets (f = 1, or a target under
/// f/n: the flattening changed after the composition), the slider is drawn at 0 and the caps are the targets themselves.
fn retired_preview(bot: &Bot) -> Result<(Vec<Coin>, f64), WebError> {
    let mut members: Vec<(&super::Membership, f64)> = bot.memberships.iter().filter(|m| m.in_index)
        .map(|m| (m, m.target_allocation.as_ref().and_then(|t| t.to_persisted().ok()).and_then(|t| t.parse::<f64>().ok()).unwrap_or(0.0))).collect();
    members.sort_by(|a, b| b.1.total_cmp(&a.1));
    let stored = bot.number("allocation_flattening").map_or(0.0, |n| n.to_f()).clamp(0.0, 1.0);
    let n = members.len() as f64;
    let feasible = stored < 1.0 && members.iter().all(|(_, t)| *t >= stored / n - 1e-9);
    let f = if feasible { stored } else { 0.0 };
    let coins = members.into_iter().map(|(m, target)| Ok(Coin {
        color: colors::pill_color(m.asset.color.as_deref()).ok_or_else(|| WebError::Config(format!("asset {}: its colour is not a colour", m.asset.id)))?,
        market_cap: format::float_to_s(((target - f / n) / (1.0 - f)).max(0.0)),
        asset_id: m.asset.id, symbol: m.asset.symbol().to_string(), visible: true, logo: String::new(),
    })).collect::<Result<Vec<_>, WebError>>()?;
    Ok((coins, f))
}

/// The count the index form's slider is drawn at: the stored one, held within what the index offers.
fn shown_coins(bot: &Bot) -> i64 {
    bot.effective_num_coins().unwrap_or(10).max(MIN_COINS)
}

/// The sentence's parts `column` computed for the bot: the index form shows them as the basket form does.
struct Sentence<'a> { quote: &'a str, quote_asset_id: Option<i64>, amount_field: String, interval_words: String, interval_select: String,
                      /// 0 buying, 2 selling for N quote (a lone group is never one asset).
                      sell: u8, grouped: bool, reverse_confirm: Option<String> }

/// The sliders and preview `_index_sliders` draws for an index view (`Bot::index_view`, `Bot::group_view`).
pub(super) struct Sliders { frozen: bool, pub(super) num_coins: i64, pub(super) max_coins: i64, num_coins_progress: i64, flattening: String, flattening_progress: i64, coins: Vec<Coin>, fewer_note: String }

pub(super) fn sliders(c: &Connection, locale: &str, view: &Bot) -> Result<Sliders, WebError> {
    // A frozen allocation (D-INDEX-RETIRED-KEPT) is drawn with both sliders disabled at the values its preview is
    // computed at: every held member shown, the flattening retired_preview chose.
    let frozen = frozen(c, view)? == Some(true);
    let (coins, frozen_flattening) = if frozen { let (coins, f) = retired_preview(view)?; (coins, Some(f)) } else { (index_preview(c, view)?, None) };
    let max_coins = if frozen { (coins.len() as i64).max(MIN_COINS) } else if coins.is_empty() { view.max_coins() } else { view.max_coins().min(coins.len() as i64) };
    let num_coins = if frozen { coins.len() as i64 } else { shown_coins(view).min(max_coins) };
    let flattening = match frozen_flattening { Some(f) => Num::Float(f), None => view.number("allocation_flattening").unwrap_or(Num::Int(0)) };
    let logos = crate::web::wizard::chips(c, &coins.iter().map(|coin| coin.asset_id).collect::<Vec<_>>())?;
    let fewer_note = i18n::text(locale, "bot.dca_index.fewer_coins_available", &[
        ("available", Arg::Text(&coins.len().to_string())), ("requested", Arg::Text(&num_coins.to_string())), ("exchange_name", Arg::Text(&view.exchange.name)),
    ]);
    Ok(Sliders {
        frozen, num_coins, max_coins,
        num_coins_progress: if max_coins > MIN_COINS { ((num_coins - MIN_COINS) as f64 / (max_coins - MIN_COINS) as f64 * 100.0).round() as i64 } else { 100 },
        flattening_progress: (flattening.to_f() * 100.0).round() as i64, flattening: flattening.to_s(),
        coins: coins.into_iter().enumerate().map(|(position, coin)| {
            let logo = logos.iter().find(|chip| chip.id == coin.asset_id).map(|chip| chip.logo.clone()).unwrap_or_default();
            Coin { visible: (position as i64) < num_coins, logo, ..coin }
        }).collect(), fewer_note,
    })
}

/// `_main_index`: an index bot's form, or a lone grouped basket's (`view`: `Bot::index_view`) under the basket's root.
fn index_main(c: &Connection, forms: &Forms, view: &Bot, sentence: Sentence, lone_extras: String) -> Result<String, WebError> {
    let Sliders { frozen, num_coins, max_coins, num_coins_progress, flattening, flattening_progress, coins, fewer_note } = sliders(c, forms.ctx.locale, view)?;
    Ok(IndexMain {
        sells: !view.buys_only(),
        v: forms.ctx, csrf: forms.csrf, path: &forms.path, locked: view.working(), frozen, quote: sentence.quote, quote_asset_id: sentence.quote_asset_id, amount_field: sentence.amount_field, interval_words: sentence.interval_words, interval_select: sentence.interval_select,
        field: view.param_key().to_string(), field_id: view.param_key().to_string(), labelled: sentence.grouped, lone_extras,
        sell: sentence.sell, grouped: sentence.grouped, reverse_confirm: sentence.reverse_confirm,
        index_name: view.display_index_name().unwrap_or_else(|| i18n::text(forms.ctx.locale, "bot.dca_index.setup.pick_index.top_coins", &[])),
        retired: crate::engine::index::retired(c, &crate::web::wizard::index::followed(Some(&view.settings))).map_err(|e| super::data(format!("{e:?}")))?
            .then(|| i18n::text(forms.ctx.locale, "bot.dca_index.retired", &[])),
        num_coins, max_coins, num_coins_progress, flattening_progress, flattening, coins, fewer_note,
    }.render()?)
}

/// One chip of a group's stack: a composed member, or a preview member before the first composition.
struct Chip { class: String, color: String, symbol: String, asset_id: i64 }

/// A group's row on a grouped basket's form (PLAN index-as-ingredient §6.1): its stack (linking to its sheet), name and weight.
struct GroupSlider { external_id: String, stack_id: String, url: String, label: String, name: String, percent: String, chips: Vec<Chip>,
                     /// The shown share unrounded, for the total (Normalize is offered on the stored sum, not the drawn one).
                     share: f64 }

/// D-ADD-ASSETS: "Add assets +", opening the sheet that adds an asset or an index.
fn add_link(ctx: &Ctx, id: i64) -> String {
    format!("    <a class=\"sbutton sbutton--link asset-allocation__add\" data-turbo-frame=\"modal\" href=\"{}\">{} +</a>\n",
            escape(&ctx.path(&format!("/bots/{id}/ingredients/new"))), escape(&i18n::text(ctx.locale, "bot.dca_multi_asset.add_assets", &[])))
}

/// The slider text of a share (0..1), as an asset row draws it ("60.0").
fn percent_of(share: f64) -> String { format::float_to_s(format::float_round(share * 100.0, 1)) }

fn group_sliders(c: &Connection, ctx: &Ctx, bot: &Bot) -> Result<Vec<GroupSlider>, WebError> {
    let mut out = vec![];
    for external_id in bot.group_ids() {
        let Some(view) = bot.group_view(c, &external_id)? else { continue };
        let name = view.display_index_name().unwrap_or_else(|| i18n::text(ctx.locale, "bot.dca_index.setup.pick_index.top_coins", &[]));
        // The composed members, and a carried-over seat (composed 0) only where the preview selects it too, so the stack never
        // shows a holding the index does not select; with none, the members the preview would choose.
        let preview: Vec<Coin> = index_preview(c, &view)?.into_iter().filter(|coin| coin.visible).collect();
        let rows: Vec<super::GroupRow> = super::group_rows(c, bot.id, &external_id)?.into_iter()
            .filter(|row| row.composed || preview.iter().any(|coin| coin.asset_id == row.asset.id)).collect();
        let chips: Vec<Chip> = if rows.is_empty() {
            preview.into_iter().map(|coin| Chip { class: "ticker".into(), color: coin.color, symbol: coin.symbol, asset_id: coin.asset_id }).collect()
        } else {
            rows.iter().map(|row| Ok(Chip { class: colors::ticker_class(row.asset.category.as_deref(), row.asset.color.as_deref()).to_string(),
                color: colors::pill_color(row.asset.color.as_deref()).ok_or_else(|| WebError::Config(format!("asset {}: its colour is not a colour", row.asset.id)))?,
                symbol: row.asset.symbol().to_string(), asset_id: row.asset.id })).collect::<Result<_, WebError>>()?
        };
        let stored = view.settings.get("index_groups").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object)
            .find(|g| crate::engine::composition::external_id(Some(g)) == external_id).map_or(0.0, |g| crate::engine::composition::Group::from_settings(Some(g)).weight);
        out.push(GroupSlider {
            stack_id: format!("index_group_{external_id}_stack"), url: ctx.path(&format!("/bots/{}/index_groups/{external_id}/edit", bot.id)),
            label: i18n::text(ctx.locale, "bot.dca_multi_asset.index_settings", &[("index", Arg::Text(&name))]),
            share: bot.shown_share(None, Some(&external_id), stored), percent: percent_of(bot.shown_share(None, Some(&external_id), stored)), name, external_id, chips,
        });
    }
    Ok(out)
}

#[derive(Template)]
#[template(path = "bots/settings/_composition.html")]
struct CompositionView<'a> { v: &'a Ctx, data: String, empty: bool, caption: Option<String> }

/// PLAN index-as-ingredient §6.1: what a grouped basket trades, every current member by its target (the pie); a caption
/// while there is none yet. A pending composition shows the last one, uncaptioned.
pub(super) fn composition(c: &Connection, ctx: &Ctx, bot: &Bot) -> Result<String, WebError> {
    let targets = super::current_targets(c, bot.id)?;
    let mut data = vec![];
    for (asset, target) in &targets {
        let color = colors::pill_color(asset.color.as_deref()).ok_or_else(|| WebError::Config(format!("asset {}: its colour is not a colour", asset.id)))?;
        data.push(serde_json::json!({ "label": asset.symbol(), "name": asset.name, "value": target, "color": color, "symbol": asset.symbol(), "assetId": asset.id }));
    }
    let caption = targets.is_empty().then_some("bot.dca_multi_asset.composition_empty");
    Ok(CompositionView { v: ctx, data: serde_json::to_string(&data).map_err(|e| WebError::Config(e.to_string()))?, empty: targets.is_empty(),
                         caption: caption.map(|key| i18n::text(ctx.locale, key, &[])) }.render()?)
}

/// `div#settings`: the whole column of one bot.
pub fn column(c: &Connection, forms: &Forms) -> Result<String, WebError> {
    let (bot, ctx) = (forms.bot, forms.ctx);
    let rejected_quote = bot.setting("quote_asset_id").map(rejected_value).unwrap_or_default();
    let quote = bot.quote_symbol().unwrap_or(&rejected_quote);
    let quote_asset_id = bot.setting("quote_asset_id").and_then(Value::as_i64);
    let amount = forms.rejected("quote_amount").or_else(|| bot.number("quote_amount").as_ref().and_then(input_value)).unwrap_or_else(|| "100".to_string());
    let mut amount_field = if forms.hide_inputs() { forms.amount("quote_amount", Some(&amount), "") } else {
        format!("<input value=\"{}\" class=\"numeric-input\" step=\"any\" size=\"2\" {AUTOWIDTH}{} type=\"number\" name=\"{key}[quote_amount]\" id=\"{key}_quote_amount\" />", escape(&amount), disabled(bot.working()), key = bot.param_key())
    };
    if let Some(error) = forms.field_error("quote_amount") {
        amount_field = amount_field.replace("class=\"numeric-input\"", "class=\"numeric-input is-invalid\"").replace(" disabled=\"disabled\"", " disabled");
        amount_field.push_str(&error_line(&error));
    }
    // While selling, the sentence is the sell one: its amount and its own interval (Bot::Reversible).
    let sell = if bot.sells_base_amount() { 1 } else if bot.sells_quote_amount() { 2 } else { 0 };
    if sell > 0 {
        let name = if sell == 1 { "sell_amount" } else { "sell_quote_amount" };
        // A rejected submission shows what was posted, marked invalid with its error under it, as the buy amount does.
        let value = forms.rejected(name).or_else(|| bot.number(name).and_then(|n| n.to_d()).and_then(|d| input_value(&Num::Dec(d))));
        amount_field = if forms.hide_inputs() { forms.amount(name, value.as_deref(), "") } else {
            format!("<input {}class=\"numeric-input\" step=\"any\" size=\"2\" placeholder=\"0\" {AUTOWIDTH}{} type=\"number\" name=\"{key}[{name}]\" id=\"{key}_{name}\" />",
                    value.as_ref().map(|value| format!("value=\"{}\" ", escape(value))).unwrap_or_default(), if value.is_none() { " autofocus=\"autofocus\"" } else { "" }, key = bot.param_key())
        };
        if !forms.hide_inputs() {
            if let Some(error) = forms.field_error(name) {
                amount_field = amount_field.replace("class=\"numeric-input\"", "class=\"numeric-input is-invalid\"");
                amount_field.push_str(&error_line(&error));
            }
        }
    }
    let interval_key = if sell > 0 { "sell_interval" } else { "interval" };
    let interval_value = if sell > 0 { bot.sell_interval().unwrap_or("").to_string() } else { bot.setting("interval").map(rejected_value).unwrap_or_default() };
    let interval = interval_value.as_str();
    let mut options = intervals(ctx.locale);
    let interval_words = if options.iter().any(|(_, value)| value == interval) {
        i18n::text(ctx.locale, &format!("bot.{interval}"), &[])
    } else {
        options.push((interval_value.clone(), interval_value.clone()));
        interval_value.clone()
    };
    let interval_select = forms.select(interval_key, &options, interval);
    let mut out = String::from("<div id=\"settings\" class=\"column gap-1\">\n  ");
    match bot.kind {
        Kind::Signal => return Err(WebError::Config("a signal bot's settings are signal::column's".into())),
        Kind::Basket => {
            // PLAN index-as-ingredient slice 4a: a lone grouped basket is drawn as the index it follows, with the basket's
            // direction control and sell sentence (the class runs a basket's rules).
            if let Some(view) = bot.index_view() {
                let reverse_confirm = bot.has_regular_waiting_orders.then(|| i18n::text(ctx.locale, "bot.reverse_confirm", &[]));
                // PLAN index-as-ingredient slice 5: "+ Add asset", "+ Add index" and what it trades, beside the preview.
                let composition_locked = bot.working() || bot.rebalance_pending();
                let mut extras = String::new();
                if !composition_locked {
                    extras.push_str(&add_link(ctx, bot.id));
                }
                extras.push_str(&composition(c, ctx, bot)?);
                out.push_str(&index_main(c, forms, &view, Sentence { quote, quote_asset_id, amount_field, interval_words, interval_select, sell, grouped: true, reverse_confirm }, extras)?);
                out.push('\n');
            } else {
                // PLAN index-as-ingredient slice 5: a grouped basket draws every ingredient (assets, then a row per index),
                // never the one-asset sentence; an ungrouped one is drawn exactly as before.
                let grouped = bot.grouped();
                let lone = if !grouped && bot.base_assets.len() == 1 { bot.base_assets.first().map(pill).transpose()? } else { None };
                let stored = bot.allocations();
                let weight_of = |asset: &Asset| if grouped { bot.shown_share(Some(asset.id), None, stored.iter().find(|(id, _)| *id == asset.id).map_or(0.0, |(_, w)| *w)) }
                                                 else { bot.displayed_allocation_for(asset.id) };
                let sliders = if lone.is_some() { vec![] } else {
                    let logos = crate::web::wizard::chips(c, &bot.base_assets.iter().map(|asset| asset.id).collect::<Vec<_>>())?;
                    bot.base_assets.iter().map(|asset| {
                        let logo = logos.iter().find(|chip| chip.id == asset.id).map(|chip| chip.logo.clone()).unwrap_or_default();
                        Ok(Slider { pill: pill(asset)?, logo, percent: format::float_to_s(format::float_round(weight_of(asset) * 100.0, 1)) })
                    }).collect::<Result<Vec<_>, WebError>>()?
                };
                let groups = if grouped { group_sliders(c, ctx, bot)? } else { vec![] };
                let shown_total = if grouped {
                    let groups = groups.iter().map(|g| g.share);
                    super::float_sum(bot.base_assets.iter().map(weight_of).chain(groups))
                } else { bot.displayed_allocations_total() };
                let total = format::number_with_precision(&Num::Float(shown_total * 100.0), 1, false).unwrap_or_default();
                let composition_locked = bot.working() || bot.rebalance_pending();
                let ingredients = if grouped { bot.ingredient_count() } else { bot.base_assets.len() };
                out.push_str(&BasketMain {
                    sells: !bot.buys_only(),
                    v: ctx, csrf: forms.csrf, path: &forms.path, locked: bot.working(), composition_locked,
                    weights_locked: composition_locked || bot.market_cap_weighted(), quote, quote_asset_id, amount_field, interval_words, interval_select, lone,
                    reverse_confirm: bot.has_regular_waiting_orders.then(|| i18n::text(ctx.locale, "bot.reverse_confirm", &[])), sell,
                    several: ingredients > 1, sliders, balanced: bot.allocations_balanced(), total,
                    add_path: (!composition_locked && ingredients < super::MAX_ASSETS).then(|| ctx.path(&format!("/bots/{}/ingredients/new", bot.id))),
                    composition: if grouped { composition(c, ctx, bot)? } else { String::new() }, groups,
                }.render()?);
                out.push('\n');
                // The market-cap rule is offered only where every member has a market cap to be weighted by.
                // A grouped basket: two ingredients or more, every named asset capped (an index weighs by its members' caps).
                let capped = |asset: &Asset| asset.market_cap.is_some_and(|cap| cap >= 1);
                let offered = if grouped { ingredients >= 2 && bot.base_assets.iter().all(capped) } else { !bot.base_assets.is_empty() && bot.base_assets.iter().all(capped) };
                if !bot.one_asset() && (bot.text("weighting") == Some("market_cap") || offered) {
                    out.push_str(&market_cap_rule(forms));
                }
            }
            // Smart Intervals splits a buy, or a sale of N base; a sale for N quote has no split.
            if !bot.sells_quote_amount() { out.push_str(&format!("    {}\n", forms.smart_intervals())); }
            if !bot.buys_only() { out.push_str(&format!("  {}\n", forms.limit_orders())); }
            out.push_str(&format!("  {}\n", forms.starting_time()?));
            // BotHelper#base_select_options and #ticker_select_options.
            let mut members: Vec<(String, String)> = bot.composition_tickers().iter().map(|ticker| (ticker.base_symbol.clone().unwrap_or_default(), ticker.id.to_string())).collect();
            members.sort_by(|a, b| a.0.cmp(&b.0));
            let mut pairs: Vec<(String, String)> = bot.tickers.iter().map(|ticker| (format!("{}{}", ticker.base_symbol.as_deref().unwrap_or(""), ticker.quote_symbol.as_deref().unwrap_or("")), ticker.id.to_string())).collect();
            pairs.sort_by(|a, b| a.0.cmp(&b.0));
            out.push_str(&if bot.grouped() { grouped_conditions(c, forms, &members)? } else { forms.conditions(&members, &pairs) });
            // While selling the cap counts base, which only a one-asset basket has a single one of.
            if !bot.selling() || bot.one_asset() { out.push_str(&format!("    {}\n", forms.amount_limit(c)?)); }
            if !bot.one_asset() && !bot.selling() && !bot.buys_only() { out.push_str(&format!("    {}\n", forms.rebalance())); }
        }
        Kind::Index => {
            out.push_str(&index_main(c, forms, bot, Sentence { quote, quote_asset_id, amount_field, interval_words, interval_select, sell: 0, grouped: false, reverse_confirm: None }, String::new())?);
            out.push_str(&format!("\n  {}\n", forms.smart_intervals()));
            if !bot.buys_only() { out.push_str(&format!("  {}\n", forms.limit_orders())); }
            out.push_str(&format!("  {}\n", forms.starting_time()?));
            out.push_str(&index_rules(c, forms)?);
            if !bot.buys_only() { out.push_str(&format!("  {}\n", forms.rebalance())); }
        }
    }
    out.push_str("</div>");
    Ok(out)
}

/// D-COND-FORMS-INDEX: the rule forms of a basket that an index bot runs (conditions::support): its buy-side rules,
/// each over the members and its own stored subject (a former member, so named), preselecting the default subject while
/// none is stored (D-IDX-SUBJECT-DEFAULT); and its spending cap.
fn index_rules(c: &Connection, forms: &Forms) -> Result<String, WebError> {
    let mut bot = forms.bot.clone();
    let mut members: Vec<(String, String)> = super::draft::subject_tickers(c, &bot)?.iter()
        .map(|ticker| (ticker.base_symbol.clone().unwrap_or_default(), ticker.id.to_string())).collect();
    members.sort_by(|a, b| a.0.cmp(&b.0));
    let mut subjects = std::collections::HashMap::new();
    for (_, prefix) in crate::engine::conditions::TRIGGERS {
        let mut options = members.clone();
        let key = format!("{prefix}_in_ticker_id");
        let stored = bot.setting(&key).and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())));
        match stored {
            Some(id) if !members.iter().any(|(_, value)| *value == id.to_string()) => {
                if let Some(ticker) = Ticker::all(c, "t.id = ?1", &[&id])?.into_iter().next() {
                    let symbol = ticker.base_symbol.clone().unwrap_or_default();
                    options.push((i18n::text(forms.ctx.locale, "engine.condition_subject_departed", &[("symbol", Arg::Text(&symbol))]), id.to_string()));
                }
            }
            Some(_) => {}
            None => if let Some(id) = super::draft::default_subject(c, &bot)? { bot.reads.insert(key, serde_json::json!(id)); },
        }
        if matches!(prefix, "moving_average_limit" | "indicator_limit") {
            for (label, id) in &mut options {
                if let Some(ticker) = bot.tickers.iter().find(|t| t.id.to_string() == *id) {
                    *label = format!("{}{}", ticker.base_symbol.as_deref().unwrap_or(""), ticker.quote_symbol.as_deref().unwrap_or(""));
                }
            }
        }
        subjects.insert(prefix, options);
    }
    let forms = Forms { ctx: forms.ctx, csrf: forms.csrf, bot: &bot, path: forms.path.clone(), hide_balances: forms.hide_balances,
                        time_zone: forms.time_zone, check: forms.check, rebalance_info: forms.rebalance_info, selling: None };
    Ok(format!("{}    {}\n", forms.conditions_with_subjects(|rule| &subjects[rule]), forms.amount_limit(c)?))
}

/// A grouped basket's rule forms (PLAN index-as-ingredient slice 4a): a basket's, each rule's subjects extended by the
/// subject it has stored when that pair is no longer offered (a member that left: the engine still watches it), named as
/// departed, so an unchanged repost keeps it (as `index_rules` does for an index bot).
fn grouped_conditions(c: &Connection, forms: &Forms, members: &[(String, String)]) -> Result<String, WebError> {
    let mut subjects = std::collections::HashMap::new();
    for (_, prefix) in crate::engine::conditions::TRIGGERS {
        // The trend rules' pairs are the subject pool's (what the writer takes), not the venue's whole universe.
        let mut options = if matches!(prefix, "price_limit" | "price_drop_limit") { members.to_vec() } else {
            let mut pool: Vec<(String, String)> = forms.bot.subject_pool().map(|t| (format!("{}{}", t.base_symbol.as_deref().unwrap_or(""), t.quote_symbol.as_deref().unwrap_or("")), t.id.to_string())).collect();
            pool.sort_by(|a, b| a.0.cmp(&b.0));
            pool
        };
        let stored = forms.bot.setting(&forms.k(&format!("{prefix}_in_ticker_id"))).and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())));
        if let Some(id) = stored.filter(|id| !options.iter().any(|(_, value)| *value == id.to_string())) {
            if let Some(ticker) = Ticker::all(c, "t.id = ?1", &[&id])?.into_iter().next() {
                let symbol = ticker.base_symbol.clone().unwrap_or_default();
                options.push((i18n::text(forms.ctx.locale, "engine.condition_subject_departed", &[("symbol", Arg::Text(&symbol))]), id.to_string()));
            }
        }
        subjects.insert(prefix, options);
    }
    Ok(forms.conditions_with_subjects(|rule| &subjects[rule]))
}

/// D-COND-FORMS-SIGNAL: the rule forms a signal bot runs (conditions::support), after its rules: the price rule for its buy
/// calls and for its sell calls, each a basket's form on that side over the bot's own pair (no subject to choose, no flip),
/// and the spending cap with the buy calls. Locked while the bot works, as a basket's are.
pub fn signal_rules(c: &Connection, ctx: &Ctx, csrf: &str, bot: &Bot, hide_balances: bool) -> Result<String, WebError> {
    use crate::engine::conditions::{support, Rule, Support};
    let path = ctx.path(&format!("/bots/{}", bot.id));
    let forms = |selling| Forms { ctx, csrf, bot, path: path.clone(), hide_balances, time_zone: "", check: None, rebalance_info: None, selling: Some(selling) };
    let pair: Vec<(String, String)> = bot.tickers.first().map(|t| (t.base_symbol.clone().unwrap_or_default(), t.id.to_string())).into_iter().collect();
    let mut out = String::from("<div id=\"signal-conditions\" class=\"column gap-1\">\n");
    for (selling, heading) in [(false, "engine.signal_buy_calls"), (true, "engine.signal_sell_calls")] {
        if support(Kind::Signal, Rule::Price, selling, "pause") != Support::Implemented || selling && bot.buys_only() { continue; }
        out.push_str(&format!("  <p class=\"text-inactive\">{}</p>\n", escape(&i18n::text(ctx.locale, heading, &[]))));
        out.push_str(&forms(selling).conditions(&pair, &pair));
        if !selling && support(Kind::Signal, Rule::Cap, false, "pause") == Support::Implemented { out.push_str(&format!("    {}\n", forms(false).amount_limit(c)?)); }
    }
    out.push_str("</div>\n");
    Ok(out)
}

/// bots/dca_multi_assets/settings/_marketcap_allocation.html.erb.
fn market_cap_rule(forms: &Forms) -> String {
    let key = forms.key();
    format!("<form class=\"widget main-rule main-rule--multi-asset {active}\" data-controller=\"class-toggle form--submit\" data-class-toggle-target=\"togglable\" \
             data-class-toggle-toggle-classes-value=\"[&quot;rule--active&quot;,&quot;rule--inactive&quot;]\" data-turbo-stream=\"true\" action=\"{path}\" accept-charset=\"UTF-8\" method=\"post\">\
             <input type=\"hidden\" name=\"_method\" value=\"patch\" /><input type=\"hidden\" name=\"authenticity_token\" value=\"{csrf}\" />\n  <div class=\"toggle-group\">\n    <div class=\"toggle\">\n      \
             <input name=\"{key}[weighting]\"{locked} type=\"hidden\" value=\"manual\" /><input data-action=\"change-&gt;form--submit#submit change-&gt;class-toggle#toggle\"{locked} type=\"checkbox\" value=\"market_cap\"{checked} name=\"{key}[weighting]\" id=\"{key}_weighting\" />\n      \
             <div class=\"toggle__style\"></div>\n    </div>\n    <div class=\"toggle-group__info\" data-controller=\"class-toggle\" data-class-toggle-toggle-classes-value='[\"hidden\"]'>\n      <div class=\"toggle-group__info__label\">\n        \
             <label class=\"conversational conversational--small\" for=\"{key}_weighting\">{label}</label>\n        <div class=\"tooltip-info-icon\" data-controller=\"tooltip\" data-action=\"click->tooltip#toggle click->class-toggle#toggle\">\n          {info}\n          {filled}\n        </div>\n      </div>\n      \
             <div class=\"bot-option-info hidden\" data-class-toggle-target=\"togglable\">\n        {text}\n      </div>\n    </div>\n  </div>\n</form>\n",
            path = escape(&forms.path), csrf = escape(forms.csrf), locked = disabled(forms.locked() || forms.bot.rebalance_pending()), label = forms.t("bot.utils.mkt_cap_adjusted_html", &[]),
            active = if forms.bot.text("weighting") == Some("market_cap") { "rule--active" } else { "rule--inactive" },
            checked = if forms.bot.text("weighting") == Some("market_cap") { " checked=\"checked\"" } else { "" },
            info = include_str!("../../../templates/svg/_24x24_info.html"), filled = include_str!("../../../templates/svg/_24x24_info_filled.html"), text = forms.t("bot.utils.mkt_cap_adjusted_info_html", &[]))
}

/// A rejected proposal is rendered directly; it never goes back through Bot::unrendered or the
/// persisted-row refusal. Dynamic arithmetic below already uses fallible interval/number reads.
pub fn draft_column(c: &Connection, ctx: &Ctx, csrf: &str, draft: &super::draft::Draft, time_zone: &str, hide_balances: bool) -> Result<String, WebError> {
    let check = draft.check();
    let info = saved_rebalance_info(c, ctx, draft);
    let forms = Forms { ctx, csrf, bot: &draft.candidate, path: crate::web::locale::path(ctx.locale, &format!("/bots/{}", draft.candidate.id)),
        hide_balances, time_zone, check: Some(&check), rebalance_info: info.as_deref(), selling: None };
    let mut html = column(c, &forms)?;
    for field in ["quote_asset_id", "exchange"] {
        if let Some(error) = forms.field_error(field) {
            let value = if field == "exchange" { draft.submitted_exchange_id.as_ref() } else { draft.candidate.setting(field) };
            let value = value.map(rejected_value).unwrap_or_default();
            let content = format!("<div class=\"form__info form__info--invalid\" data-field=\"{field}\">{}: {}</div>", escape(&value), escape(&error));
            // Insert before the outer column closes, keeping the regular settings stream target.
            if let Some(end) = html.rfind("</div>") { html.insert_str(end, &content); }
        }
    }
    Ok(html)
}

/// The drift readout a save redraws: the drift the account's kept figures read (2.x's cached metrics_with_current_prices),
/// against the bot's rule as it now stands. None while none is kept, or when the save moved what the drift is measured on
/// (the composition, the venue): the note alone, and the post-commit panel publishes the readout (D-REB-DRIFT-LATE).
pub(super) fn saved_rebalance_info(c: &Connection, ctx: &Ctx, draft: &super::draft::Draft) -> Option<String> {
    let (bot, original) = (&draft.candidate, &draft.original);
    if !bot.rebalance_enabled() || bot.settings.get("allocations") != original.settings.get("allocations") || bot.exchange.id != original.exchange.id { return None; }
    let drift = crate::web::figure::loading::kept_drift(c, &ctx.app, ctx.user()?.id, bot.id, ctx.locale, &ctx.path(""))?;
    let transient = Value::Object(bot.transient.clone());
    let ambiguous = transient[crate::engine::rebalance::PENDING_KEY]["phase"] == crate::engine::rebalance::PHASE_AMBIGUOUS;
    Some(rebalance_info(ctx.locale, ambiguous, drift.as_ref(), bot.rebalance_threshold().as_ref(), crate::engine::rebalance::below_minimum(&transient)))
}

fn rejected_value(value: &Value) -> String {
    let text = value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string());
    text.chars().take(128).collect()
}

#[derive(Template)]
#[template(path = "bots/index_groups/edit.html")]
struct GroupSheet<'a> {
    v: &'a Ctx, csrf: &'a str, name: String, description: String, retired: Option<String>, error: Option<String>,
    /// PATCH (the sliders) and POST (Custom allocation, Remove, a picked index) of this group.
    path: String, locked: bool, field: String, field_id: String, labelled: bool,
    frozen: bool, num_coins: i64, max_coins: i64, num_coins_progress: i64, flattening: String, flattening_progress: i64, coins: Vec<Coin>, fewer_note: String,
}

/// PLAN index-as-ingredient §6.1: the sheet of group `external_id` of a grouped basket: its count and flattening sliders and
/// member preview under the group's own field root, Change the index, Custom allocation, Remove; `error`: a refusal, above
/// the sliders. None: the bot holds no such group.
pub fn group_sheet(c: &Connection, ctx: &Ctx, csrf: &str, bot: &Bot, external_id: &str, error: Option<String>) -> Result<Option<String>, WebError> {
    let Some(view) = bot.group_view(c, external_id)? else { return Ok(None) };
    let Sliders { frozen, num_coins, max_coins, num_coins_progress, flattening, flattening_progress, coins, fewer_note } = sliders(c, ctx.locale, &view)?;
    let path = ctx.path(&format!("/bots/{}/index_groups/{external_id}", bot.id));
    // The index's description, as the Index view lists it (Top Coins' row has none of its own).
    let stored: Option<String> = c.query_row("SELECT description FROM indices WHERE external_id = ?1 AND coalesce(description, '') <> '' ORDER BY id LIMIT 1",
        [external_id], |r| r.get(0)).optional()?;
    let description = stored.unwrap_or_else(|| if external_id == "top-coins" { i18n::text(ctx.locale, "bot.setup.top_coins_description", &[]) } else { String::new() });
    Ok(Some(GroupSheet {
        v: ctx, csrf, error, description,
        name: view.display_index_name().unwrap_or_else(|| i18n::text(ctx.locale, "bot.dca_index.setup.pick_index.top_coins", &[])),
        retired: crate::engine::index::retired(c, external_id).map_err(|e| super::data(format!("{e:?}")))?.then(|| i18n::text(ctx.locale, "bot.dca_index.retired", &[])),
        path, locked: bot.working(),
        field: format!("bots_dca_multi_asset[index_groups][{external_id}]"), field_id: format!("bots_dca_multi_asset_index_groups_{external_id}"), labelled: true,
        frozen, num_coins, max_coins, num_coins_progress, flattening, flattening_progress, coins, fewer_note,
    }.render()?))
}
