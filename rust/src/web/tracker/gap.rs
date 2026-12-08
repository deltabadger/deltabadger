//! GET /tracker/history_gap?exchange_id=N (Rust only, 3.0): why a venue's history is incomplete, what the tracker
//! found, and how to import the rest. The evidence is the stored gap (tracker::gaps), read as the page reads it; the
//! steps and the import button depend only on whether the venue has a reading key now.
use super::{auth, layout, App, Ctx, WebError};
use crate::figures::{dec::Dec, totals::Denomination};
use crate::tracker::{cache, gaps, import::run};
use crate::web::i18n::{self, escape, Arg};
use askama::Template;
use axum::{extract::{Extension, State}, http::header, response::{IntoResponse, Response}};
use rusqlite::{Connection, OptionalExtension};

/// The CSV examples: an old swap, a recent Convert (or HF) swap, a deposit on its own. `{v}` is the venue's name_id.
const HEADER: &str = "date,type,base_currency,base_amount,quote_currency,quote_amount,fee_currency,fee_amount,exchange,tx_id,group_id,description";
const HEADER_NUMBERED: &str = "date,type,base_currency,base_amount,quote_currency,quote_amount,fee_currency,fee_amount,exchange,tx_id,group_id,description,account";
fn numbered(row: &str, number: Option<i64>) -> String { number.map_or_else(|| row.to_string(), |n| format!("{row},{n}")) }
const EXAMPLES: [(&str, &[&str]); 3] = [
    ("swap", &["2022-05-10T12:00:00Z,swap_out,BTC,0.5,,,,,{v},,{v}-2022-05-10,", "2022-05-10T12:00:00Z,swap_in,ETH,7.4,,,,,{v},,{v}-2022-05-10,"]),
    ("convert", &["2026-09-20T08:00:00Z,swap_out,USDT,500,,,,,{v},,{v}-convert-1,", "2026-09-20T08:00:00Z,swap_in,SOL,3.1,,,,,{v},,{v}-convert-1,"]),
    ("deposit", &["2023-01-05T10:00:00Z,deposit,BTC,0.25,,,,,{v},,,"]),
];

/// The rows each example puts in a file, for the test that imports them.
#[doc(hidden)]
pub fn examples(name_id: &str) -> Vec<String> {
    EXAMPLES.iter().flat_map(|(_, rows)| rows.iter().map(|r| r.replace("{v}", name_id))).collect()
}
#[doc(hidden)]
pub const CSV_HEADER: &str = HEADER;

struct Example { caption: String, rows: String }
struct KeyFix { href: String, label: String }

#[derive(Template)]
#[template(path = "tracker/history_gap.html")]
struct Modal<'a> { v: &'a Ctx, title: String, why: Vec<String>, evidence: Vec<String>, steps: Vec<String>, examples: Vec<Example>, header: &'static str, eligible: bool, cannot: String, fixes: Vec<KeyFix>, import: String }

/// The line's words, escaped: the coins found (up to three, largest first, a coin both arrived and opened once), or
/// that the venue's history has periods no read covered. The wording is the whole gap's: any arrival or unread period
/// says history is missing; openings alone say their cost was estimated (each is valued at its first recorded day's price).
pub fn gap_summary(ctx: &Ctx, gap: &gaps::StoredGap) -> String {
    let mut coins: Vec<(&str, Dec)> = vec![];
    for n in gap.notes.iter().filter(|n| matches!(n.kind, "arrived" | "opened")) {
        match coins.iter_mut().find(|(s, _)| *s == n.symbol) {
            Some((_, sum)) => if let Ok(more) = &*sum + &n.amount { *sum = more },
            None => coins.push((&n.symbol, n.amount.clone())),
        }
    }
    if coins.is_empty() { return i18n::t(ctx.locale, "tracker.history_gap.row_unread", &[("exchange", Arg::Text(&gap.name))]); }
    // Unread periods are history known to be missing too: only openings alone are a matter of cost.
    let missing = gap.arrived.is_positive() || gap.notes.iter().any(|n| n.kind == "arrived") || !gap.unread.is_empty() || gap.more_unread;
    coins.sort_by(|a, b| b.1.cmp(&a.1));
    let mut symbols = coins.iter().take(3).map(|(s, _)| *s).collect::<Vec<_>>().join(", ");
    if coins.len() > 3 { symbols.push_str(&i18n::text(ctx.locale, "tracker.history_gap.row_more", &[])); }
    let key = if missing { "tracker.history_gap.row_coins" } else { "tracker.history_gap.row_costs" };
    i18n::t(ctx.locale, key, &[("symbols", Arg::Text(&symbols))])
}

