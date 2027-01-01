//! A bot as the bot list and the bot page read it: the row, what 2.x's model derives from it
//! (Bots::DcaMultiAsset, Bots::DcaIndex and their concerns), and what this build does not render.
//! Page readers share their model with the guarded settings writer in `write`.
pub mod action_params;
pub mod actions;
pub mod liquidation;
pub mod redeploy;
pub mod rebalance;
pub mod v2_orders;
pub mod action_view;
pub mod cancel;
pub mod csv;
pub mod draft;
pub mod index_groups;
pub mod ingredients;
pub mod index_switch;
pub mod live;
pub mod merge;
pub mod split;
pub mod write;
pub mod mcp_input;
pub mod composition;
pub mod create;
pub mod orders;
pub mod page;
pub mod search;
pub mod settings;
pub mod signal;
pub mod signal_write;
pub mod start;
pub mod status;
pub mod unknown_order;
pub mod wash;

use super::format::Num;
use super::WebError;
use crate::codec::parse_time;
use crate::engine::schedule::{self, Checkpoints, Effective, Interval, Unrounded};
use crate::engine::EngineError;
use crate::engine::conditions::{self, Rule, Support};
use crate::enums::{ApiKeyStatus, BotStatus, BOT_WORKING};
use crate::v2::{scale, BigDec};
pub use super::format::{stored, Stored, Unreadable, UNREADABLE};

/// Both numeric bounds and the action validator's history budget use the existing 501 read
/// refusal path. This preserves main's response policy without turning a work bound into a 500.
pub fn unreadable(error: &WebError) -> bool {
    super::format::unreadable(error)
        || matches!(error, WebError::Engine(EngineError::Arithmetic(_)))
        || matches!(error, WebError::Engine(EngineError::Data(reason)) if reason == start::HISTORY_BOUND || reason == "accounting magnitude exceeds 2^53" || reason.contains("timestamp") || reason.contains("Time("))
}
use chrono::{DateTime, Utc};
use rusqlite::types::{FromSql, FromSqlResult, ValueRef};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Map, Value};

/// Bots::DcaMultiAsset::MAX_ASSETS.
pub const MAX_ASSETS: usize = 100;
/// Bots::DcaIndex::MIN_COINS and MAX_COINS.
pub const MIN_COINS: i64 = 2;
pub const MAX_COINS: i64 = 100;
/// The most decimals a ticker may state and still be rendered. The pages round to a ticker's
/// decimals, and the column has no bound of its own. 14 is
/// where the bound is because it is as far as `format::float_round` is 2.x's: past 14 digits MRI
/// rounds a Float through a Rational (float.c, `rb_float_round`), which is not ported. It is inside
/// `v2::MAX_SCALE`, the engine's bound on a rounding scale, and tighter only because the pages
/// round Floats, which the engine never does. Real tickers go past it: MEXC lists two with 15
/// (db/seed_data/tickers/mexc.json), on a venue these pages do not serve yet. On Alpaca, the one
/// venue served, stocks are written with 9 and 2 and crypto with
/// the decimals of the step the venue states, which nothing bounds: an Alpaca ticker past 14 is refused like any
/// other, until the Rational path is ported.
pub const MAX_DECIMALS: i64 = 14;
/// The longest a bot may wait between two orders and still be rendered: a thousand years of
/// 365.2425 days. Smart Intervals stretch the interval by `smart amount / amount`, and 2.x bounds
/// that amount from below only, so a row can state any span. 2.x prints it in words whatever it is
/// (2.x's Time has no last year); the calendar here ends near the year 262,000, and a checkpoint
/// is held as microseconds in an i64, which end near the year 294,000. Nobody waits a thousand years
/// for an order.
pub const MAX_SPAN_SECONDS: f64 = 31_556_952_000.0;
/// The shortest span between two orders of a working bot that is still rendered: one second. 2.x
/// starts no bot whose Smart Intervals leave less than five minutes, but checks that at the start
/// only, and a row can state any amount: zero and a negative one give a span of nothing or less,
/// and one small enough underflows to it. The checkpoints of such a span are not numbers (a
/// quotient by zero), so a working bot below this is refused before any is computed. A bot that is
/// not working has no checkpoint to compute, and 2.x prints its own error under the field.
pub const MIN_SPAN_SECONDS: f64 = 1.0;

pub(crate) fn fill_error(error: crate::figures::FiguresError) -> WebError {
    use crate::figures::FiguresError;
    match error {
        FiguresError::Sqlite(error) => WebError::from(error),
        FiguresError::Data(message) if message == start::HISTORY_BOUND || message.contains("timestamp") => data(message),
        FiguresError::Data(_) | FiguresError::NotComputed(_) | FiguresError::Raised(_) => WebError::from(
            rusqlite::Error::FromSqlConversionFailure(0,rusqlite::types::Type::Null,Box::new(crate::figures::fill::UnreadableFill))),
    }
}

fn data(message: String) -> WebError {
    WebError::Engine(EngineError::Data(message))
}

/// `tickers.base_decimals` and `quote_decimals` as a rounding scale: the only way a precision out
/// of the database reaches a rounding here (`v2::scale`).
struct Scale(u8);

impl FromSql for Scale {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        scale(value.as_i64()?).map(Scale).or_else(super::format::unread)
    }
}

/// ActiveModel::Type::Boolean#cast of a stored value: nil for nothing and for "", false for its
/// list of false spellings, true for anything else. FALSE_VALUES is a Set (matched by `eql?`): it holds the
/// Integer 0, not the Float 0.0, so a stored 0.0 casts to true.
pub fn cast_boolean(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::String(text)) => !["", "0", "f", "F", "false", "FALSE", "off", "OFF"].contains(&text.as_str()),
        Some(Value::Number(number)) => number.as_i64() != Some(0),
        Some(_) => true,
    }
}

/// A text 2.x's `to_f` and `to_d` and this crate read as the same number: digits, with a sign
/// before them and a fraction after them or without. 2.x coerces a setting it reads with either
/// from any text ("0.6abc" is 0.6, "abc" is 0); the port follows it where the two cannot differ
/// and refuses the rest.
fn plain_decimal(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, "0"));
    let all_digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    text.len() <= crate::v2::MAX_INPUT_LEN && all_digits(whole) && all_digits(fraction)
}

/// `allocations[id].to_f`: a weight as a Float, from a number or from a text that is plainly one.
fn weight(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) if plain_decimal(text) => text.parse().ok(),
        _ => None,
    }
}

#[derive(Clone, Debug)]
pub struct Asset {
    pub id: i64,
    pub symbol: Option<String>,
    pub name: Option<String>,
    pub color: Option<String>,
    pub category: Option<String>,
    pub external_id: String,
    pub market_cap: Option<i64>,
}

impl Asset {
    const COLUMNS: &'static str = "id, symbol, name, color, category, external_id, market_cap";

    fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<Asset> {
        Ok(Asset { id: r.get(0)?, symbol: r.get(1)?, name: r.get(2)?, color: r.get(3)?, category: r.get(4)?, external_id: r.get(5)?, market_cap: r.get(6)? })
    }

    pub fn find(c: &Connection, id: i64) -> Result<Option<Asset>, WebError> {
        Ok(c.query_row(&format!("SELECT {} FROM assets WHERE id = ?1", Self::COLUMNS), [id], Self::read).optional()?)
    }

    pub fn find_by_external_id(c: &Connection, external_id: &str) -> Result<Option<Asset>, WebError> {
        Ok(c.query_row(&format!("SELECT {} FROM assets WHERE external_id = ?1 ORDER BY id LIMIT 1", Self::COLUMNS), [external_id], Self::read).optional()?)
    }

    pub fn symbol(&self) -> &str {
        self.symbol.as_deref().unwrap_or("")
    }
}

#[derive(Clone, Debug)]
pub struct Ticker {
    pub id: i64,
    pub exchange_id: i64,
    /// The venue's own spelling of the base.
    pub base: String,
    pub base_asset_id: i64,
    pub quote_asset_id: i64,
    pub base_decimals: u8,
    pub quote_decimals: u8,
    pub minimum_quote_size: BigDec,
    pub available: bool,
    pub trading_enabled: bool,
    pub base_symbol: Option<String>,
    pub quote_symbol: Option<String>,
}

impl Ticker {
    const SELECT: &'static str = "SELECT t.id, t.exchange_id, t.base, t.base_asset_id, t.quote_asset_id, t.base_decimals, t.quote_decimals, \
                                  t.minimum_quote_size, t.available, t.trading_enabled, b.symbol, q.symbol \
                                  FROM tickers t LEFT JOIN assets b ON b.id = t.base_asset_id LEFT JOIN assets q ON q.id = t.quote_asset_id";

    fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<Ticker> {
        Ok(Ticker {
            id: r.get(0)?, exchange_id: r.get(1)?, base: r.get(2)?, base_asset_id: r.get(3)?, quote_asset_id: r.get(4)?, base_decimals: r.get::<_, Scale>(5)?.0,
            quote_decimals: r.get::<_, Scale>(6)?.0, minimum_quote_size: r.get::<_, Stored>(7)?.0.unwrap_or_else(BigDec::zero),
            // Ticker#available? on a NULL column is false.
            available: r.get::<_, Option<bool>>(8)?.unwrap_or(false), trading_enabled: r.get::<_, Option<bool>>(9)?.unwrap_or(false),
            base_symbol: r.get(10)?, quote_symbol: r.get(11)?,
        })
    }

    fn all(c: &Connection, condition: &str, values: &[&dyn rusqlite::ToSql]) -> Result<Vec<Ticker>, WebError> {
        let mut statement = c.prepare(&format!("{} WHERE {condition} ORDER BY t.id", Self::SELECT))?;
        let rows = statement.query_map(values, Self::read)?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn tradable(&self) -> bool {
        self.available && self.trading_enabled
    }
}

#[derive(Clone, Debug)]
pub struct Exchange {
    pub id: i64,
    pub name: String,
    /// `exchanges.type`: Exchanges::Alpaca.
    pub class: String,
    pub maker_fee: Option<String>,
    /// The number its account shows in its name (#710 slice 6, `identity::Label`): None while the exchange has one live account.
    pub number: Option<i64>,
}

impl Exchange {
    /// The name of the account this is read for (`identity::Label`).
    pub fn label(&self) -> crate::identity::Label { crate::identity::Label { name: self.name.clone(), number: self.number } }
    /// Exchange#name_id: `self.class.name.demodulize.underscore` ("alpaca", "binance_us").
    pub fn name_id(&self) -> String {
        let name = self.class.rsplit("::").next().unwrap_or(&self.class);
        let mut out = String::new();
        for (index, c) in name.chars().enumerate() {
            if c.is_ascii_uppercase() && index > 0 { out.push('_'); }
            out.push(c.to_ascii_lowercase());
        }
        out
    }

