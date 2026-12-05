//! The status bar, progress bar and status button of a bot: bots/status/_status_bar.html.erb,
//! _progress_bar.html.erb and _status_button.html.erb, on a tile and on the bot page alike.
use super::{start, Bot, Kind};
use crate::engine::schedule::Unrounded;
use crate::enums::BotStatus;
use crate::v2::to_sentence;
use crate::web::format::{float_to_s, iso8601};
use crate::web::layout::Ctx;
use crate::web::{i18n, WebError};
use askama::Template;
use bigdecimal::num_bigint::{BigInt, Sign};
use bigdecimal::ToPrimitive;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension};

/// Exchange#humanize_error: the venue's own classifier (Kraken's nonce and regional restriction), then the
/// sentence of the failure kind, else the message as it came. One classifier with the mails.
fn humanize(bot: &Bot, message: &str, locale: &str) -> String {
    crate::mail::render::humanize_error(&bot.exchange.class, &bot.exchange.label().plain(), locale, message)
}

/// BotHelper#humanized_bot_error: each message in the reader's words, joined as an English sentence.
pub fn humanized_error(bot: &Bot, messages: &[String], locale: &str) -> Option<String> {
    let list: Vec<String> = messages.iter().filter(|message| !message.trim().is_empty()).map(|message| humanize(bot, message, locale)).collect();
    (!list.is_empty()).then(|| to_sentence(&list))
}

/// An instant as 2.x's Time holds it: exact. A time out of a row is on the microsecond grid, but
/// a checkpoint is such a time plus Floats (`Time + Float` adds the Float's exact binary value), and
/// 2.x prints, compares and stores it from that exact value. Nanoseconds, as a whole number over
/// a power of two.
#[derive(Clone, Debug)]
pub struct Instant {
    num: BigInt,
    bits: u32,
}

/// A Float as its whole mantissa and its power of two; `None` for one that is not a number.
fn mantissa(f: f64) -> Option<(i64, i32)> {
    if !f.is_finite() { return None; }
    let bits = f.to_bits();
    let (exponent, fraction) = (((bits >> 52) & 0x7ff) as i32, (bits & ((1 << 52) - 1)) as i64);
    let (whole, power) = if exponent == 0 { (fraction, -1074) } else { (fraction | (1 << 52), exponent - 1075) };
    Some((if f < 0.0 { -whole } else { whole }, power))
}

/// MRI's Integer#fdiv for two positive Integers (`rb_int_fdiv_double`, bignum.c), which is how a
/// Rational becomes a Float there. It is not the nearest Float to the quotient: an Integer of 62
/// bits or fewer is converted on its own and the two Floats divided, and past that the divisor
/// keeps its top 64 bits and the quotient is cut off before it is converted. Ported step by step
/// and held to 2.x by vectors; the nearest Float differs in more than a quarter of them.
fn fdiv(x: &BigInt, y: &BigInt) -> f64 {
    let float = |v: &BigInt| v.to_f64().unwrap_or(f64::INFINITY);
    if y.bits() <= 62 { return float(x) / float(y); }
    let shift = |v: &BigInt, by: i64| if by > 0 { v >> by as u64 } else { v << (-by) as u64 };
    let ey = y.bits() as i64 - 64;
    let mut ex = x.bits() as i64 - 128;
    if ex > 64 { ex -= 64 } else if ex > 0 { ex = 0 }
    float(&(shift(x, ex) / shift(y, ey))) * 2f64.powi((ex - ey) as i32)
}

