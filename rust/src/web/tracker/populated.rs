//! The populated index's regions (TrackerController#index): the pending report, the venue filters, the six tiles, the
//! holdings card and the sync warnings. The chart and the record are not ported yet, so no GET serves a page with these
//! regions (`index` keeps the 501); `regions` is what that page will place, and what the grid compares with 2.x.
use crate::tracker::Scope;
use super::{fx::Prepared, Ctx, WebError};
use crate::figures::{dec::Dec, totals::Denomination};
use crate::tracker::figures::{page, Figures, Note};
use crate::web::i18n::{self, escape, Arg};
use askama::Template;
use rusqlite::{Connection, OptionalExtension};

fn invalid() -> WebError { super::row::invalid() }
fn dec(raw: &str) -> Result<Dec, WebError> { Dec::parse(raw).map_err(|_| invalid()) }
fn num<T>(r: Result<T, crate::figures::num::NumError>) -> Result<T, WebError> { r.map_err(|_| invalid()) }

/// What the page places, region by region, in 2.x's order.
pub struct Regions { pub pending: String, pub filters: String, pub notice: String, pub chart: String, pub tiles: String, pub holdings: String, pub record: String, pub warnings: String, pub bar_end: String }

/// `rescue_from Tracker::Figures::AmbiguousAssetClass`: the page is a 422 with the message.
pub enum Built { Regions(Regions), Refused(String) }

struct Venue { id: i64, name: String, kind: String }

/// A route helper's path with its query, as `url_for` writes one (keys sorted, nil values left out).
fn with_query(ctx: &Ctx, path: &str, pairs: &[(&str, Option<&str>)]) -> String {
    let pairs: Vec<(String, String)> = pairs.iter().filter_map(|(k, v)| v.map(|v| (k.to_string(), v.to_string()))).collect();
    let query = crate::web::locale::switch_query(&pairs);
    ctx.path(&if query.is_empty() { path.to_string() } else { format!("{path}?{query}") })
}

// ---- check_pending_report -------------------------------------------------------------------------------------------

/// 2.x's `to_i` on a JSON value as the settings hold it.
fn to_i(v: &serde_json::Value) -> i64 {
    match v {
        serde_json::Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(0),
        serde_json::Value::String(s) => { let t = s.trim_start(); let end = t.char_indices().find(|(i, ch)| !(ch.is_ascii_digit() || (*i == 0 && (*ch == '-' || *ch == '+')))).map_or(t.len(), |(i, _)| i); t[..end].parse().unwrap_or(0) }
        _ => 0,
    }
}
fn v2_s(v: &serde_json::Value) -> String { match v { serde_json::Value::String(s) => s.clone(), serde_json::Value::Null => String::new(), other => other.to_string() } }