    /// Exchange::RETIRED_TYPES.
    pub fn retired(&self) -> bool {
        retired_type(&self.class)
    }
}

/// A `bot_index_assets` row: a member of the composition, or one that left it.
#[derive(Clone, Debug)]
pub struct Membership {
    pub asset: Asset,
    pub ticker: Option<Ticker>,
    pub target_allocation: Option<BigDec>,
    pub in_index: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Bots::DcaMultiAsset: a basket of one or more assets at the user's weights.
    Basket,
    /// Bots::DcaIndex.
    Index,
    /// Bots::Signal: one pair, traded by its webhook rules and by orders through the API (plan 8).
    Signal,
}

impl Kind {
    /// The kind of a `bots.type`: an index, a signal bot, else a basket (Bots::DcaMultiAsset and the legacy DcaSingleAsset).
    pub fn of(class: &str) -> Kind {
        match class { "Bots::DcaIndex" => Kind::Index, crate::engine::model::SIGNAL_TYPE => Kind::Signal, _ => Kind::Basket }
    }
}

/// `settings.index_groups` is a JSON array (engine `Bot::stored_groups`, by the stored spelling, no decode).
pub fn stored_groups(settings: &Map<String, Value>) -> bool { settings.get("index_groups").is_some_and(Value::is_array) }

/// PLAN index-as-ingredient slice 4a: the element of a basket stored with one index group at weight 1.0 and no assets (engine
/// `Composition::lone_group`), the content an index bot converts into; None for anything else.
pub fn lone_group_of(settings: &Map<String, Value>) -> Option<Map<String, Value>> {
    if !stored_groups(settings) { return None; }
    crate::engine::composition::Composition::of("Bots::DcaMultiAsset", Some(settings))?.lone_group()?;
    settings.get("index_groups")?.as_array()?.iter().find_map(|g| g.as_object().cloned())
}

/// The class REST and MCP answer for a bot (PLAN index-as-ingredient slice 4a): a basket stored as one index group is the
/// index bot it was (`Bots::DcaIndex`), so the external contract does not move until slice 7 adds ingredients.
pub fn api_type(class: String, settings: &Value) -> String {
    if class == "Bots::DcaMultiAsset" && settings.as_object().and_then(lone_group_of).is_some() { "Bots::DcaIndex".into() } else { class }
}

/// The `indices` row an index bot follows (Bots::DcaIndex#current_index), as far as the page reads it.
#[derive(Clone, Debug, Default)]
pub struct IndexRow {
    pub source: Option<String>,
    pub top_coins: Vec<String>,
    pub weights: Map<String, Value>,
    /// The provider whose ranking selected the row (engine::index::ranked_row), None for the fallback lookup.
    pub ranked_by: Option<String>,
}

/// The last order of a bot (`bot.transactions.last`), for the status bar of a retrying bot.
#[derive(Clone, Debug)]
pub struct LastOrder {
    pub failed: bool,
    pub error_messages: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Bot {
    pub id: i64,
    pub kind: Kind,
    pub status: BotStatus,
    pub label: String,
    pub exchange: Exchange,
    pub settings: Map<String, Value>,
    pub transient: Map<String, Value>,
    pub started_at: Option<DateTime<Utc>>,
    pub stop_message_key: Option<String>,
    pub quote_asset: Option<Asset>,
    /// A basket's members in the order of its `allocations` (Bots::DcaMultiAsset::Allocatable#base_assets).
    pub base_assets: Vec<Asset>,
    /// Every `bot_index_assets` row, in id order.
    pub memberships: Vec<Membership>,
    /// `bot.tickers` (each type's set_tickers): what the bot can price and trade here.
    pub tickers: Vec<Ticker>,
    /// The status of the user's trading key on this exchange; `None` without one (2.x then builds a pending key).
    pub api_key: Option<i64>,
    pub index: Option<IndexRow>,
    pub last_order: Option<LastOrder>,
    /// `bot.transactions.any?`, `.waiting.exists?`, `.regular.waiting.exists?`, `.submitted.exists?`.
    pub has_orders: bool,
    pub has_waiting_orders: bool,
    pub has_regular_waiting_orders: bool,
    /// D-PENDING-MARKET-SETTING: a market order the venue has not finished (orders::PENDING_MARKET).
    pub has_pending_market_orders: bool,
    pub has_submitted_orders: bool,
    /// Stored without a name: `label` is the generated one, in memory only (Automation::Labelable#ensure_label_exists).
    /// A save writes it only when it is submitted on purpose.
    pub label_unsaved: bool,
    /// What a reader gives a key the row leaves nil or blank, never saved: 2.x's sell-side readers while selling (2.x never
    /// persists them), and an index bot's rule defaults (`draft::index_defaults`: it persists only the subject).
    pub reads: Map<String, Value>,
    /// A signal bot's rules (`bot.bot_signals`), in id order; none for any other type.
    pub signals: Vec<signal::Rule>,
    /// PLAN index-as-ingredient slice 5: each group's display name, in stored order, for a grouped basket that is not one
    /// lone group (titles); empty for every other bot.
    pub group_names: Vec<String>,
}

/// What a setting the pages read may be stored as. 2.x validates each on every save, so a row a
/// form wrote always fits; a row something else wrote may not, and 2.x then prints what its own
/// reader makes of it. This build reads the stored shape and nothing else: an absent or null
/// setting takes 2.x's default, and any other shape is refused, never read as a default or as zero.
enum Shape {
    /// A JSON number.
    Number,
    /// A JSON number from 0 to 1.
    Share,
    /// `true` or `false`: 2.x validates every switch as exactly one of the two.
    Flag,
    /// `missed_quote_amount`, which 2.x reads with `to_d` and validates as not negative: a number, or a decimal text within `v2::BigDec`'s bounds.
    Carry,
    /// A JSON number without a fraction.
    Integer,
    /// A JSON string.
    Text,
    /// A JSON string that is one of these.
    OneOf(&'static [&'static str]),
    /// A ticker's id: an integer, or the digits of one (2.x looks it up either way).
    Id,
    /// A time as 2.x writes one into a JSON column (`Time#as_json`), or the empty text 2.x reads as none.
    Time,
    /// `rebalance_threshold`, which 2.x reads with `presence&.to_d` and validates as above 0 and at most 1: such a number, a text that is plainly one, or nothing (false, a blank text).
    Threshold,
}

const TIMINGS: &[&str] = &["while", "after"];
const SIDES: &[&str] = &["above", "below"];
const BUY_ACTIONS: &[&str] = &["pause", "start_selling"];
const SELL_ACTIONS: &[&str] = &["pause", "start_buying"];
const INTERVALS: &[&str] = &["hour", "day", "week", "month"];
const TIMEFRAMES: &[&str] = &["one_hour", "four_hours", "one_day", "three_days", "one_week", "one_month"];

/// Every setting the two pages read, or 2.x validates when it is asked whether the bot may start,
/// beyond the few `refusal` checks by hand; for both bot types (a type that has no such setting has
/// no such key). Compared with every `validates` of the two classes and their concerns that runs in
/// the default or the `:start` context, and with every attribute the templates read. The two switches
/// 2.x reads by a boolean cast and does not validate (`start_time_enabled`, `hold_all`) are read
/// the same way here, whatever is stored.
const SETTINGS: &[(&str, Shape)] = &[
    ("smart_intervaled", Shape::Flag), ("limit_ordered", Shape::Flag), ("quote_amount_limited", Shape::Flag), ("price_limited", Shape::Flag),
    ("price_drop_limited", Shape::Flag), ("moving_average_limited", Shape::Flag), ("indicator_limited", Shape::Flag),
    ("weighting", Shape::OneOf(&["manual", "market_cap"])), ("direction", Shape::OneOf(&["buying", "selling"])),
    ("indicator_limit_in_indicator", Shape::OneOf(&["rsi"])),
    ("start_at", Shape::Text), ("start_time_of_day", Shape::Text), ("rebalance_threshold", Shape::Threshold),
    ("quote_amount_limit", Shape::Number),
    ("price_limit", Shape::Number), ("price_limit_range_lower_bound", Shape::Number), ("price_limit_range_upper_bound", Shape::Number),
    ("price_limit_timing_condition", Shape::OneOf(TIMINGS)), ("price_limit_value_condition", Shape::OneOf(&["above", "below", "between"])),
    ("price_limit_action", Shape::OneOf(BUY_ACTIONS)), ("price_limit_in_ticker_id", Shape::Id),
    ("price_drop_limit", Shape::Number), ("price_drop_limit_time_window_condition", Shape::OneOf(&["ath", "twenty_four_hours"])),
    ("price_drop_limit_action", Shape::OneOf(BUY_ACTIONS)), ("price_drop_limit_in_ticker_id", Shape::Id),
    ("moving_average_limit_timing_condition", Shape::OneOf(TIMINGS)), ("moving_average_limit_value_condition", Shape::OneOf(SIDES)),
    ("moving_average_limit_in_ma_type", Shape::OneOf(&["sma", "ema"])), ("moving_average_limit_in_timeframe", Shape::OneOf(TIMEFRAMES)),
    ("moving_average_limit_in_period", Shape::Integer), ("moving_average_limit_action", Shape::OneOf(BUY_ACTIONS)), ("moving_average_limit_in_ticker_id", Shape::Id),
    ("indicator_limit", Shape::Number), ("indicator_limit_timing_condition", Shape::OneOf(TIMINGS)), ("indicator_limit_value_condition", Shape::OneOf(SIDES)),
    ("indicator_limit_in_timeframe", Shape::OneOf(TIMEFRAMES)), ("indicator_limit_action", Shape::OneOf(BUY_ACTIONS)), ("indicator_limit_in_ticker_id", Shape::Id),
    ("index_type", Shape::OneOf(&["top", "category"])), ("index_category_id", Shape::Text), ("index_name", Shape::Text), ("num_coins", Shape::Integer),
    ("allocation_flattening", Shape::Share),
    // Bot::Reversible and each condition's sell-side mirror.
    ("sell_denomination", Shape::OneOf(&["base", "quote"])), ("sell_interval", Shape::OneOf(INTERVALS)), ("sell_amount", Shape::Number), ("sell_quote_amount", Shape::Number),
    ("smart_interval_base_amount", Shape::Number), ("base_amount_limited", Shape::Flag), ("base_amount_limit", Shape::Number),
    ("sell_price_limited", Shape::Flag), ("sell_price_drop_limited", Shape::Flag), ("sell_moving_average_limited", Shape::Flag), ("sell_indicator_limited", Shape::Flag),
    ("sell_price_limit", Shape::Number), ("sell_price_limit_range_lower_bound", Shape::Number), ("sell_price_limit_range_upper_bound", Shape::Number),
    ("sell_price_limit_timing_condition", Shape::OneOf(TIMINGS)), ("sell_price_limit_value_condition", Shape::OneOf(&["above", "below", "between"])),
    ("sell_price_limit_action", Shape::OneOf(SELL_ACTIONS)), ("sell_price_limit_in_ticker_id", Shape::Id),
    ("sell_price_drop_limit", Shape::Number), ("sell_price_drop_limit_time_window_condition", Shape::OneOf(&["ath", "twenty_four_hours", "seven_days"])),
    ("sell_price_drop_limit_action", Shape::OneOf(SELL_ACTIONS)), ("sell_price_drop_limit_in_ticker_id", Shape::Id),
    ("sell_moving_average_limit_timing_condition", Shape::OneOf(TIMINGS)), ("sell_moving_average_limit_value_condition", Shape::OneOf(SIDES)),
    ("sell_moving_average_limit_in_ma_type", Shape::OneOf(&["sma", "ema"])), ("sell_moving_average_limit_in_timeframe", Shape::OneOf(TIMEFRAMES)),
    ("sell_moving_average_limit_in_period", Shape::Integer), ("sell_moving_average_limit_action", Shape::OneOf(SELL_ACTIONS)), ("sell_moving_average_limit_in_ticker_id", Shape::Id),
    ("sell_indicator_limit", Shape::Number), ("sell_indicator_limit_timing_condition", Shape::OneOf(TIMINGS)), ("sell_indicator_limit_value_condition", Shape::OneOf(SIDES)),
    ("sell_indicator_limit_in_indicator", Shape::OneOf(&["rsi"])),
    ("sell_indicator_limit_in_timeframe", Shape::OneOf(TIMEFRAMES)), ("sell_indicator_limit_action", Shape::OneOf(SELL_ACTIONS)), ("sell_indicator_limit_in_ticker_id", Shape::Id),
];
/// And of `transient_data`: the two times the pages read, and the carry 2.x validates.
const TRANSIENT: &[(&str, Shape)] = &[("last_action_job_at", Shape::Time), ("quote_amount_limit_enabled_at", Shape::Time), ("base_amount_limit_enabled_at", Shape::Time), ("missed_quote_amount", Shape::Carry)];

/// The number a text that is plainly a decimal states, as a Float.
fn plain(text: &str) -> Option<f64> {
    if plain_decimal(text) { text.parse().ok() } else { None }
}

/// What 2.x validates only while a rule is switched on (`if: :price_limited?` and its like): a
/// row may hold anything there while the rule is off, and 2.x renders it; switched on, a value
/// outside the range is an error under its field, which this build does not print, so it refuses.
fn ranges_hold(settings: &Value) -> bool {
    let on = |key: &str| settings.get(key) == Some(&Value::Bool(true));
    let number = |key: &str| settings.get(key).and_then(Value::as_f64);
    let not_negative = |key: &&str| number(key).is_none_or(|n| n >= 0.0);
    (!on("price_limited") || ["price_limit", "price_limit_range_lower_bound", "price_limit_range_upper_bound"].iter().all(not_negative))
        && (!on("price_drop_limited") || number("price_drop_limit").is_none_or(|share| (0.0..=1.0).contains(&share)))
        && (!on("moving_average_limited") || settings.get("moving_average_limit_in_period").and_then(Value::as_i64).is_none_or(|period| period > 0))
}

fn fits(value: &Value, shape: &Shape) -> bool {
    match shape {
        Shape::Number => value.is_number(),
        Shape::Share => value.as_f64().is_some_and(|share| (0.0..=1.0).contains(&share)),
        Shape::Flag => value.is_boolean(),
        // 2.x writes the carry as a BigDecimal, which a JSON column holds as its text ("9999999999999999999999999999900.0"
        // after a budget of 1e31): any text `v2::BigDec` reads within its bounds, not negative.
        Shape::Carry => match value {
            Value::Number(number) => number.as_f64().is_some_and(|carry| carry >= 0.0),
            Value::String(text) => text.is_empty() || BigDec::parse(text).is_ok_and(|carry| carry >= BigDec::zero()),
            _ => false,
        },
        Shape::Integer => value.as_i64().is_some(),
        Shape::Text => value.is_string(),
        Shape::OneOf(words) => value.as_str().is_some_and(|text| words.contains(&text)),
        Shape::Id => value.as_i64().is_some() || value.as_str().is_some_and(|text| !text.is_empty() && text.len() <= 18 && text.bytes().all(|b| b.is_ascii_digit())),
        Shape::Time => value.as_str().is_some_and(|text| parse_time(text).is_ok()),
        Shape::Threshold => match value {
            Value::Bool(false) => true,
            Value::Number(number) => number.as_f64().is_some_and(|share| share > 0.0 && share <= 1.0),
            Value::String(text) => text.trim().is_empty() || plain(text).is_some_and(|share| share > 0.0 && share <= 1.0),
            _ => false,
        },
    }
}

fn shaped(values: &Value, shapes: &[(&str, Shape)]) -> bool {
    shapes.iter().all(|(key, shape)| values.get(key).is_none_or(|value| value.is_null() || fits(value, shape)))
}

/// A basket's `allocations` as the pages can read them: asset ids as 2.x writes them (`"12"`,
/// never `"012"` or `"12abc"`, which `to_i` would still read) and weights that are numbers or
/// plainly numbers. `base_asset_ids`, which a bot the wizard has not finished carries instead, are integers.
fn members_shaped(settings: &Value) -> bool {
    let id = |key: &String| key.parse::<i64>().is_ok_and(|id| id > 0 && id.to_string() == *key);
    match settings.get("allocations") {
        Some(Value::Object(weights)) if !weights.is_empty() => weights.iter().all(|(key, value)| id(key) && weight(value).is_some()),
        Some(Value::Object(_)) => settings.get("base_asset_ids").is_none_or(|ids| ids.is_null() || ids.as_array().is_some_and(|ids| ids.iter().all(|id| id.as_i64().is_some()))),
        _ => false,
    }
}

/// Which request asks: the feed answers many times for one page, and so is not made to walk a
/// bot's whole history each time.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum For { Page, Feed, FiguresPage, Settings }

/// Why a bot's pages are not served by this build. 2.x serves each of these; porting what
/// a line names removes it.
pub fn refusal(c: &Connection, bot_id: i64, provider_is_deltabadger: bool, asked: For) -> Result<Option<&'static str>, WebError> {
    let row = c.query_row("SELECT b.type, e.type, b.settings, b.transient_data FROM bots b LEFT JOIN exchanges e ON e.id = b.exchange_id WHERE b.id = ?1",
                          [bot_id], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))?;
    let (class, exchange, settings, transient) = row;
    let settings: Value = serde_json::from_str(&settings).unwrap_or(Value::Null);
    let transient: Value = serde_json::from_str(&transient).unwrap_or(Value::Null);
    let class = class.unwrap_or_default();
    if class == crate::engine::model::SIGNAL_TYPE { return signal::refusal(c, bot_id, exchange.as_deref(), &settings, &transient); }
    if class != "Bots::DcaMultiAsset" && class != "Bots::DcaIndex" { return Ok(Some("a bot of a type this build does not render")); }
    // The venues and classes the engine runs: one rule for both.
    let selling = settings.get("direction").and_then(Value::as_str) == Some("selling");
    if let Some(why) = crate::engine::eligibility::admission(exchange.as_deref(), class == "Bots::DcaIndex", selling) { return Ok(Some(why)); }
    // What the wizard always stores and no concern has a default for. Every other setting a row may
    // lack is given the value 2.x gives it on load (`Bot::fill_defaults`).
    let needed: &[&str] = if class == "Bots::DcaIndex" { &["quote_asset_id", "interval", "index_type"] } else { &["quote_asset_id", "interval", "allocations"] };
    if needed.iter().any(|key| settings.get(key).is_none_or(Value::is_null)) { return Ok(Some("settings the wizard always stores are missing")); }
    // Shapes 2.x's readers would coerce or trip over, each in its own way: read as stored, or not at all.
    let members = class == "Bots::DcaIndex" || members_shaped(&settings);
    if settings.get("quote_asset_id").and_then(Value::as_i64).is_none() || !members || !shaped(&settings, SETTINGS) || !shaped(&transient, TRANSIENT) || !ranges_hold(&settings) {
        return Ok(Some("a setting stored in a shape this build does not read"));
    }
    crate::engine::accounting::validate_stored_amounts(&settings, &transient)?;
    // Shapes no form saves. 2.x would print each as an error under its field; nothing can have stored them but a migration.
    let positive = |key: &str| settings.get(key).and_then(Value::as_f64).is_some_and(|number| number > 0.0);
    // `||=` in 2.x: a setting that is absent, null or false takes its default.
    let defaulted = |key: &str| matches!(settings.get(key), None | Some(Value::Null | Value::Bool(false)));
    let mode_known = settings.get("start_time_mode").is_none_or(|mode| mode.is_null() || mode.as_str().is_some_and(|mode| mode.is_empty() || start::MODES.contains(&mode)));
    let smart_ok = defaulted("smart_interval_quote_amount") || settings.get("smart_interval_quote_amount").is_some_and(Value::is_number);
    let distance_ok = defaulted("limit_order_pcnt_distance") || settings.get("limit_order_pcnt_distance").and_then(Value::as_f64).is_some_and(|share| (0.0..=1.0).contains(&share));
    let interval_ok = matches!(settings.get("interval").and_then(Value::as_str), Some("hour" | "day" | "week" | "month"));
    if !positive("quote_amount") || !interval_ok || !mode_known || !smart_ok || !distance_ok { return Ok(Some("settings no form would have saved")); }
    // A rebalance in progress is drawn in any phase (3.0 plan A3): the page locks what it locks (the venue menu, the
    // composition, the Redeploy offer). A pending state stored in a shape the engine cannot read is still an error.
    crate::engine::rebalance::pending(&transient)?;
    // On the deltabadger provider as before; else the engine's own rule (eligibility::index_data): a CoinGecko key.
    if class == "Bots::DcaIndex" && !provider_is_deltabadger && !crate::engine::eligibility::index_data(c)? {
        return Ok(Some("an index bot whose market data comes from CoinGecko"));
    }
    // Every ticker the pages may round by: the venue's, and those the bot's memberships name.
    let unbounded: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM tickers t WHERE (t.exchange_id = (SELECT exchange_id FROM bots WHERE id = ?1) OR t.id IN (SELECT ticker_id FROM bot_index_assets WHERE bot_id = ?1)) \
         AND (t.base_decimals NOT BETWEEN 0 AND ?2 OR t.quote_decimals NOT BETWEEN 0 AND ?2))", (bot_id, MAX_DECIMALS), |r| r.get(0))?;
    if unbounded { return Ok(Some("a ticker with more decimals than this build rounds to")); }
    // A LIQUIDATION, REDEPLOY or REBALANCE row the engine does not read (engine::eligibility::unread_special_rows, the rule its
    // guard applies) is refused here too; one it reads is served, and the guard's own refusals stand at the start. The feed does
    // not ask: 2.x picks its ten rows first, and its rows read no figure. Neither does a figures page: the figures read the walk.
    if matches!(asked, For::Page | For::Settings)
        && !crate::engine::eligibility::unread_special_rows(c, &crate::engine::model::load_bot(c, bot_id)?)?.is_empty() {
        return Ok(Some(UNREAD_ORDERS));
    }
    // A sale realises a profit or loss, which a bot page shows beside its two figures (bots/composition/_metrics): only the
    // metrics walk knows it, and a page without figures does not run it. The forms read no figure.
    if asked == For::Page && c.query_row("SELECT EXISTS(SELECT 1 FROM transactions WHERE bot_id = ?1 AND side IS NOT 0)", [bot_id], |r| r.get(0))? {
        return Ok(Some(REALISED_WITHOUT_FIGURES));
    }
    // The rebalance rule's drift readout (bots/settings/_rebalance_info) is read from the figures: a page without them cannot
    // say it once the bot holds something. The rule is shown on every index and on a basket of several assets that buys.
    let rule_shown = class == "Bots::DcaIndex" || (!selling && settings.as_object().map_or(0, |s| allocation_ids(s).len()) != 1);
    if asked == For::Page && rule_shown && cast_boolean(settings.get("rebalance_enabled"))
        && c.query_row("SELECT EXISTS(SELECT 1 FROM transactions WHERE bot_id = ?1 AND status = 0)", [bot_id], |r| r.get(0))? {
        return Ok(Some(REBALANCE_WITHOUT_FIGURES));
    }
    Ok(None)
}