/// Time#to_f and Time#- of a number of nanoseconds (`rb_time_unmagnify_to_float`, time.c): whole
/// seconds exactly, whole nanoseconds as their Float over a billion, and anything finer as the
/// Rational it is, through `fdiv`.
fn nanoseconds_to_f(num: &BigInt, bits: u32) -> f64 {
    if num.sign() == Sign::NoSign { return 0.0; }
    let (negative, mut x): (bool, BigInt) = (num.sign() == Sign::Minus, num.magnitude().clone().into());
    let spare = trailing_zeros(&x).min(bits);
    x >>= spare;
    let bits = bits - spare;
    let billion = BigInt::from(1_000_000_000);
    let seconds = if bits == 0 {
        if x.bits() <= 62 && (&x % &billion).sign() == Sign::NoSign { (x / billion).to_f64().unwrap_or(f64::INFINITY) } else { x.to_f64().unwrap_or(f64::INFINITY) / 1e9 }
    } else {
        // Over 2^bits × 10^9, in lowest terms: the numerator is odd by now, so only fives are shared.
        let mut y = billion << bits;
        let five = BigInt::from(5);
        for _ in 0..9 {
            if (&x % &five).sign() != Sign::NoSign { break; }
            x /= &five;
            y /= &five;
        }
        fdiv(&x, &y)
    };
    if negative { -seconds } else { seconds }
}

fn trailing_zeros(x: &BigInt) -> u32 {
    x.trailing_zeros().map_or(0, |zeros| zeros.min(u64::from(u32::MAX)) as u32)
}

impl Instant {
    pub fn from_micros(micros: i64) -> Instant {
        Instant { num: BigInt::from(micros) * 1000, bits: 0 }
    }

    /// A checkpoint of the engine's schedule before it is rounded.
    pub fn of(checkpoint: &Unrounded) -> Instant {
        checkpoint.terms.iter().fold(Instant::from_micros(checkpoint.base_us), |instant, (float, times)| instant.plus(*float, *times))
    }

    /// `self + float`, `times` times over: exact.
    fn plus(mut self, float: f64, times: i64) -> Instant {
        // A span `Bot::unrendered` let through is a number; what is not adds nothing.
        let Some((whole, power)) = mantissa(float) else { return self };
        let added = BigInt::from(whole) * times * 1_000_000_000_i64;
        if power >= 0 {
            self.num += added << (power as u32 + self.bits);
        } else {
            let needed = power.unsigned_abs();
            if needed > self.bits {
                self.num <<= needed - self.bits;
                self.bits = needed;
            }
            self.num += added << (self.bits - needed);
        }
        self
    }

    /// The microsecond this instant is in: what a `datetime(6)` column keeps, and where `Time#iso8601` cuts.
    pub fn floor_micros(&self) -> i64 {
        let unit = BigInt::from(1000) << self.bits;
        let mut micros = &self.num / &unit;
        if self.num.sign() == Sign::Minus && (&micros * &unit) != self.num { micros -= 1; }
        micros.to_i64().unwrap_or(if self.num.sign() == Sign::Minus { i64::MIN } else { i64::MAX })
    }

    /// Time#to_f.
    pub fn to_f(&self) -> f64 {
        nanoseconds_to_f(&self.num, self.bits)
    }

    /// `self - earlier`, as Time#- gives it: a Float of seconds.
    pub fn since(&self, earlier: &Instant) -> f64 {
        let bits = self.bits.max(earlier.bits);
        nanoseconds_to_f(&((&self.num << (bits - self.bits)) - (&earlier.num << (bits - earlier.bits))), bits)
    }

    /// The time 2.x holds the job of this checkpoint at, in microseconds. ActiveJob hands its
    /// adapter `wait_until.to_f`, Solid Queue reads the Float back with `Time.at`, and the column
    /// keeps six decimals, cut off. So the Float is taken of the checkpoint as it is, with whatever
    /// lies below the microsecond, and a checkpoint whose seconds are not a Float's comes out up to
    /// a microsecond early. The countdown prints whole seconds and is the same either way; the
    /// progress bar's width is a quotient of such times printed to sixteen digits, and is 2.x's
    /// only with this.
    pub fn held_micros(&self) -> i64 {
        let seconds = self.to_f();
        let whole = seconds.floor();
        (whole as i64).saturating_mul(1_000_000).saturating_add(((seconds - whole) * 1_000_000.0).floor() as i64)
    }
}