/// TrackerController#check_pending_report: the pending report's refusal, else its file as an auto-download, else (this
/// build's own, D-TAX-RECONCILE) the failed alert when the slot's retained request for it failed: no file marks a failure.
pub(super) fn pending_report(c: &Connection, ctx: &Ctx, owner: i64, settings: &serde_json::Value) -> Result<String, WebError> {
    let Some(pending) = settings.get("pending_report").filter(|v| v.is_object()) else { return Ok(String::new()) };
    let truthy = |v: &serde_json::Value| !matches!(v, serde_json::Value::Null | serde_json::Value::Bool(false));
    let (country, year) = (&pending["country"], &pending["year"]);
    if !truthy(country) || !truthy(year) { return Ok(String::new()); }
    let scope = match &pending["report_scope"] { serde_json::Value::String(s) if !crate::v2::blank(s) => s.clone(), serde_json::Value::Null | serde_json::Value::Bool(false) => "crypto".into(), serde_json::Value::String(_) => "crypto".into(), other => other.to_string() };
    let tmp = &ctx.app.config.tmp_dir;
    let (country_s, year_i) = (v2_s(country), to_i(year));
    let refusal = crate::tax::job::refusal_path(tmp, owner, &country_s, year_i, &scope);
    if refusal.exists() {
        // `JSON.parse` failing reads as no refusal.
        if let Ok(refusal) = serde_json::from_slice::<serde_json::Value>(&std::fs::read(&refusal).map_err(|e| WebError::Config(e.to_string()))?) {
            refusal["symbols"].as_array().ok_or_else(invalid)?;
            let message = escape(&crate::tax::job::refusal_message(ctx.locale, &refusal));
            return Ok(Refused { message, style: "warning" }.render()?);
        }
    }
    if !crate::tax::job::report_path(tmp, owner, &country_s, year_i, &scope).exists() {
        // An install whose Rust migrations are pending has no request rows yet.
        let rows: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'rust_tax_reports')", [], |r| r.get(0))?;
        let failed: bool = rows && c.query_row("SELECT EXISTS(SELECT 1 FROM rust_tax_reports WHERE user_id = ?1 AND scope = ?2 AND country = ?3 AND year = ?4 AND state = 'failed')",
                                       rusqlite::params![owner, crate::tax::job::scope_of(&scope), country_s, year_i], |r| r.get(0))?;
        if failed { return Ok(Refused { message: escape(&i18n::text(ctx.locale, "tracker.tax_report.failed", &[])), style: "danger" }.render()?); }
        return Ok(String::new());
    }
    let url = with_query(ctx, "/tracker/download_tax_report", &[("country", Some(&country_s)), ("report_scope", Some(&scope)), ("year", Some(&v2_s(year)))]);
    Ok(format!("  <div data-controller=\"auto-download\" data-auto-download-url-value=\"{}\"></div>\n", escape(&url)))
}
#[derive(Template)]
#[template(path = "tracker/report_refused.html")]
struct Refused { message: String, style: &'static str }

// ---- the figures ----------------------------------------------------------------------------------------------------

/// What the page states from `load_ledgers` and `load_portfolio`.
struct Portfolio {
    warm: Option<page::Warm>,
    /// The scoped ledger the warm figures were computed from (`@scoped_ledger`).
    ledger: Option<Box<crate::tracker::walk::Summary>>,
    /// The warm entry's publication, which the history-gap row is read against.
    published: Option<crate::tracker::cache::Fingerprint>,
    /// The publication is only being updated (`cache::Published::Updating`): the page may re-show what it last showed.
    updating: bool,
    cold: page::Cold,
    has_keys: bool,
    never_synced: bool,
}

/// `history`: whether the publication may be read at all (no account's import is incomplete); without it the page is the
/// balances alone, and no figure the history decides is computed.
fn portfolio(c: &Connection, ctx: &Ctx, owner: i64, scope: &Scope, show_cash: bool, history: bool) -> Result<Result<Portfolio, String>, WebError> {
    let figures_error = |e: crate::figures::FiguresError| match e { crate::figures::FiguresError::Sqlite(e) => WebError::from(e), _ => invalid() };
    let cold = crate::figures::budget::within(|| page::cold(c, owner, scope, show_cash)).map_err(figures_error)?;
    let now = ctx.app.now();
    let (mut ledger, mut published) = (None, None);
    let entry = if history { crate::figures::budget::within(|| crate::tracker::cache::read_page(c, owner, now)).map_err(figures_error)? } else { crate::tracker::cache::Published::Cold };
    let from = match &entry { crate::tracker::cache::Published::Warm { from, .. } => Some(from.clone()), _ => None };
    let updating = matches!(entry, crate::tracker::cache::Published::Updating);
    let warm = match entry.scoped(scope) {
        crate::tracker::cache::State::Warm(summary) => {
            let fx = crate::figures::budget::within(|| crate::tracker::fx::FxTable::load_around(c, now.date_naive())).map_err(figures_error)?;
            match crate::figures::budget::within(|| page::warm(c, owner, scope, show_cash, &summary, &fx, now.date_naive())) {
                Ok(warm) => { ledger = Some(summary); published = from; Some(warm) }
                Err(crate::figures::FiguresError::NotComputed(message)) if message.contains("ambiguous asset class") => return Ok(Err(message)),
                Err(e) => return Err(figures_error(e)),
            }
        }
        // A ledger still warming, or one whose calculation failed: `Ledger.cached` is nil either way.
        crate::tracker::cache::State::Cold | crate::tracker::cache::State::Failed(_) => None,
    };
    // The scope's own accounts' keys, a duplicate's left out (#710, PLAN-710-6 §5.2): its balances and sync time are not
    // its survivor's, nor is another account's sync.
    // With one account per exchange, as 2.x: any of the user's keys (the recorded pages hold that).
    let counted = crate::identity::key_counted(c, owner, "k")?;
    let multi: bool = crate::identity::numbered(c)? && c.query_row("SELECT EXISTS(SELECT 1 FROM exchange_accounts WHERE user_id = ?1 AND removed_at IS NULL \
                                                                   GROUP BY exchange_id HAVING count(*) >= 2)", [owner], |r| r.get(0))?;
    let own = if multi { scope.keys("k") } else { "1".to_string() };
    let has_keys: bool = c.query_row(&format!("SELECT EXISTS(SELECT 1 FROM api_keys k WHERE k.user_id=?1 AND k.status=1 AND k.key_type!=1 AND {own} AND {counted})"), [owner], |r| r.get(0))?;
    let balances: bool = c.query_row(&format!("SELECT EXISTS(SELECT 1 FROM exchange_account_balances b WHERE b.user_id=?1 AND {} AND {} AND b.free+b.locked>0)", scope.store("b"),
                                              crate::identity::counted(c, owner, "b.account_id")?), [owner], |r| r.get(0))?;
    let marked: bool = c.query_row(&format!("SELECT EXISTS(SELECT 1 FROM api_keys k WHERE k.user_id=?1 AND k.balances_synced_at IS NOT NULL AND {own} AND {counted})"), [owner], |r| r.get(0))?;
    Ok(Ok(Portfolio { warm, ledger, published, updating, cold, has_keys, never_synced: has_keys && !balances && !marked }))
}

fn signed(d: &Dec, den: &Denomination) -> Result<String, WebError> { Ok(format!("{}{}", if d.is_negative() { "" } else { "+" }, money(d, den)?)) }
fn tone(d: &Dec) -> &'static str { if d.is_negative() { "text-danger" } else { "text-success" } }
fn money(d: &Dec, den: &Denomination) -> Result<String, WebError> { super::row::formatted(&num(d * &den.rate)?, den) }
fn plain(d: &Dec, den: &Denomination) -> Result<String, WebError> { super::row::plain(&num(d * &den.rate)?, den) }
fn no_value(reason: &str) -> String { format!("<span class=\"no-value\" title=\"{}\">—</span>", escape(reason)) }

struct Tile { label: String, hint: Option<String>, value: Option<String>, class: &'static str }
/// bots/_metrics_item, six times, in the tiles' grid.
fn render_tiles(tiles: &[Tile]) -> String {
    let mut out = String::from("<div class=\"widget data-grid data-grid--six\">\n");
    for t in tiles {
        out.push_str(&format!("    <div class=\"data-grid__item\" data-controller=\"tooltip\">\n  <div class=\"label\">\n    {}\n", t.label));
        if let Some(hint) = &t.hint {
            out.push_str(&format!("      <span class=\"data-grid__item__hint\" aria-label=\"{hint}\"\n            data-controller=\"tooltip\" data-tooltip-fixed-value=\"true\"\n            data-action=\"mouseenter->tooltip#showTooltip mouseleave->tooltip#hideTooltip\">\n        {}\n        <div class=\"tooltip tooltip--hint\">{hint}</div>\n      </span>\n", include_str!("../../../templates/svg/_24x24_info.html")));
        }
        let value = t.value.clone().unwrap_or_else(|| "<div class=\"loader--small\" style=\"position: unset; margin: 0.5rem 0 0 auto;\"></div>".into());
        out.push_str(&format!("  </div>\n  <div class=\"data-grid__item__value {}\">\n      {value}\n  </div>\n</div>\n\n", t.class));
    }
    out.push_str("  </div>\n\n    ");
    out
}

/// The six tiles. `withheld` is why no money is stated (SPEC's never-a-number rule): balances that are stale, unpriced
/// or not produced by a current key withhold what they decide (money in, value, unrealised, total); with no display rate
/// every amount is withheld, since none can be written in it.
/// `paused`: an account's history is not complete, so what the history decides is withheld, never waited for.
fn tiles(ctx: &Ctx, p: &Portfolio, den: &Denomination, withheld: Option<&str>, paused: bool) -> Result<String, WebError> {
    if ctx.user().ok_or_else(invalid)?.hide_balances { return Ok(String::new()); }
    let label = |key: &str| i18n::text(ctx.locale, key, &[]);
    let (value_label, invested_label) = (label("bot.details.stats.portfolio_value"), label("bot.details.stats.total_invested"));
    let total_hint = i18n::text(ctx.locale, "tracker.tiles.total_pnl_hint", &[("value", Arg::Text(&value_label)), ("invested", Arg::Text(&invested_label))]);
    let tile = |label: String, hint: Option<String>, value: Option<String>, class: &'static str| Tile { label: escape(&label), hint: hint.map(|h| escape(&h)), value, class };
    let reason = withheld;
    let tiles = match &p.warm {
        Some(warm) => {
            let f = &warm.figures;
            // A withheld cell states its reason.
            let cell = |blank: Option<&str>, amount: &dyn Fn(&Denomination) -> Result<String, WebError>| -> Result<Option<String>, WebError> {
                match blank { Some(r) => Ok(Some(no_value(r))), None => amount(den).map(Some) }
            };
            let toned = |blank: Option<&str>, d: &Dec| if blank.is_some() { "" } else { tone(d) };
            let received = Some(&warm.received).filter(|r| r.is_positive());
            let hint = match (received, reason) { (Some(r), None) => Some(i18n::text(ctx.locale, "tracker.tiles.received_hint", &[("received", Arg::Text(&plain(r, den)?))])), _ => None };
            vec![
                tile(invested_label, hint, cell(reason, &|den| money(&f.invested, den))?, ""),
                tile(value_label, None, cell(reason, &|den| money(&f.value, den))?, ""),
                tile(label("tracker.fees_paid"), None, cell(None, &|den| money(&f.fees, den))?, "data-grid__item__value--quiet"),
                tile(label("bot.dca_index.realised_pnl"), None, cell(None, &|den| signed(&f.realised, den))?, toned(None, &f.realised)),
                tile(label("tracker.tiles.unrealised_pnl"), None, cell(reason, &|den| signed(&f.unrealised, den))?, toned(reason, &f.unrealised)),
                tile(label("tracker.tiles.total_pnl"), Some(total_hint), cell(reason, &|den| signed(&f.total, den))?, toned(reason, &f.total)),
            ]
        }
        _ => {
            // The value is known from the balances alone; everything the history decides waits for it (or, with an
            // account's history not complete, is withheld).
            let value = match (reason, &p.cold.value) { (Some(r), _) => no_value(r), (None, Some(v)) => money(v, den)?, (None, None) => crate::web::figure::NO_VALUE.to_string() };
            let wait = paused.then(|| no_value(&label("tracker.import_stopped_tile")));
            vec![
                tile(invested_label, None, wait.clone(), ""), tile(value_label, None, Some(value), ""), tile(label("tracker.fees_paid"), None, wait.clone(), "data-grid__item__value--quiet"),
                tile(label("bot.dca_index.realised_pnl"), None, wait.clone(), ""), tile(label("tracker.tiles.unrealised_pnl"), None, wait.clone(), ""), tile(label("tracker.tiles.total_pnl"), Some(total_hint), wait, ""),
            ]
        }
    };
    Ok(render_tiles(&tiles))
}

// ---- the holdings card ----------------------------------------------------------------------------------------------

struct AssetRow { symbol: String, name: String, color: Option<String>, image: Option<String>, category: Option<String> }
fn asset_row(c: &Connection, id: i64) -> Result<AssetRow, WebError> {
    let row = c.query_row("SELECT symbol,name,color,image_url,category FROM assets WHERE id=?1", [id], |r| Ok(AssetRow { symbol: r.get::<_, Option<String>>(0)?.unwrap_or_default(), name: r.get::<_, Option<String>>(1)?.unwrap_or_default(), color: r.get(2)?, image: r.get(3)?, category: r.get(4)? })).optional()?;
    row.ok_or_else(invalid)
}

/// `holding_type_label`.
fn type_label(symbol: &str, category: Option<&str>) -> &'static str {
    if crate::tracker::stable(symbol) { return "Stable"; }
    match category { Some("Cryptocurrency") => "Crypto", Some("Stock" | "Common Stock") => "Stock", Some("ETF") => "ETF", Some("Fund") => "Fund", Some("Fiat" | "Currency") => "Cash", _ => "" }
}

/// `tracker_percent`: signed, one decimal.
fn percent_text(d: &Dec) -> Result<String, WebError> { Ok(format!("{}{}%", if d.is_negative() { "" } else { "+" }, fixed(d, 1)?)) }
fn fixed(d: &Dec, digits: i64) -> Result<String, WebError> {
    // number_with_precision writes a figure that rounds to zero without its minus.
    let text = num(d.round(digits))?.to_s_f();
    let text = if text.trim_start_matches('-').chars().all(|c| c == '0' || c == '.') { text.trim_start_matches('-').to_string() } else { text };
    let (whole, fraction) = text.split_once('.').ok_or_else(invalid)?;
    Ok(format!("{whole}.{fraction:0<width$}", width = digits as usize))
}

/// `tracker_note`: the assumption in words, its money masked while balances are hidden.
pub(super) fn note_text(ctx: &Ctx, n: &Note, den: &Denomination, hidden: bool) -> Result<String, WebError> {
    let quantity = |units: &Option<Dec>| -> Result<String, WebError> {
        if hidden && crate::tracker::cash(&n.symbol) { return Ok("•••".into()); }
        units.as_ref().map(|u| super::row::amount_text(u, &n.symbol)).transpose().map(Option::unwrap_or_default)
    };
    let exchange = n.exchange.clone().unwrap_or_else(|| i18n::text(ctx.locale, "tracker.notes.your_exchanges", &[]));
    let amount = if hidden { "•••".to_string() } else { plain(&n.amount, den)? };
    let (history, held) = (quantity(&n.history)?, quantity(&n.held)?);
    Ok(i18n::text(ctx.locale, &format!("tracker.notes.{}", n.kind), &[("symbol", Arg::Text(&n.symbol)), ("exchange", Arg::Text(&exchange)), ("history", Arg::Text(&history)), ("held", Arg::Text(&held)), ("amount", Arg::Text(&amount))]))
}

/// `value`: None for a holding with no market price, shown with no number and left out of the shares and the ring.
pub(super) struct CardRow { asset: AssetRow, value: Option<Dec>, percent: Option<Dec>, note: Option<String> }
impl CardRow {
    /// A row of the warming card (`waiting_for_ledger`): its balances' value, no cost and no note.
    pub(super) fn cold(h: &page::Holding) -> CardRow {
        CardRow { asset: AssetRow { symbol: h.symbol.clone(), name: h.name.clone(), color: h.color.clone(), image: h.image.clone(), category: h.category.clone() }, value: h.value.clone(), percent: None, note: None }
    }
}
#[derive(Template)]
#[template(path = "tracker/holding.html")]
struct RowView<'a> { v: &'a Ctx, hidden: bool, class: &'static str, symbol: String, name: String, logo: String, kind: String, color: String, share: String, percent: String, value: String, pnl: Option<(String, &'static str)>, note: Option<String> }
#[derive(Template)]
#[template(path = "tracker/holdings.html")]
struct Card<'a> { v: &'a Ctx, hidden: bool, count: usize, shares: String, arcs: Vec<super::holdings::Arc>, shown: Vec<String>, empty: Option<String>, centre: Option<(String, &'static str)>, unpriced: Option<String>, asides: Vec<String> }

/// The holdings filter's class of a row's type (3.0, Rust only): none for a type the filter has no tab for.
pub(super) fn class_of(kind: &str) -> &'static str {
    match kind { "Crypto" => "crypto", "Stock" | "ETF" | "Fund" => "stocks", "Cash" | "Stable" => "cash", _ => "" }
}

