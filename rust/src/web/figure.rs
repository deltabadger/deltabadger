//! Read-only page figures. All decimals, including formatting, stay inside one budget and thread.
use crate::figures::{at::At, budget, chart, db::{self, Subject}, live, market::MarketData, num::Num, pair, walk::{self, Metrics}, FiguresError};
use rusqlite::Connection;
use serde_json::{json, Map, Value};

mod holdings;
pub(crate) use holdings::liquidation_table;
pub use plot::NOT_CHARTED;
mod plot;
mod headline;
pub mod service;
pub mod loading;
pub mod warm;
use crate::enums::{BotStatus, BOT_WORKING};
use crate::figures::{basis, totals};
use crate::tracker::cache::Sales;

pub const NO_VALUE: &str = "<span class=\"no-value\">—</span>";
fn colour(n: &Num) -> &'static str { if n.is_negative() { "text-danger" } else if n.is_positive() { "text-success" } else { "" } }
pub(crate) fn precision(n: &Num, digits: usize, grouping: bool) -> Result<String, FiguresError> {
    let rounded = n.to_d()?.round(digits as i64)?.to_s_f();
    let (whole, fraction) = rounded.split_once('.').unwrap_or((&rounded, ""));
    let sign = if whole.starts_with('-') { "-" } else { "" };
    let unsigned = whole.strip_prefix('-').unwrap_or(whole);
    let mut out = sign.to_string();
    for (i, b) in unsigned.bytes().enumerate() {
        if grouping && i > 0 && (unsigned.len() - i).is_multiple_of(3) { out.push(','); }
        out.push(char::from(b));
    }
    if digits > 0 { out.push('.'); out.push_str(&format!("{fraction:0<digits$}")); }
    Ok(out)
}
fn percent(n: &Num, digits: usize) -> Result<String, FiguresError> {
    Ok(format!("{:.*}%", digits, n.mul(&Num::Int(100))?.to_f()))
}
/// Denomination::UNITS: the symbol of each currency an account may be shown in; any other is its code.
fn unit(currency: &str) -> &str {
    match currency { "USD" => "$", "EUR" => "€", "GBP" => "£", "CHF" => "Fr.", "PLN" => "zł", other => other }
}
/// Denomination::SUFFIXED: written after the amount in the countries that use it.
fn suffixed(currency: &str) -> bool { matches!(currency, "CHF" | "PLN") }
/// The thousands mark 2.x writes in the headline's attribute: `number.currency.format.delimiter`, falling back to
/// `number.format.delimiter`, then ','. Measured on every locale 2.x ships (fallbacks on, no third-party locale gem, no number
/// keys in rust/locales): ',' in each, so there is no table to keep.
const DELIMITER: &str = ",";
const FX_UNAVAILABLE: &str = "Currency conversion unavailable";
/// A figure that needed a conversion that cannot be had is absent, as 2.x's is (a Failure, nil): never a page's error.
fn without_fx<T>(result: Result<Option<T>, FiguresError>) -> Result<Option<T>, FiguresError> {
    match result { Err(FiguresError::NotComputed(reason)) if reason == FX_UNAVAILABLE => Ok(None), other => other }
}
/// A tile's amount in USD: none without a rate, nor for a quote currency that cannot be read (as 2.x's tile).
fn tile_usd(result: Result<Option<Num>, FiguresError>) -> Result<Option<Num>, FiguresError> {
    match result { Err(FiguresError::NotComputed(reason)) if reason == "quote currency unavailable" => Ok(None), other => without_fx(other) }
}
/// Kept figures carry their display-currency amounts in USD, as markers, and are put in the account's currency only as
/// they are shown or published (`denominate`): a currency switch is no new figures (3.0). A marker is private-use text
/// no escaping touches: `MARK usd|digits END`, or `MARK rate|unit|suffixed END` for the headline spark's attributes.
const MARK: char = '\u{E000}';
const END: char = '\u{E001}';
fn marked(usd: &Num, digits: usize) -> Result<String, FiguresError> { Ok(format!("{MARK}{}|{digits}{END}", usd.to_d()?.to_s_f())) }
fn marker(name: &str) -> String { format!("{MARK}{name}{END}") }
/// Every marker in `html` written in `d`.
pub fn denominate(html: &str, d: &totals::Denomination) -> Result<String, FiguresError> {
    if !html.contains(MARK) { return Ok(html.to_string()); }
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find(MARK) {
        out.push_str(&rest[..start]);
        let after = &rest[start + MARK.len_utf8()..];
        // A private-use character that opens no marker of ours (stored text can carry one): kept as it is.
        let body = after.find(END).map(|end| &after[..end]).filter(|body| !body.contains(MARK));
        let written = match body {
            Some("rate") => Some(crate::web::format::float_to_s(d.rate.to_f())),
            Some("unit") => Some(crate::web::i18n::escape(unit(&d.currency)).to_string()),
            Some("suffixed") => Some(if suffixed(&d.currency) { "true" } else { "false" }.to_string()),
            Some(body) => match body.split_once('|').and_then(|(usd, digits)| Some((usd, digits.parse::<usize>().ok()?))) {
                Some((usd, digits)) if !usd.is_empty() && usd.bytes().all(|b| b.is_ascii_digit() || b == b'.' || b == b'-') =>
                    Some(shown(d, &Num::Dec(crate::figures::dec::Dec::parse(usd)?), digits)?),
                _ => None,
            },
            None => None,
        };
        match (written, body) {
            (Some(text), Some(body)) => { out.push_str(&text); rest = &after[body.len() + END.len_utf8()..]; }
            _ => { out.push(MARK); rest = after; }
        }
    }
    out.push_str(rest);
    Ok(out)
}
/// `denominate` over every string of a rendered account (its tiles, headlines, and anything else it carries).
pub fn denominate_value(value: &Value, d: &totals::Denomination) -> Result<Value, FiguresError> {
    Ok(match value {
        Value::String(text) => Value::String(denominate(text, d)?),
        Value::Array(items) => Value::Array(items.iter().map(|v| denominate_value(v, d)).collect::<Result<_, _>>()?),
        Value::Object(map) => Value::Object(map.iter().map(|(k, v)| Ok((k.clone(), denominate_value(v, d)?))).collect::<Result<_, FiguresError>>()?),
        other => other.clone(),
    })
}
/// Denomination#format: a USD figure in the account's currency (`usd.to_d * rate`), the unit in <small> before the figure
/// or after it, as number_to_currency lays it out: the negative layout only for a loss of at least half the last digit
/// shown (NumberToCurrencyConverter: `abs * 10**precision >= 0.5`), so a loss that rounds to nothing is written as one.
fn shown(d: &totals::Denomination, usd: &Num, digits: usize) -> Result<String, FiguresError> {
    let amount = (&usd.to_d()? * &d.rate)?;
    // A negative zero is written as zero (`abs`).
    let magnitude = if amount.is_negative() { (&crate::figures::dec::Dec::from_i64(0) - &amount)? } else if amount.is_zero() { crate::figures::dec::Dec::from_i64(0) } else { amount.clone() };
    let scale = crate::figures::dec::Dec::from_i64(10_i64.pow(digits as u32));
    let negative = amount.is_negative() && (&magnitude * &scale)? >= crate::figures::dec::Dec::strict("0.5")?;
    let text = precision(&Num::Dec(magnitude), digits, true)?;
    let unit = format!("<small>{}</small>", crate::web::i18n::escape(unit(&d.currency)));
    let laid = if suffixed(&d.currency) { format!("{text} {unit}") } else { format!("{unit}{text}") };
    Ok(if negative { format!("-{laid}") } else { laid })
}
/// `Denomination.new(currency, rate).format(usd, precision:)`, for the parity grid's boundary vectors.
#[doc(hidden)]
pub fn denominated(currency: &str, rate: &str, usd: &str, digits: usize) -> Result<String, FiguresError> {
    budget::within(|| shown(&totals::Denomination { currency: currency.into(), rate: crate::figures::dec::Dec::strict(rate)? }, &Num::Dec(crate::figures::dec::Dec::strict(usd)?), digits))
}
/// A bot type's class and its tile's kind (`dom_id`): `Bots::Signal` is `("Signal", "signal")`.
pub(crate) fn kind_of(class: Option<&str>) -> (&'static str, &'static str) {
    match class {
        Some("Bots::DcaIndex") => ("DcaIndex", "dca_index"),
        Some("Bots::DcaSingleAsset") => ("DcaSingleAsset", "dca_single_asset"),
        Some("Bots::Signal") => ("Signal", "signal"),
        _ => ("DcaMultiAsset", "dca_multi_asset"),
    }
}
/// A bot whose figures raised (a transient read): empty targets, as a failed fill's (`loading::render`): no widget and no
/// loader left waiting, and the next fill's publication replaces them. A rebalance rule that is on shows its note alone, so
/// that no drift the figures no longer read stays on the page.
fn raised_targets(c: &Connection, id: i64, kind: &str, locale: &str) -> Result<Value, FiguresError> {
    let mut out = json!({ "tile": format!("<div id=\"pnl_bots_{kind}_{id}\"></div>"), "metrics": "<div id=\"metrics\"></div>",
        "chart": plot::NOT_CHARTED, "missing": [], "cached": false, "chart_cached": false });
    if let Some(note) = rebalance_note(c, id, locale)? { out["rebalance_info"] = Value::String(note); }
    Ok(out)
}
/// `raised_targets` for a bot whose stored rows cannot be read, marked so that stale figures keep the headlines it is not in.
fn unreadable_targets(c: &Connection, id: i64, kind: &str, locale: &str) -> Result<Value, FiguresError> {
    let mut out = raised_targets(c, id, kind, locale)?;
    out["unreadable"] = Value::Bool(true);
    Ok(out)
}
/// Whether a bot's stored rows, read before any market data, are what refused its figures: its own fault, which no retry
/// mends and no other bot shares. The database's failures and a budget spent are the account's.
fn unreadable(error: &FiguresError) -> bool {
    match error {
        FiguresError::Data(_) | FiguresError::Sqlite(rusqlite::Error::FromSqlConversionFailure(..)) => true,
        FiguresError::NotComputed(reason) => reason != crate::figures::OVER_BUDGET,
        _ => false,
    }
}
/// The rebalance rule's note alone (bots/settings/_rebalance_info with no drift to read), while the rule is on.
pub(crate) fn rebalance_note(c: &Connection, id: i64, locale: &str) -> Result<Option<String>, FiguresError> {
    let (class, settings): (Option<String>, String) = c.query_row("SELECT type, settings FROM bots WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let settings: Value = serde_json::from_str(&settings).unwrap_or(Value::Null); // allow-swallow: an unreadable row has no rule to show
    let on = !class.as_deref().is_some_and(pair::is_pair) && crate::web::bot::cast_boolean(settings.get("rebalance_enabled"));
    Ok(on.then(|| crate::web::bot::settings::rebalance_info(locale, false, None, None, false)))
}
/// What a kept drift was measured on besides the figures' own rows: the venue, the composition (its members, their targets
/// and weights), a pending swap and the user's wash-sale locks, as one hash.
pub(crate) fn rebalance_inputs(c: &Connection, bot: i64) -> Result<String, FiguresError> {
    use std::hash::{Hash, Hasher};
    let inputs: Option<String> = c.query_row("SELECT json_array(b.exchange_id, CASE WHEN json_valid(b.settings) THEN json_array(json_extract(b.settings,'$.allocations'),json_extract(b.settings,'$.weighting')) END, \
        CASE WHEN json_valid(b.transient_data) THEN json_extract(b.transient_data,'$.rebalance_pending') END, \
        (SELECT json_group_array(json_array(asset_id,ticker_id,in_index,target_allocation)) FROM (SELECT * FROM bot_index_assets WHERE bot_id=b.id ORDER BY rowid)), \
        (SELECT json_group_array(json_array(asset_id,buy_locked_until)) FROM (SELECT * FROM wash_sale_locks WHERE user_id=b.user_id ORDER BY rowid))) FROM bots b WHERE b.id=?1", [bot], |r| r.get(0))?;
    let mut hash = std::hash::DefaultHasher::new();
    inputs.hash(&mut hash);
    Ok(hash.finish().to_string())
}
/// Bot::Rebalanceable#rebalance_drift over the live figures (metrics_with_current_prices), and while the rule is on its
/// fragment (bots/settings/_rebalance_info): (the fragment, the drift as kept for a settings save that moves the rule).
/// Bots::DcaMultiAsset#rebalance_targets: an unbalanced basket with no swap pending reads none; the members the user's
/// live wash-sale locks hold out are left out (Bot::Composition::Rebalancer, `locked_asset_ids`).
fn rebalance(c: &Connection, s: &Subject, m: &Metrics, locale: &str, now: At) -> Result<(Option<String>, Value), FiguresError> {
    use crate::engine::{eligibility, model, rebalance};
    let engine = |e: crate::engine::EngineError| match e { crate::engine::EngineError::Sqlite(e) => FiguresError::Sqlite(e), e => FiguresError::Data(format!("{e:?}")) };
    let bot = model::load_bot(c, s.bot.id).map_err(engine)?;
    let on = crate::web::bot::cast_boolean(bot.settings.get("rebalance_enabled"));
    let drift = (|| -> Result<Option<crate::v2::BigDec>, FiguresError> {
        if !rebalance::is_pending(&bot.transient) && !eligibility::allocations_balanced(&bot) { return Ok(None); }
        let members = rebalance::members(c, &bot, s).map_err(engine)?;
        // Its arithmetic is the figures': each member is a step of the page's budget.
        budget::charge(members.len() as u64, 0)?;
        let known = members.iter().map(|member| member.asset_id).collect();
        let locked: Vec<i64> = holdings::live_locks(c, s.bot.user_id, &known, now)?.into_iter().map(|(id, ..)| id).collect();
        let drift = rebalance::drift(rebalance::composition_targets(m, &members, &locked).map_err(engine)?.as_deref());
        budget::check()?;
        Ok(drift)
    })();
    // Read for a rule that is off only so that turning it on can show it: what 2.x would not read then refuses nothing.
    let drift = match drift { Err(FiguresError::Data(_)) if !on => None, other => other? };
    // Kept with what it was measured on, so that a save after any of it changed reads it as gone (`loading::kept_drift`).
    let kept = json!([drift.as_ref().map(crate::v2::BigDec::to_s_f), rebalance_inputs(c, s.bot.id)?]);
    if !on { return Ok((None, kept)); }
    let ambiguous = bot.transient[rebalance::PENDING_KEY]["phase"] == rebalance::PHASE_AMBIGUOUS;
    let threshold = rebalance::threshold(&bot.settings).map_err(engine)?;
    Ok((Some(crate::web::bot::settings::rebalance_info(locale, ambiguous, drift.as_ref(), Some(&threshold), rebalance::below_minimum(&bot.transient))), kept))
}
/// NumbersHelper#format_value: below one, rounded to `max_decimals`, its trailing zeros dropped (a bare zero stays), printed
/// as 2.x prints it (a Float's exponent form included); from one on, two decimals.
pub(crate) fn format_value(value: &Num, max_decimals: u8) -> Result<String, crate::figures::num::NumError> {
    let abs = if value.is_negative() { Num::Int(0).sub(value)? } else { value.clone() };
    if abs.lt(&Num::Int(1))? {
        let text = match value {
            Num::Int(i) => i.to_string(),
            Num::Dec(d) => d.round(i64::from(max_decimals))?.to_s_f(),
            Num::Float(f) => crate::figures::num::float_to_s(crate::web::format::float_round(*f, i64::from(max_decimals))),
        };
        let trimmed = text.strip_suffix('0').map(|_| text.trim_end_matches('0').trim_end_matches('.')).unwrap_or(&text);
        Ok(if trimmed.is_empty() { "0".into() } else { trimmed.to_string() })
    } else {
        Ok(format!("{:.2}", value.to_f()))
    }
}
/// A figure as `<%= %>` prints it: an Integer, a BigDecimal (`to_s('F')`) or a Float.
pub(crate) fn printed(value: &Num) -> String {
    match value { Num::Int(i) => i.to_string(), Num::Dec(d) => d.to_s_f(), Num::Float(f) => crate::figures::num::float_to_s(*f) }
}
/// `pnl`: the percentage the tile states, None when it cannot be stated.
fn tile(id: i64, kind: &str, pnl: Option<&Num>, profit: Option<&Num>, sums: &Sums, spark: Option<String>) -> Result<String, FiguresError> {
    let mut body = String::new();
    // Figures that cannot be stated leave the tile without them: no widget, no dash.
    if let Some(pnl) = pnl {
        body = format!("<div class=\"bot-tile__pnl {}\">\n<span class=\"pnl-percent\">{}</span>\n", colour(pnl), percent(pnl, 2)?);
        // Bot#profit_in_usd in the account's currency; absent with balances hidden or without a rate, as in 2.x.
        if let Some(profit) = profit {
            body.push_str(&format!("<span class=\"pnl-amount\" data-money>{}{}</span>\n", if profit.is_positive() { "+" } else { "" }, marked(profit, 2)?));
        }
        // D-BOTS-TABLE (3.0): the dashboard table's Invested and Value, converted as the profit is; the tiles hide them.
        for (class, sum) in [("pnl-invested", &sums.0), ("pnl-value", &sums.1)] {
            if let Some(sum) = sum { body.push_str(&format!("<span class=\"{class}\" data-money>{}</span>\n", marked(sum, 2)?)); }
        }
        if let Some(spark) = spark { body.push_str(&spark); }
        body.push_str("</div>\n");
    }
    Ok(format!("<div id=\"pnl_bots_{kind}_{id}\">\n{body}</div>\n"))
}
pub(crate) fn missing(s: &Subject, m: &Metrics, market: &dyn MarketData) -> Result<Vec<String>, FiguresError> {
    if m.asset_breakdown.is_empty() { return Ok(vec![]); }
    // Quarantined or unresolved splits leave ledger prices in the core result. Keep known
    // quantities and costs, but withhold every price-dependent value as for a missing price.
    if m.prices_stale {
        return Ok(m.asset_breakdown.iter().filter(|(_, holding)| holding.amount.is_positive()).map(|(key, _)| key.clone()).collect());
    }
    let symbols = s.tickers.iter().map(|t| t.ticker.clone()).collect::<Vec<_>>();
    let prices = market.prices(&live::venue(s)?, &symbols);
    let mut keys = vec![];
    for (key, holding) in &m.asset_breakdown {
        if !holding.amount.is_positive() { continue; }
        let ticker = live::ticker_for_key(s, m, key);
        let omitted = ticker.is_none() || prices.as_ref().is_ok_and(|prices| ticker.is_some_and(|t| !prices.iter().any(|(code,_)| code == &t.ticker)));
        if omitted { keys.push(key.clone()); }
    }
    Ok(keys)
}

/// D-BOTS-TABLE (3.0): the table's mini P/L curve: the bot's marked chart, fitted to its own lowest and highest reading so
/// it always fills the row's height (a flat one runs through the middle), smoothed as the headline's (`headline::spark`);
/// its percent needs no rate. Coloured by the side it ends on. None for a sell-only bot (its P/L is not the chart's) or a
/// chart of fewer than two points.
fn spark(chart: &walk::Chart, plain: bool) -> Result<Option<String>, FiguresError> {
    if !plain { return Ok(None); }
    let reading = |serie: &Vec<Num>, i: usize| serie.get(i).map_or(Ok(crate::figures::dec::Dec::zero()), Num::to_d);
    let track = chart.labels.iter().enumerate().map(|(i, at)| Ok((*at, reading(&chart.value, i)?, reading(&chart.invested, i)?)))
        .collect::<Result<totals::Track, FiguresError>>()?;
    let Some(mut history) = totals::merge(&[track])? else { return Ok(None) };
    // Not the merge's column in front of the first reading (the zero the account made before it): the line starts where the bot did.
    history.percent.remove(0);
    if history.percent.len() < 2 { return Ok(None); }
    let gain = history.percent.last().is_none_or(|n| *n >= 0.0);
    // Onto -1..1, which `headline::spark` draws edge to edge of its 0..200 box.
    let (low, high) = history.percent.iter().fold((f64::MAX, f64::MIN), |(l, h), n| (l.min(*n), h.max(*n)));
    let (mid, half) = ((high + low) / 2.0, (high - low) / 2.0);
    for n in &mut history.percent { *n = if half > 0.0 { (*n - mid) / half } else { 0.0 }; }
    let (path, ..) = headline::spark(&history);
    Ok(Some(format!("<svg class=\"pnl-spark is-{}\" viewBox=\"0 0 100 200\" preserveAspectRatio=\"none\" aria-hidden=\"true\"><path d=\"{}\" vector-effect=\"non-scaling-stroke\" /></svg>\n",
        if gain { "gain" } else { "loss" }, crate::web::i18n::escape(&path))))
}
/// A bot's money in (`total_quote_amount_invested`) and its worth now (`total_amount_value_in_quote`), in USD as its profit
/// is (`totals::quote_in_usd`): none with balances hidden or for a sell-only bot (its basis is not the walk's), and no worth
/// while its prices are stale or missing.
type Sums = (Option<Num>, Option<Num>);
#[allow(clippy::too_many_arguments)] // the walk's figures, and the three reasons a bot shows no sums
fn sums(c: &Connection, market: &dyn MarketData, rates: &mut totals::Rates, s: &Subject, m: &Metrics, priced: bool, plain: bool, hidden: bool) -> Result<Sums, FiguresError> {
    if hidden || !plain { return Ok((None, None)); }
    let invested = tile_usd(totals::quote_in_usd(c, market, rates, s.quote.as_deref(), m.total_quote_amount_invested.to_d()?))?;
    let value = if priced && !m.prices_stale { tile_usd(totals::quote_in_usd(c, market, rates, s.quote.as_deref(), m.total_amount_value_in_quote.to_d()?))? } else { None };
    Ok((invested, value))
}
/// D-SELL-ONLY-TILE: a sell-only bot's tile states its realised P/L over what the sold coins cost, and the P/L in USD as
/// `profit_in_usd` converts; no figure when the cost is not known (`basis::of`: a cost of nothing is none). None for a
/// bot that bought: its tile is the walk's.
#[allow(clippy::type_complexity)]
fn sell_only_tile(c: &Connection, market: &dyn MarketData, rates: &mut totals::Rates, s: &Subject, sell: Option<&basis::SellOnly>, hidden: bool) -> Result<Option<(Option<Num>, Option<Num>)>, FiguresError> {
    let Some(sell) = sell else { return Ok(None) };
    let (Some(pnl), Some(cost)) = (sell.pnl()?, sell.cost.as_ref()) else { return Ok(Some((None, None))) };
    let percent = Num::Dec(pnl.div(cost)?);
    let profit = if hidden { None } else {
        tile_usd(totals::quote_in_usd(c, market, rates, s.quote.as_deref(), pnl))?
    };
    Ok(Some((Some(percent), profit)))
}

/// D-SELL-ONLY-CHART: a sell-only bot's chart is what it received, against its cost when that is known, with no
/// holding's own curve; and whether the cost is known. None for a bot that bought: its chart is the walk's.
fn received_chart(sell: Option<&basis::SellOnly>, m: &Metrics) -> Result<Option<(Metrics, bool)>, FiguresError> {
    let Some(sell) = sell else { return Ok(None) };
    let mut m = m.clone();
    (m.chart.value, m.chart.invested) = basis::series(sell, &m.chart.labels)?;
    m.chart.assets = None;
    Ok(Some((m, sell.cost.is_some())))
}

/// A filter of the bot list (`/bots?filter=`): the bots it shows, and the headline above them. An account's figures carry
/// All's headline at the top (`account`, `account_page`, `history_loading`) and the others' under `scopes`, by name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope { All, Active, Inactive, Archived }
impl Scope {
    pub const ALL: [Self; 4] = [Self::All, Self::Active, Self::Inactive, Self::Archived];
    const FILTERED: [Self; 3] = [Self::Active, Self::Inactive, Self::Archived];
    pub fn name(self) -> &'static str { match self { Self::All => "all", Self::Active => "active", Self::Inactive => "inactive", Self::Archived => "archived" } }
    /// The scope a request's `filter` names; anything else is All.
    pub fn named(name: &str) -> Self { Self::ALL.into_iter().find(|scope| scope.name() == name).unwrap_or(Self::All) }
    pub fn holds(self, status: BotStatus) -> bool {
        match self {
            Self::All => !matches!(status, BotStatus::Archived | BotStatus::Deleted), Self::Active => BOT_WORKING.contains(&status),
            Self::Inactive => matches!(status, BotStatus::Created | BotStatus::Stopped), Self::Archived => status == BotStatus::Archived,
        }
    }
    /// The headline's element. One per scope: the account's stream carries them all, and a page replaces only its own.
    pub fn target(self) -> &'static str { match self { Self::All => "global-pnl", Self::Active => "global-pnl-active", Self::Inactive => "global-pnl-inactive", Self::Archived => "global-pnl-archived" } }
    /// Its part of an account's figures.
    pub fn of(self, figures: &Value) -> &Value { if self == Self::All { figures } else { &figures["scopes"][self.name()] } }
    /// Its part with no headline to state: the target alone.
    fn absent(self) -> Map<String, Value> { Map::from_iter([("account".to_string(), Value::String(format!("<div id=\"{}\"></div>", self.target())))]) }
    /// Every filtered scope with no headline to state (`scopes`).
    fn all_absent() -> Value { Value::Object(Self::FILTERED.into_iter().map(|scope| (scope.name().to_string(), Value::Object(scope.absent()))).collect()) }
}

/// One bot's figures as the account's totals read them: `marked` None is no track in the history (its chart raised), and
/// `read` false none in a page's read of it.
struct Done { subject: Subject, live: Metrics, marked: Option<Metrics>, missing: Vec<String>, read: bool }

/// The composition metrics partial with current prices and no loading placeholders or session token.
/// A settings callback needs only this panel, so it never asks for candles or account totals.
/// The wash-sale table of a bot page whose figures are still loading (holdings::loading_locked_table).
pub fn loading_locked_table(c: &Connection, id: i64, signal: bool, hidden: bool, now: At, locale: &str, prefix: &str) -> Result<String, FiguresError> {
    holdings::loading_locked_table(c, id, signal, hidden, locale, prefix, now)
}

pub fn metrics_panel(c: &Connection, id: i64, market: &dyn MarketData, now: At, locale: &str, prefix: &str) -> Result<String, FiguresError> {
    Ok(settings_panels(c, id, market, now, locale, prefix)?.0)
}
/// `metrics_panel`, and the rebalance rule's fragment while the rule is on (`rebalance`): what a settings save publishes.
pub fn settings_panels(c: &Connection, id: i64, market: &dyn MarketData, now: At, locale: &str, prefix: &str) -> Result<(String, Option<String>), FiguresError> {
    budget::within(|| {
        let subject = Subject::load(c, id)?;
        let user = db::user(c, subject.bot.user_id)?;
        let walked = walk::metrics(c, &subject, now)?;
        let metrics = live::live(c, &subject, &walked, market, now)?;
        let missing = missing(&subject, &metrics, market)?;
        let sales = basis::sales(c, subject.bot.user_id, now.utc())?.unwrap_or(Sales::Cold);
        let panel = holdings::render(c, &subject, &metrics, &missing, &sales, user.hide_balances, locale, &mut holdings::Token::Value(""), prefix, now)?;
        Ok((panel, rebalance(c, &subject, &metrics, locale, now)?.0))
    })
}

#[allow(clippy::too_many_arguments)]
pub fn account(c: &Connection, user_id: i64, market: &dyn MarketData, now: At, locale: &str, csrf: &str, prefix: &str) -> Result<Value, FiguresError> {
    let out = computed(c, user_id, market, now, locale, Some(csrf), prefix)?.0;
    // In the account's currency as `market` converts it (User#denomination), dollars when it cannot.
    let d = match totals::denomination(c, market, &db::user(c, user_id)?.display_currency) {
        Err(FiguresError::NotComputed(reason)) if reason == FX_UNAVAILABLE => totals::Denomination { currency: "USD".into(), rate: crate::figures::dec::Dec::one() },
        other => other?,
    };
    // The formatting's own steps (comparisons, counted but not refused where they happen) are held to the budget too.
    budget::within(|| { let shown = denominate_value(&out, &d)?; budget::check()?; Ok(shown) })
}
/// Where each bot's metrics take a form token: (bot id, byte offsets into its `metrics`).
pub(crate) type Slots = Vec<(String, Vec<usize>)>;
/// `account` with every form token left empty and where it goes recorded, for figures kept across requests, and the bot
/// sales they were rendered from (None: the account has no sell-only bot, and none were read): kept figures are held
/// to them (`loading::sales_hold`).
pub(crate) fn kept_account(c: &Connection, user_id: i64, market: &dyn MarketData, now: At, locale: &str, prefix: &str) -> Result<(Value, Slots, Option<Sales>), FiguresError> {
    computed(c, user_id, market, now, locale, None, prefix)
}
/// `csrf`: the token, or None to record where it goes.
fn computed(c: &Connection, user_id: i64, market: &dyn MarketData, now: At, locale: &str, csrf: Option<&str>, prefix: &str) -> Result<(Value, Slots, Option<Sales>), FiguresError> {
    budget::within(|| {
        let mut slots = vec![];
        // The bot sales, read once for the account and only when it has a sell-only bot (D-SELL-ONLY-KNOWN-COST 1).
        let read = basis::sales(c, user_id, now.utc())?;
        let sales = read.clone().unwrap_or(Sales::Cold);
        let mut bots = Map::new();
        let mut computed = vec![];
        let user = db::user(c, user_id)?;
        // One rate per quote currency for the whole page (BotsController#index); the account's currency is applied as
        // the figures are shown (`denominate`).
        let mut rates = totals::Rates::default();
        // A bot whose live prices raised (a transient read) is left out, as 2.x's metrics job for that bot raises and is
        // retried: its panels stay loading while every other bot's figures stand. The headline is held back while such a
        // bot has orders (User#global_pnl_snapshot: loading while a traded bot has no figures).
        let mut withheld = vec![];
        let mut raised = vec![];
        // A bot whose stored rows cannot be read (`unreadable`) is left out the same way, and is not retried: a repaired row
        // moves the revision. The first one's reason is the account's when no bot could be read at all.
        let mut refused = None;
        let mut history_cold = vec![];
        // A pair bot's marked chart that raised (2.x: its live figures cached and broadcast, the chart retried): the
        // headline is shown without history.
        let mut marked_raised = vec![];
        let statuses = db::bot_statuses(c, user_id)?;
        // D-CHART-REV: the revision of this record's charts, which their shells carry and their data requests answer with.
        let rev = now.0.div_euclid(1_000_000);
        for (id, class) in db::account_bots(c, user_id)? {
            let (_, kind) = kind_of(class.as_deref());
            if class.as_deref().is_some_and(pair::is_pair) {
                // Bots::DcaSingleAsset::Measurable, which Bots::Signal includes: the walk, the live pass and the marked chart,
                // each saying whether 2.x caches it.
                let walked = match pair::metrics(c, id, now) {
                    Err(e) if unreadable(&e) => { bots.insert(id.to_string(), unreadable_targets(c, id, kind, locale)?); withheld.push(id); refused.get_or_insert(e); continue; }
                    other => other,
                };
                let live = match walked.and_then(|walked| pair::live(c, &walked, market, now)) {
                    Err(FiguresError::Raised(_)) => {
                        bots.insert(id.to_string(), raised_targets(c, id, kind, locale)?);
                        if !db::orders(c, id)?.is_empty() { withheld.push(id); } raised.push(id); continue;
                    }
                    other => other?,
                };
                let (live, cached) = live;
                let marked = match pair::marked_at(&live, market, now) { Err(FiguresError::Raised(_)) => None, other => Some(other?) };
                if marked.is_none() { marked_raised.push(id); }
                let chart_cache = marked.as_ref().is_some_and(|(_, gridded)| *gridded);
                let metrics = holdings::render_pair(c, &live, &sales, user.hide_balances, locale, prefix, now)?;
                let sell = basis::sell_only(&live.subject, true, &sales)?;
                let (pnl, profit) = match sell_only_tile(c, market, &mut rates, &live.subject, sell.as_ref(), user.hide_balances)? {
                    Some(tile) => tile,
                    None => (live.metrics.pnl.clone().filter(|_| !live.metrics.prices_stale), if user.hide_balances { None } else {
                        tile_usd(totals::profit_in_usd(c, market, &mut rates, live.subject.quote.as_deref(), &live.metrics))?
                    }),
                };
                // D3 (3.0, Rust only): a stale pair's chart is not drawn, as a basket's is not: 2.x's broadcast draws it.
                let (chart, series) = match &marked {
                    Some((m, _)) => match received_chart(sell.as_ref(), &m.metrics)? {
                        Some((received, known)) => plot::render(c, &live.subject, &received, &[], user.hide_balances, locale, &user.time_zone, true, Some(known), prefix, rev)?,
                        None => plot::render(c, &live.subject, &m.metrics, &[], user.hide_balances, locale, &user.time_zone, true, None, prefix, rev)?,
                    },
                    None => (plot::NOT_CHARTED.into(), None),
                };
                let sums = sums(c, market, &mut rates, &live.subject, &live.metrics, true, sell.is_none(), user.hide_balances)?;
                let spark = match &marked { Some((m, _)) => spark(&m.metrics.chart, sell.is_none())?, None => None };
                bots.insert(id.to_string(), json!({ "tile": tile(id, kind, pnl.as_ref(), profit.as_ref(), &sums, spark)?, "metrics": metrics, "chart": chart, "series": series, "missing": [],
                    "cached": cached,
                    // The page draws a chart only beside cached figures (@chart_metrics is read only unless @metrics_loading).
                    "chart_cached": cached && chart_cache }));
                if cached && !chart_cache { history_cold.push(id); }
                // User::PnlHistory#marked_metrics (a page's read) takes the candles cache first, and nothing when the prices
                // cache has no labels either: a bot with neither cached is no track there. The live pass reads its chart.
                computed.push(Done { subject: live.subject, live: live.metrics, marked: marked.map(|(m, _)| m.metrics), missing: vec![], read: cached || chart_cache });
                continue;
            }
            let (subject, walked) = match Subject::load(c, id).and_then(|subject| { let walked = walk::metrics(c, &subject, now)?; Ok((subject, walked)) }) {
                Err(e) if unreadable(&e) => { bots.insert(id.to_string(), unreadable_targets(c, id, kind, locale)?); withheld.push(id); refused.get_or_insert(e); continue; }
                other => other?,
            };
            let marked_live = match live::live(c, &subject, &walked, market, now) {
                Err(FiguresError::Raised(_)) => {
                    bots.insert(id.to_string(), raised_targets(c, id, kind, locale)?);
                    if !subject.orders.is_empty() { withheld.push(id); } raised.push(id); continue;
                }
                other => other?,
            };
            let missing = missing(&subject, &marked_live, market)?;
            let (marked, gridded) = chart::marked_at(c, &subject, &marked_live, market, now)?;
            let mut offsets = vec![];
            let mut token = match csrf { None => holdings::Token::Slots(&mut offsets), Some(token) => holdings::Token::Value(token) };
            let metrics = holdings::render(c, &subject, &marked_live, &missing, &sales, user.hide_balances, locale, &mut token, prefix, now)?;
            if !offsets.is_empty() { slots.push((id.to_string(), offsets)); }
            let (rebalance_info, rebalance_drift) = rebalance(c, &subject, &marked_live, locale, now)?;
            // The amount is all a rate was needed for: with balances hidden there is none to convert (BotsController#index).
            let sell = basis::sell_only(&subject, false, &sales)?;
            let (pnl, profit) = match sell_only_tile(c, market, &mut rates, &subject, sell.as_ref(), user.hide_balances)? {
                Some(tile) => tile,
                None => (marked_live.pnl.clone().filter(|_| !marked_live.prices_stale && missing.is_empty()), if user.hide_balances { None } else {
                    tile_usd(totals::profit_in_usd(c, market, &mut rates, subject.quote.as_deref(), &marked_live))?
                }),
            };
            let (chart, series) = match received_chart(sell.as_ref(), &marked)? {
                Some((received, known)) => plot::render(c, &subject, &received, &missing, user.hide_balances, locale, &user.time_zone, false, Some(known), prefix, rev)?,
                None => plot::render(c, &subject, &marked, &missing, user.hide_balances, locale, &user.time_zone, false, None, prefix, rev)?,
            };
            let sums = sums(c, market, &mut rates, &subject, &marked_live, missing.is_empty(), sell.is_none(), user.hide_balances)?;
            let spark = spark(&marked.chart, sell.is_none())?;
            bots.insert(id.to_string(), json!({ "tile": tile(id, kind, pnl.as_ref(), profit.as_ref(), &sums, spark)?, "metrics": metrics, "chart": chart, "series": series, "missing": missing,
                // What 2.x would find in its cache (Measurable#metrics_with_current_prices): stale figures, or ones with no
                // chart point yet, are never written, so its bot page reads them as still loading.
                "cached": !marked_live.prices_stale && !marked_live.chart.labels.is_empty(),
                // And the marked chart (metrics_with_current_prices_and_candles) only once a holding had candles to mark it
                // with (`chart::marked_at`).
                "chart_cached": !marked_live.prices_stale && !marked_live.chart.labels.is_empty() && gridded, "rebalance_drift": rebalance_drift }));
            if let (Some(info), Some(entry)) = (rebalance_info, bots.get_mut(&id.to_string())) { entry["rebalance_info"] = Value::String(info); }
            // User::PnlHistory#marked_metrics: figures cached without a marked chart are a cold track, and one cold track
            // is the whole account's history waiting.
            if !marked_live.prices_stale && !marked_live.chart.labels.is_empty() && !gridded { history_cold.push(id); }
            computed.push(Done { subject, live: marked_live, marked: Some(marked), missing, read: true });
        }
        if let Some(error) = refused.filter(|_| computed.is_empty() && raised.is_empty()) { return Err(error); }
        // One headline per filter of the bot list, over the bots it shows.
        let headline = |scope: Scope| -> Result<Map<String, Value>, FiguresError> {
            let holds = |id: i64| statuses.get(&id).is_some_and(|status| scope.holds(*status));
            let any = |ids: &[i64]| ids.iter().any(|id| holds(*id));
            // A traded bot without figures: no total without it (User#global_pnl_snapshot), and its target stays empty for the
            // next fill's publication.
            if any(&withheld) { return Ok(scope.absent()); }
            let done: Vec<&Done> = computed.iter().filter(|d| holds(d.subject.bot.id)).collect();
            let unavailable = done.iter().any(|d| d.live.prices_stale || !d.missing.is_empty() || d.marked.as_ref().is_some_and(|m| !m.chart_omitted.is_empty()));
            // (marked, as a page reads them)
            let parts = |marked: bool, page: bool| done.iter().map(|d| {
                let figures = if !marked { Some(&d.live) } else if page && !d.read { None } else { d.marked.as_ref() };
                // No marked track: no part of the history, as 2.x skips it.
                totals::Part { bot_id: d.subject.bot.id, quote: d.subject.quote.as_deref(), traded: figures.is_some() && !d.subject.orders.is_empty(), figures: Ok(figures) }
            }).collect::<Vec<_>>();
            let marked_raised = any(&marked_raised);
            let pnl = without_fx(totals::global_pnl(c,market,&mut totals::Rates::default(),&parts(false,false)))?;
            let history = |page: bool| -> Result<_, FiguresError> { if marked_raised { Ok(None) } else { without_fx(totals::pnl_history(c,market,&mut totals::Rates::default(),&parts(true,page)).map(|h|h.result)) } };
            let (history, page_history) = (history(false)?, if done.iter().all(|d| d.read) { None } else { Some(history(true)?) });
            let render = |history: Option<&totals::History>| headline::render(scope.target(),pnl.as_ref(),history,unavailable,user.hide_balances).map(Value::String);
            // The publication is 2.x's live pass (PnlHistory.snapshot(live: true)): its history reads every bot's chart as
            // computed, marked or not. A page reads 2.x's caches: while a bot's marked chart is cold, its headline has no
            // history yet, and the page asks for the live pass (@global_pnl_history_loading).
            let mut out = Map::from_iter([("account".to_string(), render(history.as_ref())?)]);
            if any(&history_cold) && !marked_raised {
                out.insert("account_page".into(), render(None)?);
                out.insert("history_loading".into(), Value::Bool(true));
            }
            // A track the page's read does not have (a pair with nothing cached): its history is the others'.
            else if let Some(page) = page_history.filter(|page| *page != history) { out.insert("account_page".into(), render(page.as_ref())?); }
            Ok(out)
        };
        let all = headline(Scope::All)?;
        let shown = |scope: Scope| statuses.iter().filter(|(_, status)| scope.holds(**status)).map(|(id, _)| *id).collect::<Vec<_>>();
        let mut scopes = Map::new();
        for scope in Scope::FILTERED {
            let ids = shown(scope);
            let entry = if ids.is_empty() { scope.absent() }
                // The same bots as All: its headline, under this scope's target (the first attribute of each).
                else if ids == shown(Scope::All) {
                    all.iter().map(|(key, value)| (key.clone(), value.as_str().map_or_else(|| value.clone(), |html| Value::String(html.replacen(Scope::All.target(), scope.target(), 1))))).collect()
                }
                // Some of the bots just summed again: a budget of its own, so the filters never cost an account its figures.
                else { budget::apart(|| headline(scope))? };
            scopes.insert(scope.name().into(), Value::Object(entry));
        }
        let mut out = json!({"bots": bots});
        if !raised.is_empty() { out["raised"] = json!(raised); }
        // A pair's chart that raised is retried, as 2.x retries its metrics job: these figures last the price's minute.
        if !marked_raised.is_empty() { out["retry"] = Value::Bool(true); }
        // A traded bot without figures: no total without it (User#global_pnl_snapshot), and its target stays empty for the
        // next fill's publication.
        out.as_object_mut().expect("an object").extend(all);
        out["scopes"] = Value::Object(scopes);
        budget::charge(admitted(&out)? as u64,0)?;
        budget::check()?;
        Ok((out, slots, read))
    })
}

/// The rendered account's size, refused past 8 MiB as too large to keep. The charts' series are part of it (`"series"`),
/// so they are counted as their attributes were, and a history too large to keep cannot get in behind a small shell.
fn admitted(out: &Value) -> Result<usize, FiguresError> {
    let bytes = out.to_string().len();
    if bytes > 8 * 1024 * 1024 { return Err(FiguresError::NotComputed(crate::figures::OVER_BUDGET.into())); }
    Ok(bytes)
}

/// The payload boundary for 3b-2b-2: same targets and unsigned stream names as the model broadcasts.
/// This creates payloads only; delivery and the authenticated broadcast routes remain a separate change.
pub fn streams(c:&Connection,user:i64,rendered:&Value)->Result<Vec<(String,String)>,FiguresError>{
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD,Engine};
    let mut out=vec![];
    for (id,class) in db::account_bots(c,user)? {
        let (class,kind)=kind_of(class.as_deref());
        let page=format!("{}:bot_updates",URL_SAFE_NO_PAD.encode(format!("gid://deltabadger/Bots::{class}/{id}")));
        for (part,target,stream) in [("tile",format!("pnl_bots_{kind}_{id}"),format!("user_{user}:bot_updates")),("metrics","metrics".into(),page.clone()),("chart","chart".into(),page.clone()),
                                     // D-REB-DRIFT-LATE: 2.x renders the drift with the page; here it follows on the bot's page stream.
                                     ("rebalance_info","settings-rebalance-info".into(),page)]{
            // D-CHART-LIVE: the chart's shell is morphed, so its controller stays and only asks again (its `rev`).
            if let Some(html)=rendered["bots"][id.to_string()][part].as_str(){out.push((stream,if part=="chart" { crate::web::turbo::morph(&target,html) } else { crate::web::turbo::stream("replace",&target,html) }));}
        }
    }
    // Every filter's headline, each on its own target: a page has the one of the filter it shows.
    for scope in Scope::ALL {
        if let Some(html)=scope.of(rendered)["account"].as_str(){out.push((format!("user_{user}:bot_updates"),crate::web::turbo::stream("replace",scope.target(),html)));}
    }
    Ok(out)
}

#[cfg(test)]
mod admission_tests {
    #[test]
    fn an_account_whose_chart_series_pass_the_cap_is_refused() {
        let series = "1,".repeat(4 * 1024 * 1024 + 1);
        let out = serde_json::json!({ "bots": { "1": { "chart": "<div id=\"chart\"></div>", "series": series } } });
        assert!(matches!(super::admitted(&out), Err(super::FiguresError::NotComputed(reason)) if reason == crate::figures::OVER_BUDGET));
        let out = serde_json::json!({ "bots": { "1": { "chart": "<div id=\"chart\"></div>", "series": "1,".repeat(1024) } } });
        assert!(super::admitted(&out).is_ok());
    }
}