/// The modal lists this many unread periods; the rest are said to follow.
const SHOWN_SPANS: usize = 5;

pub async fn show(State(app): State<App>, Extension(ctx): Extension<Ctx>) -> Result<Response, WebError> {
    let Some(owner) = ctx.user().map(|u| u.id) else { return Ok(auth::unauthenticated(&ctx)) };
    app.db(move |c| super::read::only(c, |c| render(c, &ctx, owner))).await
}

/// The modal for the signed-in `owner`, in one read: 404 for an exchange the user has neither a key nor rows on.
#[doc(hidden)]
pub fn render(c: &Connection, ctx: &Ctx, owner: i64) -> Result<Response, WebError> {
    if c.is_autocommit() { let tx = c.unchecked_transaction()?; let out = render(&tx, ctx, owner)?; tx.commit()?; return Ok(out); }
    // #710 slice 5: the line's account (`account_id`), or its exchange's number 1 (`exchange_id`, every number-1 line's link).
    let scope = match super::scope::read(c, ctx, owner)? { Ok(crate::tracker::Scope::All) | Err(_) => return Ok(layout::missing()), Ok(scope) => scope };
    let Some(exchange) = scope.exchange() else { return Ok(layout::missing()) };
    // The venue, whether it has a trading key of the user's (the key-fix links), and whether the user has it at all.
    // Named by its account (#710 slice 6): a stand-in is its exchange's only account.
    let placed = scope.account().filter(|a| a.placed());
    let account = placed.as_ref().map_or_else(|| "NULL".to_string(), |a| a.id.to_string());
    // #710 7a §3: the line's account's keys (a stand-in's: its exchange's).
    let own = match &placed { Some(a) => format!(" AND {} = {}", crate::identity::key_account_sql("api_keys"), a.id), None => String::new() };
    let venue: Option<(String, String, Option<bool>, bool)> = c.query_row(&format!(
        "SELECT {}, e.type, (SELECT MAX(key_type = 0) FROM api_keys WHERE user_id = ?1 AND exchange_id = e.id AND key_type != 1{own}), \
         EXISTS(SELECT 1 FROM api_keys WHERE user_id = ?1 AND exchange_id = e.id) OR EXISTS(SELECT 1 FROM account_transactions WHERE user_id = ?1 AND exchange_id = e.id) \
         FROM exchanges e WHERE e.id = ?2", crate::identity::plain_label_sql("e.name", &account)), rusqlite::params![owner, exchange], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).optional()?;
    let Some((name, kind, trading, _)) = venue.filter(|v| v.3) else { return Ok(layout::missing()) };
    let reading = run::reading(c, owner).map_err(|e| WebError::Config(e.0))?;
    let entry = crate::figures::budget::within(|| cache::read_published(c, owner, ctx.app.now())).map_err(|_| super::row::invalid())?;
    let from = match &entry { cache::Published::Warm { from, .. } => Some(from.clone()), _ => None };
    // While an account's history is not complete, no evidence is stated: the page withholds what the history decides.
    let paused = !crate::sync::cache::incomplete(c, owner).map_err(|_| super::row::invalid())?.is_empty();
    let found = if paused { vec![] } else { gaps::read(c, owner, &scope, from.as_ref(), Some(&reading)).unwrap_or_else(|e| {
        crate::engine::log(&format!("[tracker] history gap for user {owner} not read: {}", crate::tracker::jobs::message(e))); vec![]
    }) };
    let user = ctx.user().ok_or_else(super::row::invalid)?;
    let hidden = user.hide_balances;
    let named = [("exchange", Arg::Text(&name))];
    let t = |key: &str| i18n::t(ctx.locale, &format!("tracker.history_gap.{key}"), &named);
    let mut evidence = vec![];
    if let Some(gap) = found.first() {
        let usd = Denomination { currency: "USD".into(), rate: Dec::one() };
        let den = super::fx::held(&ctx.app, c, owner)?.denomination(c, owner, ctx.app.now().timestamp())?.unwrap_or(usd);
        for note in &gap.notes { evidence.push(escape(&super::populated::note_text(ctx, note, &den, hidden)?)); }
        // A span is half-open: its last day is the day of its last second, in the user's zone as the table dates rows.
        for (from, to) in gap.unread.iter().take(SHOWN_SPANS) {
            let last = (*to - chrono::Duration::seconds(1)).max(*from);
            let (first, last) = (crate::web::format::table_date(*from, &user.time_zone), crate::web::format::table_date(last, &user.time_zone));
            evidence.push(if first == last { i18n::t(ctx.locale, "tracker.history_gap.unread_day", &[("from", Arg::Text(&first))]) }
                          else { i18n::t(ctx.locale, "tracker.history_gap.unread_span", &[("from", Arg::Text(&first)), ("to", Arg::Text(&last))]) });
        }
        if gap.unread.len() > SHOWN_SPANS || gap.more_unread { evidence.push(t("unread_more")); }
    }
    let (why, steps): (&[&str], &[&str]) = match kind.as_str() {
        crate::venue::kucoin::KUCOIN => (&["why_kucoin_reach", "why_kucoin_hf_convert", "why_kucoin_transfers"], &["steps_kucoin_1", "steps_kucoin_2", "steps_kucoin_3"]),
        crate::venue::binance::BINANCE => (&["why_binance"], &["steps_binance_1", "steps_binance_2", "steps_binance_3"]),
        _ => (&["why_other"], &["steps_other_1", "steps_other_2"]),
    };
    let name_id = crate::tracker::rows::name_id(&kind);
    // #710 7a §3: an account 2+'s example names its number (the importer reads a row without one as number 1).
    let number = placed.as_ref().map(|a| a.number).filter(|n| *n != 1);
    // Binance and KuCoin: their own export carries the history, so no hand-written rows are shown.
    let examples = if [crate::venue::binance::BINANCE, crate::venue::kucoin::KUCOIN].contains(&kind.as_str()) { vec![] } else {
        EXAMPLES.iter().map(|(caption, rows)| Example { caption: t(&format!("csv_example_caption.{caption}")),
                                                        rows: escape(&rows.iter().map(|r| numbered(&r.replace("{v}", &name_id), number)).collect::<Vec<_>>().join("\n")) }).collect()
    };
    let header = if number.is_some() { HEADER_NUMBERED } else { HEADER };
    // #710 7a §3: this account's reading key, or none at all (a keyless account an import made takes files too).
    let keyless: bool = match &placed { Some(_) => !c.query_row(&format!("SELECT EXISTS(SELECT 1 FROM api_keys WHERE user_id = ?1 AND exchange_id = ?2{own})"), [owner, exchange], |r| r.get(0))?, None => false };
    let eligible = keyless || reading.iter().any(|k| k.exchange_id == exchange && (placed.is_none() || k.account_id == placed.as_ref().map(|a| a.id)));
    // As tracker/_key_fix_buttons picks them: a trading key is replaced, or a tracker key added beside it; a tracker
    // key is replaced; a venue with no key gets one.
    // #710 7a §2: the line's account, named while its exchange has 2+ live accounts.
    let target = crate::web::settings::keys::target_query(c, scope.account().filter(|a| a.placed()).map(|a| a.id))?;
    let link = |key_type: &str, label: &str| KeyFix { href: escape(&ctx.path(&format!("/tracker/add_api_key/new?exchange_id={exchange}&key_type={key_type}{target}"))), label: i18n::t(ctx.locale, label, &named) };
    let fixes = if eligible { vec![] } else {
        match trading {
            // D-ALPACA-ONE-KEY: Alpaca's one key is the trading key; there is no second key to add beside it.
            Some(true) if kind == crate::sync::ALPACA => vec![link("trading", "tracker.replace_trading_key")],
            Some(true) => vec![link("trading", "tracker.replace_trading_key"), link("read_only", "tracker.add_tracker_key")],
            Some(false) => vec![link("read_only", "tracker.replace_tracker_key")],
            None => vec![link("read_only", "tracker.add_tracker_key")],
        }
    };
    let body = Modal { v: ctx, title: t("title"), why: why.iter().map(|k| t(k)).collect(), evidence, steps: steps.iter().map(|k| t(k)).collect(), examples, header,
                       eligible, cannot: t("cannot_import"), fixes, import: escape(&ctx.path("/tracker/import/new")) }.render()?;
    Ok(([(header::CONTENT_TYPE, "text/html; charset=utf-8")], body).into_response())
}