/// Automation::Schedulable#progress_percentage times 100, as the bar's width prints it: a Float,
/// or the Integer 0 when there is no span to measure.
pub fn progress_width(now: DateTime<Utc>, start: Option<&Instant>, end: Option<DateTime<Utc>>) -> String {
    let (now, end) = (Instant::from_micros(now.timestamp_micros()), end.map(|end| Instant::from_micros(end.timestamp_micros())));
    match (start, end) {
        (Some(start), Some(end)) if end.since(start) > 0.0 => float_to_s(now.since(start) / end.since(start) * 100.0),
        _ => "0".to_string(),
    }
}

struct Countdown {
    /// A scheduled bot, not a retrying one, with funds enough (D-LOW-FUNDS-STATUS): its countdown reads in green.
    scheduled: bool,
    end: Option<String>,
    prefix: Option<String>,
}

/// The progress bar's fill. A bot that is not scheduled keeps one at 0 width, without the min-width
/// and the times, so the controller shrinks the bar it replaces.
struct Fill {
    scheduled: bool,
    width: String,
    start: Option<String>,
    end: Option<String>,
}

#[derive(Template)]
#[template(path = "bots/status/_progress_bar.html")]
struct Progress {
    id: String,
    /// None for a signal bot, which has no schedule to fill the bar with.
    fill: Option<Fill>,
}

#[derive(Template)]
#[template(path = "bots/status/_status_bar.html")]
struct Bar<'a> {
    v: &'a Ctx,
    id: String,
    active: bool,
    executing: bool,
    text: Option<String>,
    dots: bool,
    /// A working signal bot: "Listening", its dots right after it.
    listening: bool,
    countdown: Option<Countdown>,
    /// No working key: `new_bot_add_api_key_path`, for the Connect that stands beside "Disconnected".
    connect: Option<String>,
}

enum Button {
    Reactivate,
    Stop,
    /// A stopped bot that has run before: Start opens the "start now or wait" modal. Disabled when it may not start.
    Restart(bool),
    Start(bool),
}

#[derive(Template)]
#[template(path = "bots/status/_status_button.html")]
struct ButtonView<'a> {
    v: &'a Ctx,
    csrf: &'a str,
    id: String,
    /// `bot_path(bot)`, which every action of the button extends.
    path: String,
    button: &'a Button,
    /// The button's classes: small rbuttons on a tile, full-size ones on the bot page.
    class: String,
    /// The bot page's wrapper drops the secondary button's outline; the tile's has no class.
    tile: bool,
    /// Bot#start_blocked_by_unavailable_ticker?, said beside a Start that cannot start (a signal bot's ticker).
    hint: Option<String>,
}

impl ButtonView<'_> {
    fn render_for(v: &Ctx, csrf: &str, bot: &Bot, button: &Button, tile: bool, hint: Option<String>) -> Result<String, WebError> {
        let size = if tile { "rbutton rbutton--small" } else { "rbutton" };
        let class = match button {
            Button::Reactivate => format!("{size} rbutton--success"),
            Button::Stop if tile => format!("{size} rbutton--stop"),
            Button::Stop => format!("{size} rbutton--secondary"),
            Button::Restart(false) | Button::Start(false) => format!("{size} rbutton--start"),
            Button::Restart(true) | Button::Start(true) if tile => format!("{size} rbutton--start rbutton--disabled"),
            Button::Restart(true) | Button::Start(true) => format!("{size} rbutton--disabled"),
        };
        let id = bot.dom_id(if tile { "tile_status_button" } else { "status_button" });
        Ok(ButtonView { v, csrf, id, path: v.path(&format!("/bots/{}", bot.id)), button, class, tile, hint }.render()?)
    }
}

/// `Instant::held_micros` of a time on the microsecond grid.
pub fn job_time_us(checkpoint_us: i64) -> i64 {
    Instant::from_micros(checkpoint_us).held_micros()
}