/// Bot#sell_capable? without the holdings: a basket that sells, or one a condition would flip to selling (`armed_to_start_selling?`).
/// Bot::Rebalanceable#rebalance_enabled? counts too: both composition types include it, and a rebalance sells.
pub(super) fn sell_capable(class: &str, settings: &Value) -> bool {
    (matches!(class, "Bots::DcaMultiAsset" | "Bots::DcaIndex") && cast_boolean(settings.get("rebalance_enabled")))
    || class == "Bots::DcaMultiAsset" && selling_or_armed(settings)
}

/// A basket's `selling? || armed_to_start_selling?` (Bot::Reversible).
pub fn selling_or_armed(settings: &Value) -> bool {
    settings.get("direction").and_then(Value::as_str) == Some("selling")
        || settings.as_object().is_some_and(|s| s.iter().any(|(key, value)| value.as_str() == Some("start_selling")
            && key.strip_suffix("_limit_action").is_some_and(|rule| cast_boolean(s.get(&format!("{rule}_limited"))))))
}

/// The reason a bot with special rows the engine does not read is refused (engine::eligibility::unread_special_rows).
pub const UNREAD_ORDERS: &str = "orders this build does not read yet";
/// The reason a page without figures refuses a bot that has sold.
pub const REALISED_WITHOUT_FIGURES: &str = "a realised profit or loss on a page without figures";
/// The reason a page without figures refuses a bot whose rebalance rule reads a drift from them.
pub const REBALANCE_WITHOUT_FIGURES: &str = "a rebalance drift on a page without figures";