/// The holdings card, and the filter classes its rows hold.
pub(super) fn card(ctx: &Ctx, rows: Vec<CardRow>, centre: Option<Dec>, empty: Option<String>, asides: Vec<String>, den: &Denomination) -> Result<(String, Vec<&'static str>), WebError> {
    let hidden = ctx.user().ok_or_else(invalid)?.hide_balances;
    let zero = Dec::zero();
    let worth = |r: &CardRow| r.value.as_ref().unwrap_or(&zero).clone();
    let total = rows.iter().try_fold(Dec::zero(), |sum, r| &sum + &worth(r)).map_err(|_| invalid())?;
    let other = i18n::text(ctx.locale, "tracker.other", &[]);
    let mut shares: Vec<(String, Dec)> = vec![];
    let mut views = vec![];
    let mut classes = vec![];
    for r in &rows {
        let kind = type_label(&r.asset.symbol, r.asset.category.as_deref());
        let class = class_of(kind);
        if !class.is_empty() && !classes.contains(&class) { classes.push(class); }
        let group = if kind.is_empty() { other.clone() } else { kind.into() };
        if r.value.is_some() { match shares.iter_mut().find(|(k, _)| *k == group) { Some((_, v)) => *v = num(&*v + &worth(r))?, None => shares.push((group, worth(r))) } }
        let share = if total.is_positive() { num(&num(worth(r).div(&total))? * &dec("100")?)? } else { Dec::zero() };
        let color = crate::web::colors::ensure_contrast(r.asset.color.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or(crate::web::colors::NEUTRAL)).ok_or_else(invalid)?;
        views.push(RowView {
            v: ctx, hidden, class, symbol: escape(&r.asset.symbol), name: escape(&r.asset.name),
            logo: super::row::asset_logo(r.asset.image.clone(), r.asset.color.clone(), r.asset.symbol.clone(), r.asset.category.clone())?,
            kind: kind.into(), color, share: num(share.round(2))?.to_s_f(), percent: if r.value.is_some() { format!("{}%", fixed(&share, 1)?) } else { "—".into() }, value: match &r.value { Some(v) => money(v, den)?, None => "<span class=\"no-value\">—</span>".into() },
            pnl: r.percent.as_ref().map(|p| Ok::<_, WebError>((percent_text(p)?, tone(p)))).transpose()?, note: r.note.as_ref().map(|n| escape(n)),
        }.render()?);
    }
    let mut rounded = vec![];
    if total.is_positive() {
        for (label, value) in shares {
            let share = num(num(&num(value.div(&total))? * &dec("100")?)?.round(0))?;
            if !share.is_zero() { rounded.push((label, share)); }
        }
    }
    rounded.sort_by(|a, b| b.1.cmp(&a.1));
    let shares = rounded.into_iter().map(|(label, value)| format!("{label} {}%", value.to_s_f().trim_end_matches(".0"))).collect::<Vec<_>>().join(" · ");
    let slices: Vec<(Dec, Option<String>, String)> = rows.iter().filter(|r| r.value.is_some()).map(|r| (worth(r), r.asset.color.clone(), r.asset.symbol.clone())).collect();
    // The unrealised return mixes the stand-in values of unpriced rows: none is stated while any row has no price.
    let centre = if rows.iter().any(|r| r.value.is_none()) { None } else { centre };
    let html = Card {
        v: ctx, hidden, count: rows.len(), shares: escape(&shares), arcs: super::holdings::ring_of(&slices, &other)?, shown: views, empty,
        centre: centre.map(|c| Ok::<_, WebError>((percent_text(&c)?, tone(&c)))).transpose()?, unpriced: None, asides,
    }.render()?;
    Ok((html, classes))
}