/// When the bot acts next: 2.x's `next_action_job_at`, the time its scheduled job waits for. After
/// every tick that is the next interval checkpoint, and the engine's schedule gives the same
/// instant. A bot parked on a closed market waits for the venue clock's next_open: the engine holds
/// it until then (engine::clock::gate, tick::park), as 2.x enqueues its job then, and the park
/// records that instant in its market_closed activity, which is read here. One time is in no row and
/// so is not known here: a retry the engine has in hand (a listed divergence in rust/tests/pages.rs).
///
/// 2.x has no time either while a tick is due or in hand: its job is then ready, claimed or
/// blocked, no longer scheduled (Automation::Schedulable#next_action_job_at). There is no job table
/// here, so a current persisted engine wait takes precedence; otherwise "due" is read from the row:
/// the checkpoint has come and the bot has not acted on it.
pub fn next_action_at(c: &Connection, bot: &Bot, now: DateTime<Utc>) -> Result<Option<DateTime<Utc>>,WebError> {
    let parked = bot.transient.get("waiting_for_market_open").is_some_and(|flag| !flag.is_null() && flag != &serde_json::Value::Bool(false));
    if bot.working() && bot.transient.contains_key("rust_defer_until") {
        let mut scheduled = crate::engine::model::load_bot(c, bot.id)?;
        // A refused form can render unsaved settings/transient data. Validate the wait against the
        // displayed schedule, and discard it if that form moved the start away from the stored run.
        scheduled.settings = serde_json::Value::Object(bot.settings.clone());
        scheduled.transient = serde_json::Value::Object(bot.transient.clone());
        if let Some((until, schedule)) = scheduled.rust_defer()? {
            if scheduled.started_at_us()? == bot.started_at.map(|at| at.timestamp_micros())
                && scheduled.schedule_key()?.as_ref() == Some(&schedule)
                && crate::engine::model::wait_is_current(c, &scheduled.transient["rust_defer_until"])? {
                if let Some(until) = DateTime::from_timestamp_micros(until).filter(|until| *until > now) { return Ok(Some(until)); }
                // An ended wait (including run_now) is due even if last_action_job_at looks current, unless the
                // tick it released parked on a closed market (park runs before the wait is removed): then the open.
                if !parked { return Ok(None); }
            }
        }
    }
    if parked {
        // The flag is cleared by the first tick that finds the market open, so the latest park is the one it stands for.
        let details: Option<String> = c.query_row("SELECT details FROM bot_activity_logs WHERE bot_id = ?1 AND event = 'market_closed' ORDER BY id DESC LIMIT 1",
                                                  [bot.id], |r| r.get(0)).optional()?;
        let Some(details) = details else { return Ok(None) };
        let details: serde_json::Value = serde_json::from_str(&details).map_err(|e| super::data(format!("market_closed details: {e}")))?;
        let open = crate::codec::optional_time(details.get("next_market_open_at")).map_err(|e| super::data(format!("{e:?}")))?;
        // Once it has come, 2.x's job is due (ready or claimed): no longer scheduled.
        return Ok(open.filter(|open| *open > now));
    }
    let Some(checkpoints) = bot.checkpoints(now)? else {return Ok(None)};
    let due = match bot.last_action_job_at()? {
        // Bot::ActionJob writes `last_action_job_at` as it starts a tick: an older one means the last checkpoint's tick has not
        // started. The stored time is cut to the millisecond and a checkpoint is not, so the two are compared in milliseconds,
        // as the engine compares them (engine::run): a tick that began within its checkpoint's millisecond has begun.
        Some(acted) => acted.timestamp_millis() < checkpoints.last_us.div_euclid(1000),
        // A start clears it: until the first tick runs, a bot whose start has come is due.
        None => bot.anchor()?.is_some_and(|anchor| anchor <= now),
    };
    // On the grid to the microsecond, the checkpoint is this instant.
    if due || checkpoints.next_us <= now.timestamp_micros() { return Ok(None); }
    // The job is enqueued for the checkpoint as it is before any rounding.
    let Some((next, _)) = bot.unrounded(now)? else {return Ok(None)};
    Ok(DateTime::from_timestamp_micros(Instant::of(&next).held_micros()))
}