fn object(text: &str, what: &str) -> Result<Map<String, Value>, WebError> {
    match serde_json::from_str(text) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(data(format!("{what} is not a JSON object"))),
    }
}

impl Bot {
    /// The user's bot with this id, deleted ones included (`current_user.bots.find`). Call `refusal` first, and `unrendered` on what this returns.
    /// The feed reads none of the four facts about the bot's orders, each of which may walk the whole history, and is not given them.
    /// `locale` names a bot stored without a label, as the request's I18n would.
    pub fn find(c: &Connection, user_id: i64, id: i64, asked: For, locale: &str) -> Result<Option<Bot>, WebError> {
        let row = c.query_row(
            "SELECT id, type, status, label, exchange_id, settings, transient_data, started_at, stop_message_key FROM bots WHERE id = ?1 AND user_id = ?2", [id, user_id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, Option<i64>>(4)?,
                    r.get::<_, String>(5)?, r.get::<_, String>(6)?, r.get::<_, Option<String>>(7)?, r.get::<_, Option<String>>(8)?))).optional()?;
        let Some((id, class, status, label, exchange_id, settings, transient, started_at, stop_message_key)) = row else { return Ok(None) };
        let kind = Kind::of(class.as_deref().unwrap_or_default());
        let status = BotStatus::from_i64(status).ok_or_else(|| data(format!("bot {id}: status {status}")))?;
        let (settings, transient) = (object(&settings, "bots.settings")?, object(&transient, "bots.transient_data")?);
        crate::codec::validate_bot_times(&Value::Object(settings.clone()), &Value::Object(transient.clone())).map_err(|e|data(format!("{e:?}")))?;
        let changed:Option<String>=c.query_row("SELECT settings_changed_at FROM bots WHERE id=?1",[id],|r|r.get(0))?;
        changed.as_deref().map(parse_time).transpose().map_err(|e|data(format!("{e:?}")))?;
        // Named by the bot's account (#710 slice 6).
        let exchange = crate::identity::with_bot_account("b", |account| c.query_row(&format!("SELECT e.id, e.name, e.type, e.maker_fee, {} FROM exchanges e, bots b WHERE e.id = ?1 AND b.id = ?2",
                                                                                     crate::identity::label_number_sql(account)), [exchange_id, Some(id)], |r| {
            Ok(Exchange { id: r.get(0)?, name: r.get::<_, Option<String>>(1)?.unwrap_or_default(), class: r.get::<_, Option<String>>(2)?.unwrap_or_default(), maker_fee: r.get(3)?, number: r.get(4)? })
        }).optional())?.ok_or_else(|| data(format!("bot {id} has no exchange")))?;
        if asked != For::Feed { crate::figures::fill::validate_row_times(c,id).map_err(fill_error)?; }
        let started_at = started_at.map(|text| parse_time(&text).map_err(|e| data(format!("bot {id}: started_at {e:?}")))).transpose()?;
        let quote_asset_id = settings.get("quote_asset_id").and_then(Value::as_i64);
        let quote_asset = match quote_asset_id { Some(asset_id) => Asset::find(c, asset_id)?, None => None };