/// The record's Holdings pane (3.0, Rust only): the class filter, offered with two classes or more, and the card.
pub(super) fn pane(ctx: &Ctx, card: &str, classes: &[&'static str]) -> Result<String, WebError> {
    let label = |key: &str| i18n::text(ctx.locale, key, &[]);
    let mut options = vec![super::record::option("all", label("tracker.record.all"), true)];
    for class in ["crypto", "stocks", "cash"] {
        if classes.contains(&class) { options.push(super::record::option(class, label(&format!("tracker.holdings_filter.{class}")), false)); }
    }
    let filter = if options.len() > 2 { format!("        {}
", super::record::segmented(label("tracker.holdings_filter.label"), None, true, options)?) } else { String::new() };
    Ok(format!("  <div class=\"tracker-record__pane\" data-pane=\"hold\"\n       data-controller=\"order-filter\" data-tracker--record-target=\"pane\">\n    <div class=\"tracker-record__filters filters\" data-action=\"{}\">\n{filter}    </div>\n    <div class=\"tracker-record__table\">\n{card}    </div>\n  </div>\n\n", super::record::FILTERS_ACTION))
}

/// The card of an account whose first balance sync has not completed.
pub(super) fn never_synced(ctx: &Ctx, hidden: bool) -> String {
    format!("<div class=\"widget tracker-holdings {}\">\n  <div class=\"tracker-holdings__head\">\n    <span class=\"label\">{} · 0</span>\n    <span class=\"label\"></span>\n  </div>\n\n    <p class=\"tracker-holdings__empty\">{}</p>\n\n</div>\n\n",
        if hidden { "tracker-holdings--anon" } else { "" }, ctx.t("tracker.holdings"), ctx.t("tracker.portfolio.never_synced"))
}

/// The record's Holdings pane: the card and, over its rows, the class filter.
fn holdings(c: &Connection, ctx: &Ctx, p: &Portfolio, den: &Denomination, withheld: Option<&str>) -> Result<String, WebError> {
    let (card, classes) = holdings_card(c, ctx, p, den, withheld)?;
    pane(ctx, &card, &classes)
}

fn holdings_card(c: &Connection, ctx: &Ctx, p: &Portfolio, den: &Denomination, withheld: Option<&str>) -> Result<(String, Vec<&'static str>), WebError> {
    let hidden = ctx.user().ok_or_else(invalid)?.hide_balances;
    if p.never_synced { return Ok((never_synced(ctx, hidden), vec![])); }
    // Unpriced holdings are shown, each with no number (PLAN-venue-prices S1); any other reason withholds the card.
    let reason = withheld.filter(|r| *r != page::UNPRICED);
    if let Some(reason) = reason {
        return Ok((format!("<div class=\"widget tracker-holdings\"><p class=\"tracker-holdings__empty\">{}</p></div>\n\n", escape(reason)), vec![]));
    }
    let empty = |all_cash: bool| if all_cash { Some(ctx.t("tracker.portfolio.only_cash")) } else if p.has_keys { Some(ctx.t("tracker.portfolio.no_balances")) } else { None };
    match &p.warm {
        Some(warm) => {
            let f: &Figures = &warm.figures;
            // Every note about a coin finds its row; a coin nobody holds any more gets no sentence.
            let notes_for = |symbol: &str| -> Result<Option<String>, WebError> {
                let texts = f.notes.iter().filter(|n| !n.symbol.is_empty() && n.symbol == symbol).map(|n| note_text(ctx, n, den, hidden)).collect::<Result<Vec<_>, _>>()?;
                Ok(if texts.is_empty() { None } else { Some(texts.join(" ")) })
            };
            let mut rows = vec![];
            for h in &f.holdings {
                let asset = asset_row(c, h.asset.ok_or_else(invalid)?)?;
                let note = notes_for(&asset.symbol)?;
                let (value, percent) = if h.priced { (Some(h.value.clone()), h.percent().map_err(|_| invalid())?) } else { (None, None) };
                rows.push(CardRow { asset, value, percent, note });
            }
            // Priced rows in the figures' order (by value), then the unpriced ones by symbol.
            rows.sort_by(|a, b| match (&a.value, &b.value) { (None, None) => a.asset.symbol.cmp(&b.asset.symbol), (a, b) => b.is_some().cmp(&a.is_some()) });
            let mut cost = Dec::zero();
            let mut covered = Dec::zero();
            for h in &f.holdings { if let Some(c) = &h.cost { cost = num(&cost + c)?; covered = num(&covered + &h.value)?; } }
            let centre = if cost.is_positive() { Some(num(&num(&num(covered.div(&cost))? - &Dec::one())? * &dec("100")?)?) } else { None };
            let asides = f.notes.iter().filter(|n| n.kind == "figures_disagree").map(|n| note_text(ctx, n, den, hidden).map(|t| escape(&t))).collect::<Result<Vec<_>, _>>()?;
            let empty = if rows.is_empty() { empty(warm.all_cash) } else { None };
            let (html, classes) = card(ctx, rows, centre, empty, asides, den)?;
            Ok((html + "\n\n", classes))
        }
        None => {
            let rows = p.cold.holdings.iter().map(CardRow::cold).collect::<Vec<_>>();
            let empty = if rows.is_empty() { empty(p.cold.only_cash) } else { None };
            let (html, classes) = card(ctx, rows, None, empty, vec![], den)?;
            Ok((html + "\n\n", classes))
        }
    }
}

// ---- the venue filters ----------------------------------------------------------------------------------------------

struct Chip { value: String, label: String, active: bool, href: String, broken: bool }
#[derive(Template)]
#[template(path = "tracker/filters.html")]
struct Filters<'a> { v: &'a Ctx, chips: Vec<Chip>, all_label: String, connect_href: String, end: String }
/// The bar's far end: the scope's sync state and the menu whose export carries the scope. It stands beside the venue
/// switch, outside the scope frame, so a frame load sends it again as a stream (`SCOPE_FRAME`).
#[derive(Template)]
#[template(path = "tracker/bar_end.html")]
struct BarEnd<'a> { v: &'a Ctx, csrf: String, sync: String, syncable: bool, report: bool, show_cash: bool, export_path: String }

/// The tracker's frame: the chart, the tiles and the record the venue switch scopes (3.0, Rust only).
pub const SCOPE_FRAME: &str = "tracker_scope";

/// The bar (venue switch and far end) and its far end alone.
/// One chip of the switch (#710 slice 5, §8 Q7): an account with a key or ledger rows; a number 1 with no row yet as its
/// stand-in (minus its exchange id).
struct Switched { account: i64, number: i64, shown: Option<i64>, venue: Venue }
fn accounts(c: &Connection, owner: i64) -> Result<Vec<Switched>, WebError> {
    let any = crate::venue_ids::Scope::install(c)?;
    let numbered = crate::identity::numbered(c)?;
    let key = if numbered { crate::identity::key_account_sql("k") } else { "NULL".into() };
    let numbers = if numbered { "LEFT JOIN exchange_accounts a ON a.id = n.account" } else { "LEFT JOIN (SELECT NULL AS id, NULL AS number) a ON 0" };
    let shown = crate::identity::label_number_sql(if numbered { "a.id" } else { "NULL" });
    let kept = if numbered { " UNION SELECT x.exchange_id, x.id FROM exchange_accounts x WHERE x.user_id=?1 AND x.number>1 AND x.removed_at IS NULL" } else { "" };
    let mut s = c.prepare(&format!(
        "SELECT n.account, COALESCE(a.number, 1), e.id, e.name, e.type, {shown} FROM (SELECT k.exchange_id AS exchange, COALESCE({key}, -k.exchange_id) AS account FROM api_keys k WHERE k.user_id=?1 \
         UNION SELECT t.exchange_id, COALESCE({}, -t.exchange_id) FROM account_transactions t WHERE t.user_id=?1{kept}) n JOIN exchanges e ON e.id = n.exchange \
         {numbers} ORDER BY e.name, COALESCE(a.number, 1), n.account", any.row_account("t")))?;
    let rows = s.query_map([owner], |r| Ok(Switched { account: r.get(0)?, number: r.get(1)?, shown: r.get(5)?, venue: Venue { id: r.get(2)?, name: r.get(3)?, kind: r.get(4)? } }))?.collect::<Result<Vec<_>, _>>()?;
    // #710 7a §4: one presence rule (`identity::named`, as the empty state reads it): an account 2+ is listed while something
    // names it, a key or not.
    let mut out = vec![];
    for row in rows { if row.number == 1 || row.account < 0 || crate::identity::named(c, row.account)? { out.push(row); } }
    Ok(out)
}

fn filters(c: &Connection, ctx: &Ctx, owner: i64, scope: &Scope, show_cash: bool, sync: String) -> Result<(String, String), WebError> {
    let accounts = accounts(c, owner)?;
    // The accounts with a correct reading key ("broken": none, as an exchange without a valid key was).
    let valid: Vec<i64> = {
        let key = if crate::identity::numbered(c)? { crate::identity::key_account_sql("k") } else { "NULL".into() };
        // #710 7b rule 10: a fenced key reads nothing, so its account is broken.
        let mut s = c.prepare(&format!("SELECT DISTINCT COALESCE({key}, -k.exchange_id) FROM api_keys k WHERE k.user_id=?1 AND k.status=1 AND NOT {} AND k.key_type!=1", crate::identity::fenced_sql(c, "k")?))?;
        let ids = s.query_map([owner], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?; ids
    };
    let retired = |v: &Venue| crate::web::bot::retired_type(&v.kind);
    let broken = accounts.iter().any(|a| !valid.contains(&a.account) && !retired(&a.venue));
    let mut chips = vec![];
    // `tracker_path(…, from: params[:from], to: params[:to])`: a switch keeps the window (nil left out, blank kept).
    let window = [("from", ctx.params.query("from")), ("to", ctx.params.query("to"))];
    if accounts.len() > 1 || broken {
        chips.push(Chip { value: "all".into(), label: escape(&i18n::text(ctx.locale, "tracker.filters.all", &[])), active: *scope == Scope::All, href: escape(&with_query(ctx, "/tracker", &window)), broken: false });
        for a in &accounts {
            let v = &a.venue;
            let ok = valid.contains(&a.account) || retired(v);
            // A number 1 is named by its exchange, as every chip and link was; an account 2+ by its own id.
            let (key, value, id) = if a.number == 1 { ("exchange_id", v.id.to_string(), v.id.to_string()) } else { ("account_id", format!("a{}", a.account), a.account.to_string()) };
            chips.push(Chip {
                value, label: crate::identity::Label { name: v.name.clone(), number: a.shown }.html(), active: ok && scope.account().is_some_and(|s| s.id == a.account),
                href: escape(&if ok { with_query(ctx, "/tracker", &[(key, Some(&id)), window[0], window[1]]) } else {
                    // #710 7a §2: a broken chip's Reconnect names its account while the exchange has 2+ live accounts.
                    let account = a.account.to_string();
                    with_query(ctx, "/tracker/add_api_key/new", &[("exchange_id", Some(&v.id.to_string())), ("account_id", a.shown.map(|_| account.as_str()))]) }),
                broken: !ok,
            });
        }
    }
    let pairs = super::scope::passed(ctx);
    let query = crate::web::locale::switch_query(&pairs);
    let export_path = escape(&ctx.path(&format!("/tracker/export{}", if query.is_empty() { String::new() } else { format!("?{query}") })));
    let end = BarEnd { v: ctx, csrf: ctx.csrf_token(), sync, syncable: !valid.is_empty(), report: !accounts.is_empty(), show_cash, export_path }.render()? + "\n";
    let bar = Filters { v: ctx, all_label: escape(&i18n::text(ctx.locale, "tracker.columns.exchange", &[])), chips, connect_href: ctx.path("/tracker/pick_exchange/new"), end: end.clone() }.render()?;
    Ok((bar, end))
}

// ---- the page -------------------------------------------------------------------------------------------------------

/// #710 (PLAN-710-6 §5.2): a duplicate account is left out of the figures, and the page says so: in "All" while the user
/// has one, and on the duplicate's own scope, where the notice replaces the figures (whether it does: the second value).
fn duplicate_notice(c: &Connection, ctx: &Ctx, owner: i64, scope: &Scope) -> Result<(String, bool), WebError> {
    let pairs = crate::identity::duplicates(c, owner)?;
    let shown: Vec<&(i64, i64)> = match scope {
        Scope::All => pairs.iter().collect(),
        Scope::Account(a) => pairs.iter().filter(|(d, _)| *d == a.id).collect(),
        Scope::EmptyLegacyExchange(_) => vec![],
    };
    if shown.is_empty() { return Ok((String::new(), false)); }
    // A pair joins by itself (`copies::Copies`); Settings says why only for one that waits on the user (`merge::blocked`).
    let blocked: Vec<i64> = crate::merge::blocked(c, owner)?.into_iter().map(|(d, _, _, _)| d).collect();
    let why = format!(" <a href=\"{}\" data-turbo-frame=\"_top\">{}</a>", escape(&ctx.path("/settings/api_keys")), ctx.t("tracker.merge_blocked"));
    let mut lines = String::new();
    for (d, s) in &shown {
        let link = if blocked.contains(d) { why.as_str() } else { "" };
        let (d, s) = (crate::identity::label(c, *d)?.html(), crate::identity::label(c, *s)?.html());
        lines.push_str(&format!("    <p class=\"notice__line\">{}{link}</p>\n",
                                i18n::t(ctx.locale, "tracker.duplicate_account_html", &[("duplicate", Arg::Html(&d)), ("survivor", Arg::Html(&s))])));
    }
    Ok((format!("<div class=\"widget notice\" role=\"status\">\n{lines}</div>\n"), scope.account().is_some()))
}

/// While an account's history is not complete (`sync::cache::incomplete`), no figure the history decides is right: the
/// page names each such account and why, and states what the balances say.
fn incomplete_notice(c: &Connection, ctx: &Ctx, incomplete: &[crate::sync::cache::Incomplete]) -> Result<String, WebError> {
    use crate::sync::cache::Why;
    let zone = ctx.user().map_or("UTC".to_string(), |u| u.time_zone.clone());
    let mut lines = String::new();
    for s in incomplete {
        let exchange = if s.account.id > 0 { crate::identity::label(c, s.account.id)?.html() } else {
            escape(&c.query_row("SELECT coalesce(name,'') FROM exchanges WHERE id=?1", [s.account.exchange_id], |r| r.get::<_, String>(0))?)
        };
        let line = match &s.why {
            Why::Permission(key, ledger) => permission_line(c, ctx, *key, *ledger, s.account.id, &exchange)?,
            Why::Stopped(at) => i18n::t(ctx.locale, "tracker.import_stopped_html", &[("exchange", Arg::Html(&exchange)), ("date", Arg::Text(&crate::web::format::table_date(*at, &zone)))]),
            Why::Running => i18n::t(ctx.locale, "tracker.import_running_html", &[("exchange", Arg::Html(&exchange))]),
        };
        lines.push_str(&format!("    <p class=\"notice__line\">{line}</p>\n"));
    }
    if lines.is_empty() { return Ok(String::new()); }
    Ok(format!("<div class=\"widget notice\" role=\"status\">\n{lines}</div>\n"))
}

/// The keys whose missing permission the banner over `incomplete` names, with their fix (the sync warning leaves them out).
pub(crate) fn permission_keys(incomplete: &[crate::sync::cache::Incomplete]) -> Vec<i64> {
    incomplete.iter().filter_map(|i| match i.why { crate::sync::cache::Why::Permission(k, _) => Some(k), _ => None }).collect()
}
/// `permission_keys` on the All scope's page.
pub(crate) fn bannered(c: &Connection, owner: i64) -> Result<Vec<i64>, WebError> {
    Ok(permission_keys(&crate::sync::cache::incomplete(c, owner).map_err(|_| invalid())?))
}

/// A key the venue refused a permission: the line names it (Kraken's ledger read, the one permission there is a name for,
/// when the ledger run itself was refused) and offers the new key, as the sync warning's buttons do.
fn permission_line(c: &Connection, ctx: &Ctx, key: i64, ledger: bool, account: i64, exchange: &str) -> Result<String, WebError> {
    let (trading, exchange_id, venue): (bool, i64, String) = c.query_row("SELECT k.key_type = 0, k.exchange_id, e.type FROM api_keys k JOIN exchanges e ON e.id = k.exchange_id WHERE k.id = ?1", [key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let side = if trading { "trading" } else { "read_only" };
    let named = [("exchange", Arg::Html(exchange))];
    let line = if ledger && venue == "Exchanges::Kraken" {
        let permission = ctx.t("api_key_permissions.kraken.query_ledger");
        i18n::t(ctx.locale, &format!("tracker.import_permission.kraken.{side}_html"), &[("exchange", Arg::Html(exchange)), ("permission", Arg::Html(&permission))])
    } else { i18n::t(ctx.locale, &format!("tracker.import_permission.{side}_html"), &named) };
    // #710 7a §2: the fix names the account it is for; a button's text is plain (`Kraken 1`, not its <sup>).
    let target = crate::web::settings::keys::target_query(c, (account > 0).then_some(account))?;
    let plain = if account > 0 { crate::identity::label(c, account)?.plain() } else { String::new() };
    let button = if account > 0 { [("exchange", Arg::Text(&plain))] } else { named };
    let link = |key_type: &str, label: &str| format!("    <a class=\"rbutton rbutton--small\" data-turbo-frame=\"modal\" href=\"{}\">{}</a>\n",
        escape(&ctx.path(&format!("/tracker/add_api_key/new?exchange_id={exchange_id}&key_type={key_type}{target}"))), i18n::t(ctx.locale, label, &button));
    let links = if trading { link("trading", "tracker.replace_trading_key") + &link("read_only", "tracker.add_tracker_key") } else { link("read_only", "tracker.replace_tracker_key") };
    Ok(format!("{line}\n        <span class=\"key-fix\">\n{links}</span>"))
}

pub fn regions(c: &Connection, ctx: &Ctx, owner: i64, fx: &Prepared) -> Result<Built, WebError> {
    // One snapshot for every input: the balances `cold` approves, the cached ledger and the balances `warm` computes
    // from are the same rows, whatever a sync commits meanwhile.
    if c.is_autocommit() { let tx = c.unchecked_transaction()?; let out = regions(&tx, ctx, owner, fx)?; tx.commit()?; return Ok(out); }
    let scope = super::scope::read(c, ctx, owner)?.map_err(|_| invalid())?;
    let scope = &scope;
    let raw: Option<String> = c.query_row("SELECT tracker_settings FROM users WHERE id=?1", [owner], |r| r.get(0))?;
    let settings: serde_json::Value = match raw.as_deref() { Some(text) => serde_json::from_str(text).map_err(|_| invalid())?, None => serde_json::Value::Null };
    let show_cash = crate::web::bots::show_cash(raw.as_deref());
    // An account whose history is not complete: every scope states what the balances say and withholds what the history
    // decides (a transfer carries a lot's cost between accounts, so no scope's history figure is safe): no publication is
    // read, no chart drawn, no gap stated. The publication is the page's again once every account is complete.
    let mut incomplete = crate::sync::cache::incomplete(c, owner).map_err(|_| invalid())?;
    let history = incomplete.is_empty();
    let p = match portfolio(c, ctx, owner, scope, show_cash, history)? { Ok(p) => p, Err(message) => return Ok(Built::Refused(message)) };
    // With nothing ever published, and every incomplete import only under way, the tiles and positions wait for the first
    // walk as they always have (a key's first import just queued); otherwise they say what is paused and why.
    let never = !crate::app_config::exists(c, &crate::tracker::cache::key(owner)).map_err(|_| invalid())?;
    if never && incomplete.iter().all(|i| i.why == crate::sync::cache::Why::Running) { incomplete.clear(); }
    let paused = !incomplete.is_empty();
    // No rate for the display currency: the page is drawn in the figures' own dollars, every region alike.
    let den = fx.shown(c, owner, ctx.app.now().timestamp())?;
    // A warm holding valued without a market price withholds what the balances' value decides, as an unpriced balance does.
    let warm_unpriced = p.warm.as_ref().is_some_and(|w| !w.figures.all_priced());
    let withheld = p.cold.reason.or(if warm_unpriced { Some(page::UNPRICED) } else { None });
    // An account whose first balance sync has not completed keeps its money withheld, a warm ledger or not: the card
    // says it was never synced, and no tile states a value the balances cannot vouch for.
    let mut sync = super::holdings::synced_label(ctx, p.cold.synced, p.cold.stale);
    let shown = &den;
    // The history-gap line: read against the entry this page read; any doubt is no line and the page as it was.
    let gaps = if !history { vec![] } else { crate::tracker::gaps::read(c, owner, scope, p.published.as_ref(), None).unwrap_or_else(|e| {
        crate::engine::log(&format!("[tracker] history gap for user {owner} not read: {}", crate::tracker::jobs::message(e))); vec![]
    }) };
    let incomplete_lines = incomplete_notice(c, ctx, &incomplete)?;
    // While the ledger is updating, the tiles and positions this view last showed warm, marked (plan beta.15 item 2). Not
    // while the balances withhold the money (unpriced, stale, unsynced): the page states that, as before.
    let view = shown::View::of(c, ctx, owner, scope, show_cash, &den)?;
    let reshown = if p.warm.is_none() && p.updating && withheld.is_none() { shown::get(&view, ctx.app.now()) } else { None };
    if reshown.is_some() { sync.push_str(&super::holdings::updating_label(ctx)); }
    let (filters, bar_end) = filters(c, ctx, owner, scope, show_cash, sync)?;
    let holdings_pane = holdings(c, ctx, &p, &den, withheld)?;
    // Holdings arrived since the sync with no price: no balance row names their venue yet.
    let balance_symbols: std::collections::HashSet<&str> = p.cold.holdings.iter().map(|h| h.symbol.as_str()).collect();
    let arrived: Vec<String> = p.warm.iter().flat_map(|w| w.figures.holdings.iter()).filter(|h| !h.priced && !balance_symbols.contains(h.symbol.as_str()) && !p.cold.unpriced.contains(&h.symbol)).map(|h| h.symbol.clone()).collect();
    let (duplicate, replaced) = duplicate_notice(c, ctx, owner, scope)?;
    if replaced {
        // A duplicate's own scope: its figures would only repeat its survivor's.
        return Ok(Built::Regions(Regions { pending: pending_report(c, ctx, owner, &settings)?, notice: duplicate, filters, bar_end, tiles: String::new(),
                                           holdings: String::new(), chart: String::new(), record: String::new(), warnings: crate::web::settings::keys::warnings_beside(c, ctx, owner, &[])? }));
    }
    let (tiles, positions) = match reshown { Some(s) => (s.tiles, Some(s.positions)), None => (tiles(ctx, &p, &den, withheld, paused)?, None) };
    let (record, positions) = super::record::record(c, ctx, owner, scope, p.warm.as_ref().zip(p.ledger.as_deref()), shown, &gaps, &holdings_pane, paused, positions)?;
    // Re-shown no longer than the publication it was drawn from would have been read.
    let expires = p.published.as_ref().and_then(|f| f.to_json()["expires"].as_str()?.parse().ok());
    if let (true, Some(expires)) = (p.warm.is_some(), expires) { shown::put(view, tiles.clone(), positions, expires); }
    Ok(Built::Regions(Regions {
        pending: pending_report(c, ctx, owner, &settings)?,
        notice: duplicate + &incomplete_lines + &super::prices_notice::banner(c, ctx, owner, scope, &arrived)?,
        filters, bar_end, tiles,
        holdings: holdings_pane.clone(),
        chart: if !history { String::new() } else { super::record::chart(c, ctx, owner, scope, show_cash, shown)? },
        record,
        warnings: crate::web::settings::keys::warnings_beside(c, ctx, owner, &permission_keys(&incomplete))?,
    }))
}

/// What the page last showed warm, per view (plan beta.15 item 2): the tiles region and the record's Positions pane,
/// re-shown verbatim while the ledger is updating. In memory: a restart empties it (the page waits, as before).
mod shown {
    use super::{Connection, Ctx, Denomination, Scope, WebError};
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::Instant;
    use chrono::{DateTime, Utc};

    /// The install a connection opens (one process may serve several, as tests do), as the path names the file.
    pub(super) fn install(c: &Connection) -> String {
        let path = c.path().unwrap_or_default();
        std::fs::canonicalize(path).map_or_else(|_| path.to_string(), |p| p.to_string_lossy().into_owned())
    }

    /// A few views per owner (locales, scopes, currencies): the oldest goes past this.
    const PER_OWNER: usize = 8;
    /// One rendering of the page: every input the tiles and the positions pane are drawn from but the walk and the
    /// balances. `db`: the install (one process may serve several, as tests do).
    #[derive(Clone, PartialEq, Eq, Hash)]
    pub(super) struct View { db: String, owner: i64, scope: String, show_cash: bool, hidden: bool, locale: String, zone: String, requested: String, currency: String, producers: String }
    pub(super) struct Shown { pub tiles: String, pub positions: String }
    struct Entry { shown: Shown, at: Instant, expires: DateTime<Utc> }
    static SHOWN: Mutex<Option<HashMap<View, Entry>>> = Mutex::new(None);

    impl View {
        /// With the producer stamps of the keys that make the walk: another key's figures are never re-shown.
        pub(super) fn of(c: &Connection, ctx: &Ctx, owner: i64, scope: &Scope, show_cash: bool, den: &Denomination) -> Result<View, WebError> {
            let user = ctx.user().ok_or_else(super::invalid)?;
            let producers = crate::sync::cache::capture_read(c, owner, &Scope::All).map_err(|_| super::invalid())?.producer_stamps().to_string();
            Ok(View { db: install(c), owner, scope: format!("{scope:?}"), show_cash, hidden: user.hide_balances, locale: format!("{:?}", ctx.locale),
                      zone: user.time_zone.clone(),
                      // The currency asked for and the one drawn: two currencies falling back to dollars never share an entry.
                      requested: crate::figures::totals::normalized_currency(&user.display_currency), currency: den.currency.clone(), producers })
        }
    }
    fn with<T>(f: impl FnOnce(&mut HashMap<View, Entry>) -> T) -> T {
        let mut map = SHOWN.lock().unwrap_or_else(|e| e.into_inner());
        f(map.get_or_insert_with(HashMap::new))
    }
    pub(super) fn get(view: &View, now: DateTime<Utc>) -> Option<Shown> {
        with(|m| m.get(view).filter(|e| now < e.expires).map(|e| Shown { tiles: e.shown.tiles.clone(), positions: e.shown.positions.clone() }))
    }
    pub(super) fn put(view: View, tiles: String, positions: String, expires: DateTime<Utc>) {
        with(|m| {
            let (db, owner) = (view.db.clone(), view.owner);
            m.insert(view, Entry { shown: Shown { tiles, positions }, at: Instant::now(), expires });
            let mut own: Vec<(View, Instant)> = m.iter().filter(|(v, _)| v.db == db && v.owner == owner).map(|(v, e)| (v.clone(), e.at)).collect();
            own.sort_by_key(|(_, at)| *at);
            for (v, _) in own.iter().take(own.len().saturating_sub(PER_OWNER)) { m.remove(v); }
        })
    }
    pub(super) fn forget(c: &Connection, owner: i64) { let db = install(c); with(|m| m.retain(|v, _| v.owner != owner || v.db != db)); }
}

/// The history is replaced (a Merge, a Binance CSV rewrite): what the page showed of the owner on this install is never
/// re-shown.
pub fn forget(c: &Connection, owner: i64) { shown::forget(c, owner) }

#[derive(Template)]
#[template(path = "tracker/populated.html")]
struct Page<'a> { v: &'a Ctx, preferences: String, tax_report: String, sync: String, body: String }

/// TrackerController#index for a populated account: every region, as 2.x's index places them.
pub fn page(c: &Connection, ctx: &Ctx, owner: i64, fx: &Prepared) -> Result<axum::response::Response, WebError> {
    use axum::response::IntoResponse;
    let Some(user) = ctx.user() else { return Ok(crate::web::auth::unauthenticated(ctx)) };
    let r = match regions(c, ctx, owner, fx)? {
        Built::Regions(r) => r,
        Built::Refused(message) => return Ok((axum::http::StatusCode::UNPROCESSABLE_ENTITY, [(axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8")], message).into_response()),
    };
    let tiles = if r.tiles.is_empty() { "\n    ".to_string() } else { format!("  {}", r.tiles) };
    // The scope frame (3.0, Rust only): what the venue switch scopes, under the bar that holds the switch. A load of
    // the frame alone also sends the bar's far end, which states the scope from outside it.
    // The sync warning sits outside the frame (and is permanent): it is sent for this scope's banner too.
    let stream = if ctx.turbo_frame.as_deref() == Some(SCOPE_FRAME) {
        crate::web::turbo::stream("replace", "tracker_bar_end", &r.bar_end) + &crate::web::turbo::stream("update", "sync-warnings", &r.warnings)
    } else { String::new() };
    let body = format!("{}  <div class=\"tracker\">\n    {}\n    <turbo-frame id=\"{SCOPE_FRAME}\" class=\"scope-frame\" target=\"_top\" data-turbo-action=\"advance\">\n    {}{}\n    {tiles}    {}{stream}</turbo-frame>\n  </div>\n", r.pending, r.filters, r.notice, r.chart, r.record);
    let body = Page { v: ctx, preferences: format!("user_{owner}:preferences"), tax_report: format!("user_{owner}:tax_report"), sync: format!("user_{owner}:sync"), body }.render()?;
    let page = super::layout::Page { status: axum::http::StatusCode::OK, body, flash_now: vec![] };
    if ctx.turbo_frame.is_some() { return super::layout::frame(&ctx.csrf_token(), &page); }
    let shell = crate::web::shell::Shell::load(c, &ctx.app, user)?;
    let extra = format!("  <div id=\"sync-warnings\" data-turbo-permanent>\n    {}\n  </div>\n", r.warnings);
    crate::web::shell::application_with_flash_extra(ctx, &ctx.csrf_token(), user, &shell, page, &extra)
}

#[cfg(test)]
mod tests {
    /// The holdings filter's classes (3.0): crypto, the stock-like, and cash with the stablecoins; nothing else.
    #[test]
    fn each_type_files_under_one_class() {
        for (kind, class) in [("Crypto", "crypto"), ("Stock", "stocks"), ("ETF", "stocks"), ("Fund", "stocks"), ("Cash", "cash"), ("Stable", "cash"), ("", "")] {
            assert_eq!(super::class_of(kind), class, "{kind}");
        }
    }

    /// number_with_precision: a percentage that rounds to zero is written without its minus (2.x's 0.0%).
    #[test]
    fn a_percentage_rounding_to_zero_has_no_minus() {
        let p = |v: &str| super::percent_text(&crate::figures::dec::Dec::parse(v).unwrap()).unwrap();
        assert_eq!(p("-0.03"), "0.0%");
        assert_eq!(p("-0.3"), "-0.3%");
        assert_eq!(p("0.04"), "+0.0%");
    }
}