/// D-LOW-FUNDS-STATUS: Bot::Fundable#funds_are_low? read from the synced balances, never a live call: the quote asset's
/// free balance under `quote_amount / interval × 3 days`, or what the spending cap still allows when less
/// (accounting::funds_buffer, D-FUNDS-BUFFER-CAP). Only from a complete balance sync by
/// the user's current reading key on this venue (sync::cache::stale) whose job left nothing incomplete (it marks the job
/// before fetching, while the stamp turns incomplete only before writes); there a missing row is 0, as a sync deletes
/// zero balances. Never synced, interrupted or by a replaced key: not said. Alpaca spends buying power, which no sync
/// stores, so it is never said there; nor for a selling bot, which spends base.
pub fn low_funds(c: &Connection, bot: &Bot) -> Result<bool, WebError> {
    if bot.selling() || bot.kind == Kind::Signal || bot.exchange.class == "Exchanges::Alpaca" { return Ok(false); }
    let Some(quote) = bot.quote_asset.as_ref() else { return Ok(false) };
    // #710 slice 5: the bot's account's balances, key and provenance.
    let Some(account) = crate::identity::Account::of_bot(c, bot.id)? else { return Ok(false) };
    let Some(account) = crate::identity::AccountRow::of(c, &account)? else { return Ok(false) };
    let Some(key) = crate::sync::cache::reading_key(c, &account)? else { return Ok(false) };
    if crate::sync::cache::stale(c, account.user_id, &crate::tracker::Scope::Account(account))? { return Ok(false); }
    if crate::jobs::state::read(c, crate::sync::jobs::BALANCE_SYNC, Some(&key.to_string())).map_err(super::data)?.incomplete_since.is_some() { return Ok(false); }
    let free = c.query_row("SELECT free FROM exchange_account_balances WHERE account_id = ?1 AND user_id = ?2 AND asset_id = ?3", [account.id, account.user_id, quote.id],
                           |r| Ok(crate::v2::from_sql(r.get_ref(0)?))).optional()?
        .map(|free| free.map_err(|e| super::data(format!("{e:?}")))).transpose()?.flatten().unwrap_or_else(crate::v2::BigDec::zero);
    let buffer = crate::engine::accounting::funds_buffer(bot.number("quote_amount").map_or(0.0, |n| n.to_f()), bot.text("interval"),
                                                         crate::engine::accounting::web_funds_cap_left(c, bot)?)?;
    Ok(free < buffer)
}

/// Whether the engine's tick would refuse this bot for stale reference data or a stale ledger (tick.rs, staleness::stale).
fn held_stale(c: &Connection, id: i64, now: DateTime<Utc>) -> Result<bool, WebError> {
    let bot = crate::engine::model::load_bot(c, id).map_err(|e| super::data(format!("{e:?}")))?;
    Ok(crate::engine::staleness::stale(c, &bot, now).map_err(|e| super::data(format!("{e:?}")))?.is_some())
}

pub struct Status {
    pub bar: String,
    pub progress: String,
    /// The bot page's Start/Stop and the tile's: two targets, so a broadcast replaces both.
    pub button: String,
    pub tile_button: String,
    /// What the start validation found: the forms below print its messages under their fields.
    pub check: Option<start::Check>,
}

pub fn render(c: &Connection, ctx: &Ctx, csrf: &str, bot: &Bot, market_data_configured: bool) -> Result<Status, WebError> {
    render_unsaved(c, ctx, csrf, bot, None, market_data_configured)
}