        let mut memberships = vec![];
        // A bounded set, in id order (D-LOAD-EXITED-ROWS): the named assets' rows, the 1000 heaviest current members and the
        // newest 1000 exited ones. Holdings come from orders, never from these rows.
        let mut statement = c.prepare("SELECT asset_id, ticker_id, target_allocation, in_index FROM bot_index_assets WHERE bot_id = ?1 AND id IN ( \
            SELECT id FROM (SELECT id FROM bot_index_assets WHERE bot_id = ?1 AND in_index = 1 ORDER BY CAST(target_allocation AS REAL) DESC, id LIMIT 1000) \
            UNION SELECT id FROM (SELECT id FROM bot_index_assets WHERE bot_id = ?1 AND in_index IS NOT 1 ORDER BY exited_at DESC, id DESC LIMIT 1000) \
            UNION SELECT id FROM bot_index_assets WHERE bot_id = ?1 AND asset_id IN (SELECT value FROM json_each(?2))) ORDER BY id")?;
        let named = serde_json::to_string(&allocation_ids(&settings)).map_err(|e| data(format!("bot {id}: {e}")))?;
        let rows = statement.query_map(rusqlite::params![id, named], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Stored>(2)?.0, r.get::<_, Option<bool>>(3)?.unwrap_or(false)))
        })?.collect::<Result<Vec<_>, _>>()?;
        for (asset_id, ticker_id, target_allocation, in_index) in rows {
            let Some(asset) = Asset::find(c, asset_id)? else { continue };
            let ticker = Ticker::all(c, "t.id = ?1", &[&ticker_id])?.into_iter().next();
            memberships.push(Membership { asset, ticker, target_allocation, in_index });
        }

        let mut base_assets = vec![];
        if kind == Kind::Basket {
            for asset_id in allocation_ids(&settings) {
                if let Some(asset) = Asset::find(c, asset_id)? { base_assets.push(asset); }
            }
        }
        // Bots::Signal#base_asset: its one pair's base.
        if kind == Kind::Signal {
            if let Some(asset) = settings.get("base_asset_id").and_then(Value::as_i64).map(|id| Asset::find(c, id)).transpose()?.flatten() { base_assets.push(asset); }
        }
        // set_tickers: available, trading-enabled tickers of this venue in the quote; a basket's are
        // further narrowed to every asset that is or ever was in its composition. Each by the venue's index: the quote's
        // holds every venue's listings in it (`+`), and a basket's assets, as literals, take the (venue, base, quote) one.
        let tradable = "t.available = 1 AND t.trading_enabled = 1 AND t.exchange_id = ?1";
        // PLAN index-as-ingredient §5: a basket stored with index groups reads the universe, as an index bot does.
        let grouped = kind == Kind::Basket && stored_groups(&settings);
        let tickers = match kind {
            _ if grouped => Ticker::all(c, &format!("{tradable} AND +t.quote_asset_id IS ?2"), &[&exchange.id, &quote_asset_id])?,
            Kind::Index => Ticker::all(c, &format!("{tradable} AND +t.quote_asset_id IS ?2"), &[&exchange.id, &quote_asset_id])?,
            // Bot::AssetConfigurable#set_tickers: the venue's listings of the pair, whatever their state.
            Kind::Signal => Ticker::all(c, "t.exchange_id = ?1 AND t.base_asset_id IS ?2 AND t.quote_asset_id IS ?3",
                                        &[&exchange.id, &settings.get("base_asset_id").and_then(Value::as_i64), &quote_asset_id])?,
            Kind::Basket => {
                let known: std::collections::BTreeSet<i64> = allocation_ids(&settings).into_iter().chain(memberships.iter().map(|m| m.asset.id)).collect();
                let known = known.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
                if known.is_empty() { vec![] } else { Ticker::all(c, &format!("{tradable} AND t.quote_asset_id IS ?2 AND t.base_asset_id IN ({known})"), &[&exchange.id, &quote_asset_id])? }
            }
        };
        let api_key = c.query_row(&format!("SELECT status FROM api_keys k WHERE {} AND key_type = 0 ORDER BY id LIMIT 1", crate::identity::bot_keys(c, id, "k")?), [], |r| r.get(0)).optional()?;
        let index = if kind == Kind::Index { index_row(c, &settings)? }
                    else if let Some(group) = (kind == Kind::Basket).then(|| lone_group_of(&settings)).flatten() { index_row(c, &group)? } else { None };
        let last_order = c.query_row("SELECT status, error_messages FROM transactions WHERE bot_id = ?1 ORDER BY id DESC LIMIT 1", [id], |r| {
            Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<String>>(1)?))
        }).optional()?.map(|(status, messages)| LastOrder {
            failed: status == Some(1),
            error_messages: messages.and_then(|text| serde_json::from_str::<Vec<Value>>(&text).ok()).unwrap_or_default().iter()
                .map(|m| m.as_str().map_or_else(|| m.to_string(), str::to_string)).collect(),
        });
        let exists = |condition: &str| -> Result<bool, WebError> {
            if asked == For::Feed { return Ok(false); }
            Ok(c.query_row(&format!("SELECT EXISTS(SELECT 1 FROM transactions WHERE bot_id = ?1{condition})"), [id], |r| r.get(0))?)
        };
        let label_unsaved = label.as_deref().is_none_or(|label| label.trim().is_empty());
        let mut bot = Bot {
            id, kind, status, label: label.unwrap_or_default(), label_unsaved, exchange, settings, transient, started_at, stop_message_key, quote_asset, base_assets, memberships,
            tickers, api_key, index, last_order, has_orders: exists("")?, has_waiting_orders: exists(" AND status = 0 AND external_status IN (0, 1)")?,
            reads: Map::new(), signals: if kind == Kind::Signal { signal::rules(c, id)? } else { vec![] }, has_regular_waiting_orders: exists(" AND status = 0 AND external_status IN (0, 1) AND transaction_type = 'REGULAR'")?,
            has_submitted_orders: exists(" AND status = 0")?,
            has_pending_market_orders: exists(&format!(" AND {}", orders::PENDING_MARKET))?, group_names: vec![],
        };
        if bot.grouped() && bot.lone_group().is_none() {
            for external_id in bot.group_ids() {
                let Some(view) = bot.group_view(c, &external_id)? else { continue };
                bot.group_names.push(view.display_index_name().unwrap_or_else(|| super::i18n::text(locale, "bot.dca_index.setup.pick_index.top_coins", &[])));
            }
        }
        // Signal rules receive read-only defaults; basket/index settings follow 2.x.
        bot.fill_defaults();
        if bot.label_unsaved { bot.label = bot.default_label(locale); }
        Ok(Some(bot))
    }

    /// Automation::Labelable#generate_label: `default_label`, else the translated "New bot".
    /// An index bot's clamps its count first, in memory, as Bots::DcaIndex#default_label does.
    fn default_label(&mut self, locale: &str) -> String {
        // A lone grouped basket is named as the index it follows (PLAN index-as-ingredient slice 4a).
        if let Some(mut view) = self.index_view() { view.kind = Kind::Index; return view.default_label(locale); }
        let label = match self.kind {
            Kind::Index => {
                if !self.holds_whole_universe() {
                    if let (Some(max), Some(count)) = (self.bounded_universe_size(), self.effective_num_coins()) {
                        if count > max { self.settings.insert("num_coins".into(), Value::from(max)); }
                    }
                }
                let mut name = self.display_index_name().unwrap_or_else(|| super::i18n::text(locale, "bot.dca_index.setup.pick_index.top_coins", &[]));
                let category = self.text("index_category_id").map(str::to_string);
                if self.text("index_type") == Some("category") && category.as_deref() != Some("nasdaq-100") {
                    if self.text("index_name").is_none_or(|name| name.trim().is_empty()) {
                        // Category IDs are slugs; 2.x titleizes the ID when no display name is saved.
                        name = category.map_or_else(|| "Index".into(), |category| {
                            category.replace(['-', '_'], " ").split_whitespace().map(|word| {
                                let mut chars = word.chars();
                                chars.next().map_or_else(String::new, |first| first.to_uppercase().collect::<String>() + chars.as_str())
                            }).collect::<Vec<_>>().join(" ")
                        });
                    }
                    // 2.x default_label appends num_coins even when hold_all uses the whole universe.
                    if let Some(count) = self.setting("num_coins").and_then(Value::as_i64) { name.push_str(&format!(" · {count}")); }
                }
                name
            }
            // Bots::Signal#default_label: its base's name.
            Kind::Signal => self.base_asset().and_then(|asset| asset.name.clone()).unwrap_or_default(),
            // A grouped basket: its ingredients' names, as Automation::Labelable#basket_label joins a basket's symbols.
            Kind::Basket if self.grouped() => {
                let names = self.ingredient_names();
                let label = names.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
                if names.len() > 3 { format!("{label} + {}", names.len() - 3) } else { label }
            }
            Kind::Basket => {
                let ids = allocation_ids(&self.settings);
                let asset = |id: i64| self.base_assets.iter().find(|asset| asset.id == id);
                if ids.len() == 1 { asset(ids[0]).and_then(|asset| asset.name.clone()).unwrap_or_default() } else {
                    // Automation::Labelable#basket_label
                    let symbols = ids.iter().filter_map(|id| asset(*id).and_then(|asset| asset.symbol.as_deref())).collect::<Vec<_>>();
                    let label = symbols.iter().take(3).copied().collect::<Vec<_>>().join(", ");
                    if symbols.len() > 3 { format!("{label} + {}", symbols.len() - 3) } else { label }
                }
            }
        };
        if label.trim().is_empty() { super::i18n::text(locale, "bot.new", &[]) } else { label }
    }

    /// What each concern's `after_initialize` gives a setting the row lacks, in memory, on every load
    /// (Bot::SmartIntervalable, LimitOrderable, QuoteAmountLimitable, PriceLimitable,
    /// PriceDropLimitable, MovingAverageLimitable, IndicatorLimitable, and
    /// Bots::DcaIndex::IndexAllocatable). 2.x writes them with the next save; a page writes nothing,
    /// so a row from before a rule existed is rendered with these and stays as it is. `||=`: a
    /// setting that is absent, null or false takes its default. All of it is read from the database.
    pub(super) fn fill_defaults(&mut self) {
        use serde_json::json;
        // The Smart Intervals amount first: it is computed from the row and the bot's tickers.
        let mut defaults: Vec<(&str, Value)> = vec![("smart_intervaled", json!(false))];
        if let Some(amount) = start::default_smart_interval_quote_amount(self) { defaults.push(("smart_interval_quote_amount", json!(amount))); }
        defaults.extend([("limit_ordered", json!(false)), ("limit_order_pcnt_distance", json!(0.001))]);
        match self.kind {
            Kind::Basket => {
                // `tickers.min_by { |t| t[:base] }&.id`: the member a condition watches until one is chosen.
                let first = self.subject_pool().min_by(|a, b| a.base.as_bytes().cmp(b.base.as_bytes())).map(|ticker| ticker.id);
                defaults.extend([
                    ("quote_amount_limited", json!(false)), ("quote_amount_limit", json!(1000)),
                    ("price_limited", json!(false)), ("price_limit", json!(1_000_000)), ("price_limit_range_lower_bound", json!(0)),
                    ("price_limit_range_upper_bound", json!(1_000_000)), ("price_limit_timing_condition", json!("while")), ("price_limit_value_condition", json!("below")),
                    ("price_drop_limited", json!(false)), ("price_drop_limit", json!(0.2)), ("price_drop_limit_time_window_condition", json!("ath")),
                    ("moving_average_limited", json!(false)), ("moving_average_limit_timing_condition", json!("while")), ("moving_average_limit_value_condition", json!("below")),
                    ("moving_average_limit_in_ma_type", json!("sma")), ("moving_average_limit_in_timeframe", json!("one_day")), ("moving_average_limit_in_period", json!(9)),
                    ("indicator_limited", json!(false)), ("indicator_limit", json!(30)), ("indicator_limit_timing_condition", json!("while")),
                    ("indicator_limit_value_condition", json!("below")), ("indicator_limit_in_indicator", json!("rsi")), ("indicator_limit_in_timeframe", json!("one_day")),
                ]);
                if let Some(ticker_id) = first {
                    defaults.extend(["price_limit_in_ticker_id", "price_drop_limit_in_ticker_id", "moving_average_limit_in_ticker_id", "indicator_limit_in_ticker_id"].map(|key| (key, json!(ticker_id))));
                }
            }
            // D-COND-FORMS-SIGNAL: a signal bot's rules read a basket's defaults on both sides (the buy side's `||=`, the sell
            // side's reader fallbacks), read, never written.
            Kind::Signal => {
                for (key, value) in draft::index_defaults() {
                    if self.settings.get(key).is_none_or(Value::is_null) { self.reads.insert(key.to_string(), value); }
                }

            }
            // `default_num_coins`: ten, or all of a bounded index smaller than that.
            Kind::Index => {
                defaults.extend([("num_coins", json!(self.bounded_universe_size().map_or(10, |size| size.min(10)))), ("allocation_flattening", json!(0.0))]);
                for (key, value) in draft::index_defaults() {
                    if self.settings.get(key).is_none_or(Value::is_null) { self.reads.insert(key.to_string(), value); }
                }
            }
        }
        if self.kind == Kind::Signal { defaults.clear(); }
        for (key, value) in defaults {
            if matches!(self.settings.get(key), None | Some(Value::Null | Value::Bool(false))) { self.settings.insert(key.to_string(), value); }
        }
        // The sell side's reader fallbacks (`value.nil? ? default : value`, `super.presence || …`), read only while selling.
        if self.selling() || self.kind == Kind::Signal {
            let first = self.subject_pool().min_by(|a, b| a.base.as_bytes().cmp(b.base.as_bytes())).map(|ticker| json!(ticker.id)).unwrap_or(Value::Null);
            let blank = |value: Option<&Value>| value.is_none_or(|v| v.is_null() || v.as_str().is_some_and(|t| t.is_empty()));
            for rule in ["price_limit", "price_drop_limit", "moving_average_limit", "indicator_limit"] {
                let mut keys = vec![format!("sell_{rule}ed"), format!("sell_{rule}"), format!("sell_{rule}_timing_condition"), format!("sell_{rule}_value_condition"),
                                    format!("sell_{rule}_range_lower_bound"), format!("sell_{rule}_range_upper_bound"), format!("sell_{rule}_time_window_condition"),
                                    format!("sell_{rule}_in_ma_type"), format!("sell_{rule}_in_timeframe"), format!("sell_{rule}_in_period"), format!("sell_{rule}_in_indicator")];
                keys.retain(|key| self.settings.get(key).is_none_or(Value::is_null));
                for key in keys {
                    let value = draft::sell_default(&key);
                    if !value.is_null() { self.reads.insert(key, value); }
                }
                let ticker = format!("sell_{rule}_in_ticker_id");
                if blank(self.settings.get(&ticker)) { self.reads.insert(ticker, first.clone()); }
                let action = format!("sell_{rule}_action");
                if blank(self.settings.get(&action)) { self.reads.insert(action, json!("pause")); }
            }
            // PriceDropLimitable#sell_price_drop_limit_time_window_condition: the buy side's `ath` has no sell meaning.
            if self.settings.get("sell_price_drop_limit_time_window_condition").and_then(Value::as_str) == Some("ath") {
                self.reads.insert("sell_price_drop_limit_time_window_condition".into(), json!("twenty_four_hours"));
            }
        }
    }

    /// Bot::Reversible#selling?: a basket whose direction says so (an index bot never reverses).
    pub fn selling(&self) -> bool {
        self.kind == Kind::Basket && self.text("direction") == Some("selling")
    }

    /// Bots::DcaMultiAsset#sell_denomination: a wider basket sells for quote; one asset as stored, quote when nothing is.
    pub fn sell_denomination(&self) -> &str {
        if !self.one_asset() { return "quote"; }
        self.text("sell_denomination").filter(|d| !d.is_empty()).unwrap_or("quote")
    }

    pub fn sells_base_amount(&self) -> bool {
        self.selling() && self.sell_denomination() == "base"
    }

    pub fn sells_quote_amount(&self) -> bool {
        self.selling() && self.sell_denomination() == "quote"
    }

    /// Bot::Reversible#sell_interval: the buy interval until one is chosen.
    pub fn sell_interval(&self) -> Option<&str> {
        self.text("sell_interval").filter(|i| !i.is_empty()).or_else(|| self.text("interval"))
    }

    /// The base the bot sells: its one asset.
    pub fn base_asset(&self) -> Option<&Asset> {
        self.base_assets.first()
    }

    /// Bot::SmartIntervalable#smart_interval_minimum(:base), as the settings write computes it.
    pub fn base_minimum(&self) -> start::Minimum {
        let Some(decimals) = self.tickers.iter().map(|t| t.base_decimals).min() else {
            return start::Minimum { value: Num::Int(0), reason: start::Reason::None, decimals: 0 };
        };
        let seconds = self.sell_interval().and_then(Interval::parse).map_or(0.0, crate::engine::accounting::interval_seconds);
        let amount = self.number("sell_amount").map_or(0.0, |n| n.to_f());
        crate::engine::accounting::sell_minimum(amount, seconds, decimals)
    }

    /// What `refusal` cannot see in the row alone, because 2.x's defaults are part of it: a span
    /// between two orders that the calendar here does not hold (`MAX_SPAN_SECONDS`), and for a
    /// working bot one too short to compute a checkpoint from (`MIN_SPAN_SECONDS`). Asked of every
    /// bot `find` returns, before anything is rendered from it.
    pub fn schedule_bounds(&self) -> Option<&'static str> {
        let seconds = self.effective().map(|effective| effective.seconds());
        // Written so that a span that is not a number at all (a quotient of zeros) is refused too.
        if !seconds.is_some_and(|seconds| seconds <= MAX_SPAN_SECONDS) { return Some("Smart Intervals that leave more than a thousand years between two orders"); }
        if self.working() && !seconds.is_some_and(|seconds| seconds >= MIN_SPAN_SECONDS) { return Some("a working bot whose Smart Intervals leave no time between two orders"); }
        None
    }

    pub fn unrendered(&self) -> Option<&'static str> {
        // A signal bot has no schedule and no spending cap.
        if self.kind == Kind::Signal { return None; }
        if let Some(reason) = self.schedule_bounds() { return Some(reason); }
        // Bot::QuoteAmountLimitable validates a cap that is switched on as no less than the smallest amount the quote states
        // (`minimum_quote_amount_limit`), and prints the error under the field; the tickers that say what that is are loaded by now.
        let floor = start::minimum_quote_amount_limit(self);
        if conditions::support(self.kind, Rule::Cap, false, "pause") == Support::Implemented && self.on("quote_amount_limited") && self.number("quote_amount_limit").is_some_and(|cap| cap.to_f() < floor) { return Some("a spending cap below the smallest amount its quote states"); }
        None
    }

    /// The ids of the user's bots that are not deleted, in the dashboard's order (`not_deleted.ordered`).
    pub fn ids(c: &Connection, user_id: i64) -> Result<Vec<i64>, WebError> {
        let mut statement = c.prepare("SELECT id FROM bots WHERE user_id = ?1 AND status != 3 ORDER BY position, id")?;
        let ids = statement.query_map([user_id], |r| r.get(0))?.collect::<Result<Vec<i64>, _>>()?;
        Ok(ids)
    }

    /// Automation::DomIdable#dom_id: `tile_bots_dca_multi_asset_7`.
    pub fn dom_id(&self, prefix: &str) -> String {
        format!("{prefix}_{}_{}", self.param_key(), self.id)
    }

    /// `model_name.param_key`, the root of the form's field names.
    pub fn param_key(&self) -> &'static str {
        match self.kind { Kind::Basket => "bots_dca_multi_asset", Kind::Index => "bots_dca_index", Kind::Signal => "bots_signal" }
    }

    /// Its exchange only buys (`registry::buy_only`): what sells, waits on a price or rebalances is not shown.
    pub fn buys_only(&self) -> bool { crate::venue::registry::buy_only(&self.exchange.class) }

    /// The signal rules its page shows: where its exchange only buys, the buy rules.
    pub fn shown_rules(&self) -> impl Iterator<Item = &signal::Rule> { self.signals.iter().filter(|rule| !(rule.sell && self.buys_only())) }

    /// Whether the rules that read candles (all but the price rule) run on its exchange. An exchange without a row keeps its page.
    pub fn candle_rules(&self) -> bool { crate::venue::registry::row(&self.exchange.class).is_none_or(|r| r.condition_candles) }

    pub fn working(&self) -> bool {
        BOT_WORKING.contains(&self.status)
    }

    /// The setting as the model reads it: stored, or its read-time fallback (`reads`) for what was nil,
    /// blank or `ath` when the row was loaded and is still so.
    pub fn setting(&self, key: &str) -> Option<&Value> {
        let stored = self.settings.get(key).filter(|value| !value.is_null());
        match (stored, self.reads.get(key)) {
            (Some(value), Some(read)) if value.as_str().is_some_and(|text| text.is_empty() || text == "ath") => Some(read),
            (Some(value), _) => Some(value),
            (None, read) => read,
        }
    }

    pub fn number(&self, key: &str) -> Option<Num> {
        self.setting(key).and_then(Num::from_json)
    }

    pub fn text(&self, key: &str) -> Option<&str> {
        self.setting(key).and_then(Value::as_str)
    }

    /// `settings[key] == true`: how the `…ed?` predicates of the rule concerns read their switch.
    pub fn on(&self, key: &str) -> bool {
        self.setting(key) == Some(&Value::Bool(true))
    }

    pub fn quote_symbol(&self) -> Option<&str> {
        self.quote_asset.as_ref().and_then(|asset| asset.symbol.as_deref())
    }

    pub fn interval(&self) -> Option<Interval> {
        self.text("interval").and_then(Interval::parse)
    }

    /// Bot::SmartIntervalable#effective_interval_duration, as the engine computes it.
    pub fn effective(&self) -> Option<Effective> {
        if let Some(sell) = schedule::sell_effective(&self.settings) { return Some(sell); }
        let interval = self.interval()?;
        let smart = if self.on("smart_intervaled") { self.number("smart_interval_quote_amount").map(|n| n.to_f()) } else { None };
        match (self.number("quote_amount"), smart) {
            (Some(quote), Some(smart)) => Some(schedule::effective(interval, quote.to_f(), Some(smart))),
            _ => Some(schedule::effective(interval, 0.0, None)),
        }
    }

    /// Bot::Startable#start_time_enabled?: ActiveModel's boolean cast of the stored value.
    pub fn start_time_enabled(&self) -> bool {
        cast_boolean(self.settings.get("start_time_enabled"))
    }

    /// Bot::Rebalanceable#rebalance_threshold: `value.presence&.to_d || 0.05`.
    pub fn rebalance_threshold(&self) -> Option<BigDec> {
        match self.settings.get("rebalance_threshold") {
            Some(Value::String(text)) if !text.trim().is_empty() => BigDec::parse(text).ok(),
            Some(number @ Value::Number(_)) => Num::from_json(number).and_then(|share| share.to_d()),
            _ => BigDec::parse("0.05").ok(),
        }
    }

    /// Bot::Startable#repeat_anchor_at under D-START-ANCHOR-STARTED: `started_at`, whatever start_at holds. 2.x reads a
    /// start_at that differs while the rule is on; the engine never does, and the page and the carry a settings edit
    /// captures must agree with the engine.
    pub fn anchor(&self) -> Result<Option<DateTime<Utc>>, WebError> { Ok(self.started_at) }

    /// `next_interval_checkpoint_at` and `last_interval_checkpoint_at`. Without an anchor 2.x counts from now.
    pub fn checkpoints(&self, now: DateTime<Utc>) -> Result<Option<Checkpoints>, WebError> {
        let anchor = self.anchor()?.unwrap_or(now);
        match schedule::checkpoints(anchor.timestamp_micros(), now.timestamp_micros(), match self.effective() {Some(e)=>e,None=>return Ok(None)}) {
            Ok(checkpoints) => Ok(Some(checkpoints)),
            Err(reason) => Err(data(format!("{reason:?}")))
        }
    }

    /// The same two checkpoints (next, last) before 2.x rounds them: what it enqueues the next job for and measures the progress bar from.
    pub fn unrounded(&self, now: DateTime<Utc>) -> Result<Option<(Unrounded, Unrounded)>, WebError> {
        let anchor = self.anchor()?.unwrap_or(now);
        match schedule::unrounded(anchor.timestamp_micros(), now.timestamp_micros(), match self.effective() {Some(e)=>e,None=>return Ok(None)}) {
            Ok(checkpoints) => Ok(Some(checkpoints)),
            Err(reason) => Err(data(format!("{reason:?}")))
        }
    }

    /// Automation::Schedulable#last_action_job_at: `Time.zone.parse` of the stored text.
    pub fn last_action_job_at(&self) -> Result<Option<DateTime<Utc>>,WebError> {
        crate::codec::optional_time(self.transient.get("last_action_job_at")).map_err(|e|data(format!("{e:?}")))
    }

    /// Bot::Rebalanceable#rebalance_enabled?.
    pub fn rebalance_enabled(&self) -> bool { cast_boolean(self.settings.get("rebalance_enabled")) }

    /// Bot::Rebalanceable#rebalance_pending?: only a nonempty stored Hash is pending.
    pub fn rebalance_pending(&self) -> bool {
        self.transient.get("rebalance_pending").and_then(Value::as_object).is_some_and(|value| !value.is_empty())
    }

    /// Bot::Lifecycle#restarting?
    pub fn restarting(&self) -> bool {
        self.status == BotStatus::Stopped && self.transient.get("last_action_job_at").is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
    }

    /// A basket's weights in stored order: (asset id, weight as a Float, as `allocation_for` reads it).
    pub fn allocations(&self) -> Vec<(i64, f64)> {
        let Some(Value::Object(weights)) = self.settings.get("allocations") else { return vec![] };
        weights.iter().filter_map(|(asset_id, stored)| Some((asset_id.parse().ok()?, weight(stored)?))).collect()
    }

    /// `allocations.values.sum(&:to_f)`: 2.x's compensated Float sum, in stored order.
    /// The weights' sum; a basket stored with index groups counts its groups' weights too (PLAN index-as-ingredient §3.2).
    pub fn allocations_total(&self) -> f64 {
        let groups = if self.grouped() { crate::engine::composition::Composition::of("Bots::DcaMultiAsset", Some(&self.settings)).map(|c| c.groups.iter().map(|g| g.weight).collect()).unwrap_or_default() } else { vec![] };
        float_sum(self.allocations().iter().map(|(_, weight)| *weight).chain(groups))
    }

    /// Bots::DcaMultiAsset::Allocatable#allocations_balanced?: within 0.001 of one. An index bot has no such rule.
    pub fn allocations_balanced(&self) -> bool {
        // A derived basket does not own its weights, so the slider total is not a gate on starting it.
        self.kind != Kind::Basket || self.market_cap_weighted() || (self.allocations_total() - 1.0).abs() <= 0.001
    }

    /// Bots::DcaMultiAsset#market_cap_weighted?.
    pub fn market_cap_weighted(&self) -> bool { self.kind == Kind::Basket && self.text("weighting") == Some("market_cap") }

    /// Allocatable#displayed_allocation_for: the slider, or for a market-cap basket the in_index row's traded
    /// `target_allocation.to_f`, falling back to the slider.
    pub fn displayed_allocation_for(&self, asset_id: i64) -> f64 {
        let slider = self.allocations().iter().find(|(id, _)| *id == asset_id).map_or(0.0, |(_, weight)| *weight);
        if !self.market_cap_weighted() { return slider; }
        self.memberships.iter().find(|m| m.in_index && m.asset.id == asset_id).and_then(|m| m.target_allocation.as_ref()).map_or(slider, BigDec::to_f)
    }

    /// Allocatable#displayed_allocations_total: the header total from the same source as the rows.
    pub fn displayed_allocations_total(&self) -> f64 {
        if !self.market_cap_weighted() { return self.allocations_total(); }
        float_sum(self.allocations().iter().map(|(id, _)| self.displayed_allocation_for(*id)))
    }

    pub fn excess_members(&self) -> usize {
        // A grouped basket counts every ingredient, as its start does (PLAN index-as-ingredient §6.2).
        if self.grouped() { self.ingredient_count().saturating_sub(MAX_ASSETS) }
        else if self.kind == Kind::Basket { self.allocations().len().saturating_sub(MAX_ASSETS) } else { 0 }
    }

    /// Bots::DcaMultiAsset#one_asset?: `composition_size == 1`, counted over base_asset_ids (the weights' keys, else the wizard's list).
    pub fn one_asset(&self) -> bool {
        // PLAN index-as-ingredient §6.2: one asset and no index group.
        self.kind == Kind::Basket && allocation_ids(&self.settings).len() == 1 && !self.grouped()
    }

    /// The tickers a basket's rule may default its subject to: every one it holds; a grouped bot, which reads the venue's
    /// universe, only a named asset's or a current member's, so no rule is armed on a pair it does not hold (none: the
    /// subject stays missing; Codex slice 3 r2 #3).
    pub fn subject_pool(&self) -> impl Iterator<Item = &Ticker> {
        let grouped = self.grouped();
        let held: Vec<i64> = if grouped { allocation_ids(&self.settings).into_iter().chain(self.memberships.iter().filter(|m| m.in_index).map(|m| m.asset.id)).collect() } else { vec![] };
        self.tickers.iter().filter(move |t| !grouped || held.contains(&t.base_asset_id))
    }

    /// A basket whose whole content is one index group (`lone_group_of`): the group's element.
    pub fn lone_group(&self) -> Option<Map<String, Value>> { if self.kind == Kind::Basket { lone_group_of(&self.settings) } else { None } }

    /// PLAN index-as-ingredient slice 4a: a lone grouped basket as the index view reads it, its group's keys lifted to the top
    /// level with an index bot's defaults (`default_num_coins`, no flattening). Display only: never loaded into a draft or written.
    pub fn index_view(&self) -> Option<Bot> { self.lone_group().map(|group| self.view_of(group)) }

    /// PLAN index-as-ingredient slice 5: group `external_id` of a grouped basket as the index view reads it, with that index's
    /// ranked row; for a group beside other ingredients its memberships are the group's own rows (`rust_bot_group_members`,
    /// target = the weight within the group), so a frozen preview reads the group, not the whole bot. None: not held.
    pub fn group_view(&self, c: &Connection, external_id: &str) -> Result<Option<Bot>, WebError> {
        if !self.grouped() { return Ok(None); }
        let Some(group) = self.settings.get("index_groups").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object)
            .find(|g| crate::engine::composition::external_id(Some(g)) == external_id).cloned() else { return Ok(None) };
        let mut view = self.view_of(group.clone());
        if self.lone_group().is_none() {
            view.index = index_row(c, &group)?;
            view.memberships = group_rows(c, self.id, external_id)?.into_iter().map(|row| Membership {
                target_allocation: BigDec::parse(&row.weight.to_string()).ok(), asset: row.asset, ticker: row.ticker, in_index: true }).collect();
        }
        Ok(Some(view))
    }

    fn view_of(&self, group: Map<String, Value>) -> Bot {
        let mut view = self.clone();
        // The count and flattening as the group codec reads them (a stored "0.5" draws as 0.5, never the reader's 0).
        let (count, flattening) = (crate::engine::composition::num_coins(Some(&group)), crate::engine::composition::flattening(Some(&group)));
        for (key, value) in group { if key != "weight" { view.settings.insert(key, value); } }
        for (key, value) in [("num_coins", count.map(Value::from)), ("allocation_flattening", flattening.map(Value::from))] {
            match value { Some(value) => { view.settings.insert(key.into(), value); } None => { view.settings.shift_remove(key); } }
        }
        for (key, value) in [("num_coins", json!(view.bounded_universe_size().map_or(10, |size| size.min(10)))), ("allocation_flattening", json!(0.0))] {
            if matches!(view.settings.get(key), None | Some(Value::Null)) { view.settings.insert(key.to_string(), value); }
        }
        view
    }

    /// The stored groups' external ids, in stored order (none on an ungrouped bot).
    pub fn group_ids(&self) -> Vec<String> {
        if !self.grouped() { return vec![]; }
        self.settings.get("index_groups").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object)
            .map(|g| crate::engine::composition::external_id(Some(g)).to_string()).collect()
    }

    /// PLAN index-as-ingredient §5: a grouped basket's ingredient names, its named assets' symbols then its groups' names.
    pub fn ingredient_names(&self) -> Vec<String> {
        self.base_assets.iter().map(|asset| asset.symbol().to_string()).chain(self.group_names.iter().cloned()).collect()
    }

    /// Ingredients: the named assets (`allocations` order) and the groups. A plain basket counts its assets.
    pub fn ingredient_count(&self) -> usize { allocation_ids(&self.settings).len() + self.group_ids().len() }

    /// PLAN index-as-ingredient §6.2: a grouped slider's value (0..1). The stored weight; under market cap the share the last
    /// composition stored (`rust_composed_of.shares`), 0 for an ingredient that snapshot lacks (the engine dropped it), the
    /// stored weight while there is no snapshot. `key`: an asset id or a group's external id.
    pub fn shown_share(&self, asset: Option<i64>, group: Option<&str>, stored: f64) -> f64 {
        if !self.market_cap_weighted() { return stored; }
        let Some(shares) = self.transient.get(crate::engine::composition::COMPOSED_OF_KEY).and_then(|of| of.get("shares")) else { return stored };
        let share = match (asset, group) { (Some(id), _) => shares.get("assets").and_then(|a| a.get(id.to_string())), (_, Some(g)) => shares.get("groups").and_then(|a| a.get(g)), _ => None };
        share.and_then(Value::as_f64).unwrap_or(0.0)
    }

    /// A basket stored with index groups (PLAN index-as-ingredient §3.2), as the engine's `stored_groups` reads it.
    pub fn grouped(&self) -> bool { self.kind == Kind::Basket && stored_groups(&self.settings) }

    /// The current members' tickers (Bot::Composition::Allocatable#composition_tickers), in membership order.
    pub fn composition_tickers(&self) -> Vec<&Ticker> {
        self.memberships.iter().filter(|m| m.in_index).filter_map(|m| m.ticker.as_ref()).collect()
    }

    /// `decimals[:quote]`: the least precise quote among the bot's tickers; a basket whose tickers
    /// are all gone asks its memberships instead.
    pub fn quote_decimals(&self) -> Option<u8> {
        let from_tickers = self.tickers.iter().map(|ticker| ticker.quote_decimals).min();
        match self.kind {
            Kind::Basket if self.tickers.is_empty() => self.composition_tickers().iter().map(|ticker| ticker.quote_decimals).min(),
            _ => from_tickers,
        }
    }

    pub fn api_key_correct(&self) -> bool {
        self.api_key == Some(ApiKeyStatus::Correct as i64)
    }

    /// Bots::DcaIndex#bounded_universe_size: how many members a Deltabadger index has.
    pub fn bounded_universe_size(&self) -> Option<i64> {
        let index = self.index.as_ref()?;
        (index.source.as_deref() == Some("deltabadger") && !index.top_coins.is_empty()).then_some(index.top_coins.len() as i64)
    }

    pub fn max_coins(&self) -> i64 {
        self.bounded_universe_size().unwrap_or(MAX_COINS)
    }

    /// Bots::DcaIndex#hold_all?
    fn hold_all(&self) -> bool {
        cast_boolean(self.settings.get("hold_all"))
    }

    /// Bots::DcaIndex#holds_whole_universe?
    pub fn holds_whole_universe(&self) -> bool {
        self.hold_all() && self.bounded_universe_size().unwrap_or(0) > 0
    }

    /// Bots::DcaIndex#effective_num_coins.
    pub fn effective_num_coins(&self) -> Option<i64> {
        if self.holds_whole_universe() { self.bounded_universe_size() } else { self.setting("num_coins").and_then(Value::as_i64) }
    }

    /// Bots::DcaIndex#display_index_name. `None` where it is the translated "Top coins" (no count and no name).
    pub fn display_index_name(&self) -> Option<String> {
        let category = self.text("index_category_id");
        if category == Some("nasdaq-100") { // COUNT_NAMED_INDICES
            if let Some(count) = self.effective_num_coins() {
                return Some(if self.holds_whole_universe() { "ND100".to_string() } else { format!("ND{count}") });
            }
        }
        if let Some(name) = self.text("index_name").filter(|name| !name.trim().is_empty()) { return Some(name.to_string()); }
        match self.text("index_type") {
            Some("top") | None | Some("") => self.setting("num_coins").map(|count| format!("Top {}", count.as_i64().map_or_else(|| count.to_string(), |n| n.to_string()))),
            // ponytail: `index_category_id.titleize` for a category index without a stored name; the wizard always stores one.
            _ => Some(category.map_or_else(|| "Index".to_string(), str::to_string)),
        }
    }
}

/// Exchange::RETIRED_TYPES, by `exchanges.type`.
pub fn retired_type(class: &str) -> bool { class == "Exchanges::Bitmart" }

/// `render "svg/exchanges/#{exchange.name_id}"`: the venue's wordmark on the picker's tiles (rust/templates/svg/exchanges,
/// rendered by 2.x).
pub fn exchange_wordmark(name_id: &str) -> &'static str {
    match name_id {
        "alpaca" => include_str!("../../../templates/svg/exchanges/_alpaca.html"),
        "binance" => include_str!("../../../templates/svg/exchanges/_binance.html"),
        "binance_us" => include_str!("../../../templates/svg/exchanges/_binance_us.html"),
        "bingx" => include_str!("../../../templates/svg/exchanges/_bingx.html"),
        "bitget" => include_str!("../../../templates/svg/exchanges/_bitget.html"),
        "bitmart" => include_str!("../../../templates/svg/exchanges/_bitmart.html"),
        "bitrue" => include_str!("../../../templates/svg/exchanges/_bitrue.html"),
        "bitvavo" => include_str!("../../../templates/svg/exchanges/_bitvavo.html"),
        "bybit" => include_str!("../../../templates/svg/exchanges/_bybit.html"),
        "coinbase" => include_str!("../../../templates/svg/exchanges/_coinbase.html"),
        "gemini" => include_str!("../../../templates/svg/exchanges/_gemini.html"),
        "hyperliquid" => include_str!("../../../templates/svg/exchanges/_hyperliquid.html"),
        "ibkr" => include_str!("../../../templates/svg/exchanges/_ibkr.html"),
        "kraken" => include_str!("../../../templates/svg/exchanges/_kraken.html"),
        "kucoin" => include_str!("../../../templates/svg/exchanges/_kucoin.html"),
        "mexc" => include_str!("../../../templates/svg/exchanges/_mexc.html"),
        "okx" => include_str!("../../../templates/svg/exchanges/_okx.html"),
        // As exchange_svg: every exchange class has a wordmark.
        _ => "",
    }
}