/// `render` of a bot an update refused (`stored` is the row it left unchanged): its Start asks the unsaved record.
pub fn render_unsaved(c: &Connection, ctx: &Ctx, csrf: &str, bot: &Bot, stored: Option<&Bot>, market_data_configured: bool) -> Result<Status, WebError> {
    let t = |key: &str| i18n::text(ctx.locale, key, &[]);
    // When the bot acts next and since when it has waited: 2.x's `next_action_job_at` and `progress_start_time`.
    let timing = || -> Result<(Option<Instant>, Option<DateTime<Utc>>), WebError> {
        // `last_action_job_at || last_interval_checkpoint_at`: the second is not on the microsecond grid, and 2.x measures from where it is.
        let start = bot.last_action_job_at()?.map(|at| Instant::from_micros(at.timestamp_micros())).or(bot.unrounded(ctx.now)?.map(|(_, last)| Instant::of(&last)));
        Ok((start, next_action_at(c, bot, ctx.now)?))
    };
    // _progress_bar.html.erb asks only whether the bot is scheduled, whatever the status bar says.
    let signal = bot.kind == Kind::Signal;
    let scheduled_timing = if bot.status == BotStatus::Scheduled && !signal { Some(timing()?) } else { None };
    let fill = match scheduled_timing.as_ref() {
        Some((start, end)) => Fill {
            scheduled: true,
            width: progress_width(ctx.now, start.as_ref(), *end),
            start: start.as_ref().and_then(|start| DateTime::from_timestamp_micros(start.floor_micros())).map(iso8601), end: end.map(iso8601),
        },
        None => Fill { scheduled: false, width: "0".into(), start: None, end: None },
    };
    let (mut text, mut dots, mut countdown, mut connect, mut listening, mut low, mut setting) = (None, false, None, None, false, false, false);
    match bot.status {
        BotStatus::Archived => text = Some(t("bot.status.archived")),
        _ if !bot.exchange.retired() && !bot.api_key_correct() => connect = Some(ctx.path(&format!("/bots/{}/add_api_key/new", bot.id))),
        _ if crate::engine::composition::selling_request(bot.transient.get("liquidation_selling_since").unwrap_or(&serde_json::Value::Null),ctx.now) => (text,setting) = (Some(t("bot.liquidation.selling")),true),
        // D-6C-6: a Yes is waiting for the engine or running, until the engine compare-clears it.
        _ if bot.transient.get(crate::engine::redeploy::REQUEST_KEY).is_some_and(serde_json::Value::is_object) => (text,setting) = (Some(t("bot.redeploy.started")),true),
        BotStatus::Executing => text = Some(t("bot.status.setting_orders")),
        _ if bot.excess_members() > 0 => {
            text = Some(i18n::text(ctx.locale, "bot.dca_multi_asset.too_many_assets", &[("count", i18n::Arg::Count(bot.excess_members() as i64))]));
        }
        _ if bot.kind == Kind::Basket && !bot.allocations_balanced() => text = Some(t("bot.dca_multi_asset.normalize_first")),
        BotStatus::Stopped => {
            text = Some(match bot.stop_message_key.as_deref().filter(|key| !key.trim().is_empty()) {
                // PLAN-B2 r1.12: a bot a takeover set aside says why, from the reasons it carries.
                Some(crate::engine::set_aside::STOP_KEY) => format!("{}: {}", t("bot.status.paused"), crate::engine::set_aside::message(ctx.locale,
                    &crate::engine::set_aside::reasons(bot.transient.get(crate::engine::set_aside::KEY)).unwrap_or_default())),
                Some(key) => format!("{}: {}", t("bot.status.paused"), t(key)),
                None => t("bot.status.paused"),
            });
        }
        BotStatus::Waiting => (text, dots) = (Some(t("bot.status.waiting")), true),
        // D-PENDING-MARKET-SETTING: 2.x's market order is final within its run, under "Setting orders…"; one still settling
        // after the run (ZERO_FILL_SETTLE) keeps that text until it is final (orders::PENDING_MARKET), not the schedule's.
        BotStatus::Scheduled | BotStatus::Retrying if bot.has_pending_market_orders => (text, setting) = (Some(t("bot.status.setting_orders")), true),
        BotStatus::Scheduled if signal => listening = true,
        BotStatus::Scheduled | BotStatus::Retrying => {
            let scheduled = bot.status == BotStatus::Scheduled;
            let end = match &scheduled_timing { Some((_, end)) => *end, None => timing()?.1 };
            // Past due and not placed: the engine refuses a tick on stale reference data (staleness::stale) and keeps the
            // bot scheduled, so the countdown would sit at 0s with no reason. Asked only when overdue, which is rare.
            if end.is_some_and(|end| end <= ctx.now) && held_stale(c, bot.id, ctx.now)? {
                (text, dots) = (Some(t("bot.status.data_stale")), true);
            } else {
                let failure = bot.last_order.as_ref().filter(|order| order.failed).and_then(|order| humanized_error(bot, &order.error_messages, ctx.locale));
                let prefix = if !scheduled {
                    Some(match failure {
                        Some(error) => format!("{} - {}", i18n::text(ctx.locale, "bot.messages.failed_status_bar_explanation", &[("error_message", i18n::Arg::Text(&error))]), t("bot.status.next_try")),
                        None => t("bot.status.next_try"),
                    })
                } else {
                    let closed = bot.transient.get("waiting_for_market_open").filter(|flag| !flag.is_null() && **flag != serde_json::Value::Bool(false)).map(|_| t("bot.status.market_closed"));
                    low = low_funds(c, bot)?;
                    match (closed, low) {
                        (Some(closed), true) => Some(format!("{closed} · {}", t("bot.status.low_funds"))),
                        (None, true) => Some(t("bot.status.low_funds")),
                        (closed, false) => closed,
                    }
                };
                countdown = Some(Countdown { scheduled: scheduled && !low, end: end.map(iso8601), prefix });
            }
        }
        BotStatus::Created | BotStatus::Deleted => {}
    }
    let bar = Bar { v: ctx, id: bot.dom_id("status_bar"), active: bot.status == BotStatus::Scheduled && !setting, executing: bot.status == BotStatus::Executing || setting, text, dots, listening, countdown, connect }.render()?;
    let progress = Progress { id: bot.dom_id("progress_bar"), fill: (!signal).then_some(fill) }.render()?;
    // _status_button.html.erb runs `bot.invalid?(:start)` whatever the status, and the errors it leaves are printed
    // under their fields by the settings rendered after it. A signal bot's are printed nowhere.
    let check = if signal { start::Check { invalid: super::signal::start_invalid(c, bot)?, ..Default::default() } }
                else { start::check_unsaved(c, bot, stored, ctx.now, market_data_configured, ctx.locale)? };
    let disabled = check.invalid || !bot.api_key_correct();
    let button = match bot.status {
        BotStatus::Archived => Button::Reactivate,
        BotStatus::Stopped | BotStatus::Created if bot.restarting() => Button::Restart(disabled),
        BotStatus::Stopped | BotStatus::Created => Button::Start(disabled),
        _ => Button::Stop,
    };
    // Only a signal bot lists its ticker for the hint (Bots::Signal#tickers_for_start); the other types list none.
    let hint = (signal && matches!(bot.status, BotStatus::Stopped | BotStatus::Created) && super::signal::start_blocked(bot))
        .then(|| i18n::text(ctx.locale, "errors.bots.exchange_asset_mismatch", &[("exchange_name", i18n::Arg::Text(&bot.exchange.label().plain()))]));
    let tile_button = ButtonView::render_for(ctx, csrf, bot, &button, true, hint.clone())?;
    let button = ButtonView::render_for(ctx, csrf, bot, &button, false, hint)?;
    Ok(Status { bar, progress, button, tile_button, check: Some(check) })
}

/// ActionCable rendering has no browser session. Turbo uses the receiving page's CSRF header.
pub(super) fn broadcast(c: &Connection, ctx: &Ctx, bot: &Bot, configured: bool) -> Result<Status, WebError> {
    let mut state = render(c, ctx, "", bot, configured)?;
    for button in [&mut state.button, &mut state.tile_button] {
        *button = button.replace("<input type=\"hidden\" name=\"authenticity_token\" value=\"\" />", "");
    }
    Ok(state)
}