/// `render "svg/exchange-#{exchange.name_id}"`: the venue's mark (rust/templates/svg, rendered by 2.x).
pub fn exchange_svg(name_id: &str) -> &'static str {
    match name_id {
        "alpaca" => include_str!("../../../templates/svg/_exchange_alpaca.html"),
        "binance" => include_str!("../../../templates/svg/_exchange_binance.html"),
        "binance_us" => include_str!("../../../templates/svg/_exchange_binance_us.html"),
        "bingx" => include_str!("../../../templates/svg/_exchange_bingx.html"),
        "bitget" => include_str!("../../../templates/svg/_exchange_bitget.html"),
        "bitmart" => include_str!("../../../templates/svg/_exchange_bitmart.html"),
        "bitrue" => include_str!("../../../templates/svg/_exchange_bitrue.html"),
        "bitvavo" => include_str!("../../../templates/svg/_exchange_bitvavo.html"),
        "bybit" => include_str!("../../../templates/svg/_exchange_bybit.html"),
        "coinbase" => include_str!("../../../templates/svg/_exchange_coinbase.html"),
        "gemini" => include_str!("../../../templates/svg/_exchange_gemini.html"),
        "hyperliquid" => include_str!("../../../templates/svg/_exchange_hyperliquid.html"),
        "ibkr" => include_str!("../../../templates/svg/_exchange_ibkr.html"),
        "kraken" => include_str!("../../../templates/svg/_exchange_kraken.html"),
        "kucoin" => include_str!("../../../templates/svg/_exchange_kucoin.html"),
        "mexc" => include_str!("../../../templates/svg/_exchange_mexc.html"),
        "okx" => include_str!("../../../templates/svg/_exchange_okx.html"),
        // 2.x raises a missing-template error for a class without a mark; no exchange class is without one.
        _ => "",
    }
}

/// `allocations.keys.map(&:to_i)`, else the wizard's `base_asset_ids`.
fn allocation_ids(settings: &Map<String, Value>) -> Vec<i64> {
    match settings.get("allocations") {
        Some(Value::Object(weights)) if !weights.is_empty() => weights.keys().filter_map(|key| key.parse().ok()).collect(),
        _ => settings.get("base_asset_ids").and_then(Value::as_array).map(|ids| ids.iter().filter_map(Value::as_i64).collect()).unwrap_or_default(),
    }
}

/// PLAN index-as-ingredient slice 7: what the API reads add for a bot stored with index groups: its ingredients (its assets,
/// then its indexes with their settings and this composition's members) and its current members (`in_index` rows), shares in
/// percent as the bot page shows them, ids as the writes take them. None for every other bot: its answer stays 2.x's.
pub struct ApiGrouped { pub ingredients: Value, pub members: Value, pub names: Vec<String> }
pub fn api_grouped(c: &Connection, user: i64, id: i64) -> Result<Option<ApiGrouped>, WebError> {
    let stored: Option<String> = c.query_row("SELECT settings FROM bots WHERE id = ?1 AND user_id = ?2", rusqlite::params![id, user], |r| r.get(0)).optional()?;
    if !stored.and_then(|t| serde_json::from_str::<Map<String, Value>>(&t).ok()).is_some_and(|s| stored_groups(&s)) { return Ok(None) }
    let Some(bot) = Bot::find(c, user, id, For::Feed, "en")? else { return Ok(None) };
    let percent = |share: f64| json!(crate::web::format::float_round(share * 100.0, 4));
    let weight = |v: Option<&Value>| match v { Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0), Some(Value::String(w)) => w.trim().parse().unwrap_or(0.0), _ => 0.0 };
    let (mut ingredients, mut names) = (vec![], vec![]);
    for asset in &bot.base_assets {
        let share = bot.shown_share(Some(asset.id), None, weight(bot.settings.get("allocations").and_then(|a| a.get(asset.id.to_string()))));
        ingredients.push(json!({"kind": "asset", "asset_id": asset.id, "symbol": asset.symbol, "allocation": percent(share)}));
        names.push(asset.symbol().to_string());
    }
    for group in bot.settings.get("index_groups").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object) {
        let g = crate::engine::composition::Group::from_settings(Some(group));
        let name = bot.group_view(c, &g.external_id)?.and_then(|view| view.display_index_name())
            .unwrap_or_else(|| super::i18n::text("en", "bot.dca_index.setup.pick_index.top_coins", &[]));
        let members: Vec<Value> = group_rows(c, id, &g.external_id)?.into_iter().filter(|row| row.composed)
            .map(|row| json!({"asset_id": row.asset.id, "symbol": row.asset.symbol, "allocation": percent(row.weight)})).collect();
        ingredients.push(json!({"kind": "index", "id": g.external_id, "name": name, "allocation": percent(bot.shown_share(None, Some(&g.external_id), g.weight)),
                                "num_coins": g.num_coins, "hold_all": g.hold_all, "allocation_flattening": g.flattening, "members": members}));
        names.push(name);
    }
    let rows: Vec<(i64, Option<i64>, f64)> = c.prepare("SELECT asset_id, ticker_id, CAST(target_allocation AS REAL) FROM bot_index_assets WHERE bot_id = ?1 AND in_index = 1 \
                                                        ORDER BY CAST(target_allocation AS REAL) DESC, id")?
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, Option<f64>>(2)?.unwrap_or(0.0))))?.collect::<Result<_, _>>()?;
    let mut members = vec![];
    for (asset, ticker, target) in rows {
        let symbol = Asset::find(c, asset)?.and_then(|found| found.symbol);
        members.push(json!({"asset_id": asset, "ticker_id": ticker, "symbol": symbol, "allocation": percent(target)}));
    }
    Ok(Some(ApiGrouped { ingredients: Value::Array(ingredients), members: Value::Array(members), names }))
}

/// PLAN index-as-ingredient slice 5: a group's composed members (`rust_bot_group_members`), heaviest first, each with its
/// stored ticker and its weight within the group.
pub fn group_rows(c: &Connection, bot_id: i64, external_id: &str) -> Result<Vec<GroupRow>, WebError> {
    let rows: Vec<(i64, i64, f64, bool)> = c.prepare("SELECT asset_id, ticker_id, weight, composed = 1 FROM rust_bot_group_members WHERE bot_id = ?1 AND index_external_id = ?2 ORDER BY weight DESC, asset_id")?
        .query_map(rusqlite::params![bot_id, external_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<_, _>>()?;
    let mut out = vec![];
    for (asset, ticker, weight, composed) in rows {
        let Some(asset) = Asset::find(c, asset)? else { continue };
        out.push(GroupRow { asset, ticker: Ticker::all(c, "t.id = ?1", &[&ticker])?.into_iter().next(), weight, composed });
    }
    Ok(out)
}

/// One `rust_bot_group_members` row: `composed` false for a seat a conversion carried over, not yet derived here.
pub struct GroupRow { pub asset: Asset, pub ticker: Option<Ticker>, pub weight: f64, pub composed: bool }

/// Every current member's traded target (`in_index` rows), heaviest first, unbounded (`Bot::find` caps its memberships).
pub fn current_targets(c: &Connection, bot_id: i64) -> Result<Vec<(Asset, f64)>, WebError> {
    let rows: Vec<(i64, Stored)> = c.prepare("SELECT asset_id, target_allocation FROM bot_index_assets WHERE bot_id = ?1 AND in_index = 1 ORDER BY CAST(target_allocation AS REAL) DESC, id")?
        .query_map([bot_id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    let mut out = vec![];
    for (asset, target) in rows {
        let Some(asset) = Asset::find(c, asset)? else { continue };
        out.push((asset, target.0.as_ref().map_or(0.0, BigDec::to_f)));
    }
    Ok(out)
}

/// Bots::DcaIndex#current_index, as the engine's composition reads it: the row engine::index::ranked_row selects, else (no
/// ranking selects one: an unranked install or fixture) 2.x's lookup.
fn index_row(c: &Connection, settings: &Map<String, Value>) -> Result<Option<IndexRow>, WebError> {
    let json = |text: Option<String>| text.and_then(|t| serde_json::from_str::<Value>(&t).ok());
    if let Some(r) = crate::engine::index::ranked_row(c, &crate::web::wizard::index::followed(Some(settings))).map_err(|e| data(format!("{e:?}")))? {
        return Ok(Some(IndexRow {
            source: r.source,
            top_coins: json(r.top_coins).and_then(|v| serde_json::from_value::<Vec<String>>(v).ok()).unwrap_or_default(),
            weights: json(r.weights).and_then(|v| v.as_object().cloned()).unwrap_or_default(),
            ranked_by: Some(r.provider),
        }));
    }
    let category = settings.get("index_category_id").and_then(Value::as_str).filter(|id| !id.is_empty());
    let by_category = settings.get("index_type").and_then(Value::as_str) == Some("category") && category.is_some();
    let read = |r: &rusqlite::Row<'_>| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?));
    let row = if by_category {
        c.query_row("SELECT source, top_coins, weights FROM indices WHERE external_id = ?1 ORDER BY id LIMIT 1", [category], read).optional()?
    } else {
        c.query_row("SELECT source, top_coins, weights FROM indices WHERE external_id = 'top-coins' AND source = 'internal' ORDER BY id LIMIT 1", [], read).optional()?
    };
    Ok(row.map(|(source, top_coins, weights)| IndexRow {
        source,
        top_coins: top_coins.and_then(|text| serde_json::from_str::<Vec<String>>(&text).ok()).unwrap_or_default(),
        weights: weights.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default(),
        ranked_by: None,
    }))
}

/// How ActiveModel reads an id out of a path: `String#to_i` (`"12abc"` is 12, `"1_0"` is 10, a
/// no-break space is not a space), and what is not positive, or is past the column's range, is no bot's id.
pub fn id_from_path(segment: &str) -> Option<i64> {
    i64::try_from(super::format::to_i(segment)).ok().filter(|id| *id > 0)
}

/// Array#sum over Floats (array.c ary_sum): Kahan-Babuska compensated summation, not a left fold.
// ponytail: copy of v2::float_sum on the rust-baskets branch; use that one once it is on main.
fn float_sum(xs: impl IntoIterator<Item = f64>) -> f64 {
    let (mut f, mut c) = (0.0f64, 0.0f64);
    for x in xs {
        let t = f + x;
        if f.abs() >= x.abs() { c += (f - t) + x; } else { c += (x - t) + f; }
        f = t;
    }
    f + c
}

#[cfg(test)]
mod tests {
    /// 2.x: `([0.1] * 9 + [0.099]).sum` is 0.9990000000000001, inside allocations_balanced?'s 0.001; a left fold is not.
    #[test]
    fn allocations_add_up_as_v2_adds_them() {
        let weights = [0.1; 9].into_iter().chain([0.099]);
        assert_eq!(super::float_sum(weights), 0.9990000000000001);
        assert!((super::float_sum([0.1; 9].into_iter().chain([0.099])) - 1.0).abs() <= 0.001);
    }
}
