//! The shares a broker lists itself (`registry::own_listings`: data-api has no listing for it), matched to our assets and
//! written as its pairs. Bots spend money on what is matched here, so a doubtful match is skipped and logged, never guessed.
//! Only a listing read to its last page counts (`Complete`), and a pair it leaves out stays: one account may not see it.
//!
//! A pair's code is what an order names. A pair a bot holds never gets another code: when the broker lists the share under
//! another one, or another share under this one, the pair becomes unavailable (nothing is bought on it) and stays so. The
//! owner picks the share again: out of every bot on that exchange, and in again after the next listing, which writes the
//! pair anew once no bot holds it.
use super::import::{self, Touched};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet};

type R<T> = Result<T, String>;

/// One share as the broker lists it, in data-api's words (its adapter translates): `exchange` the listing's prefix (NASDAQ,
/// NYSE), `kind` stock or etf. What the broker does not say is None.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Listed {
    /// What an order names: `tickers.ticker`.
    pub code: String,
    pub symbol: Option<String>,
    pub exchange: Option<String>,
    pub kind: Option<String>,
    pub isin: Option<String>,
    pub cusip: Option<String>,
    /// `trading_enabled`, decimals and minimums as `import::ticker_records_for` reads them; absent ones are the stock sync's.
    pub terms: Value,
}

/// A stock or ETF of ours with the evidence data-api gives: its ISINs (`assets.isin`, comma-joined when it names several)
/// and its active listing (`assets.country_exchange`, "NASDAQ:AAPL").
#[derive(Clone, Debug, Default)]
pub struct Ours { pub id: i64, pub external_id: String, pub symbol: String, pub isins: Vec<String>, pub listing: Option<String>, pub kind: Option<String> }

/// Why a listed share is not matched.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Skip { Unknown, Missing, Conflict, NotUs, Several }
impl Skip {
    fn reason(self) -> &'static str {
        match self {
            Self::Unknown => "no such share here",
            Self::Missing => "too little evidence",
            Self::Conflict => "conflicting evidence",
            Self::NotUs => "not a US listing",
            Self::Several => "several candidates",
        }
    }
}

/// The US exchanges data-api's listings name.
const US: [&str; 5] = ["NASDAQ", "NYSE", "ARCA", "BATS", "AMEX"];

fn said(v: &Option<String>) -> Option<String> { v.as_deref().map(|s| s.trim().to_uppercase()).filter(|s| !s.is_empty()) }
/// The CUSIP inside a US or Canadian ISIN.
fn cusip(isin: &str) -> Option<&str> { (isin.len() == 12 && (isin.starts_with("US") || isin.starts_with("CA"))).then(|| isin.get(2..11)).flatten() }

/// Whether `row` is `ours`: by ISIN or CUSIP where both sides have one, else by symbol, listing exchange and type, each
/// present on both sides. Anything both sides state and state differently is a conflict.
pub fn same(row: &Listed, ours: &Ours) -> Result<(), Skip> {
    let (exchange, kind, our_kind) = (said(&row.exchange), said(&row.kind), said(&ours.kind));
    if exchange.as_deref().is_some_and(|e| !US.contains(&e)) { return Err(Skip::NotUs); }
    let cusips: Vec<&str> = ours.isins.iter().filter_map(|i| cusip(i)).collect();
    let mut proven = false;
    for (theirs, known) in [(said(&row.isin), ours.isins.iter().map(String::as_str).collect()), (said(&row.cusip), cusips)] {
        let Some(theirs) = theirs else { continue };
        if known.is_empty() { continue; }
        if !known.contains(&theirs.as_str()) { return Err(Skip::Conflict); }
        proven = true;
    }
    if kind.is_some() && our_kind.is_some() && kind != our_kind { return Err(Skip::Conflict); }
    if ours.isins.len() > 1 { return Err(Skip::Missing); } // which of them is this share's is not known
    let (Some(exchange), true) = (&exchange, proven || (kind.is_some() && our_kind.is_some())) else { return Err(Skip::Missing) };
    if proven { return Ok(()); }
    match (said(&row.symbol), &ours.listing) {
        (Some(symbol), Some(listing)) if *listing == format!("{exchange}:{symbol}") => Ok(()),
        (Some(_), Some(_)) => Err(Skip::Conflict),
        _ => Err(Skip::Missing),
    }
}

/// Our assets by each thing a row can name them by: ISIN, CUSIP, listing.
fn evidence(ours: &[Ours]) -> HashMap<String, Vec<usize>> {
    let mut index: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, o) in ours.iter().enumerate() {
        for isin in &o.isins {
            index.entry(format!("isin {isin}")).or_default().push(i);
            if let Some(cusip) = cusip(isin) { index.entry(format!("cusip {cusip}")).or_default().push(i); }
        }
        if let Some(listing) = &o.listing { index.entry(format!("listing {listing}")).or_default().push(i); }
    }
    index
}
/// Every asset of ours `r` names by anything it states.
fn candidates(r: &Listed, index: &HashMap<String, Vec<usize>>) -> BTreeSet<usize> {
    let listing = said(&r.exchange).zip(said(&r.symbol)).map(|(e, s)| format!("listing {e}:{s}"));
    let keys = [said(&r.isin).map(|v| format!("isin {v}")), said(&r.cusip).map(|v| format!("cusip {v}")), listing];
    keys.iter().flatten().filter_map(|k| index.get(k)).flatten().copied().collect()
}

/// Each row's asset (its index in `ours`), or why it has none. Pure. Two of ours for a row, two rows for one of ours, or two
/// rows under one code: none of them is matched. A row without a code is nothing an order could name.
pub fn matches(rows: &[Listed], ours: &[Ours]) -> Vec<Result<usize, Skip>> {
    let index = evidence(ours);
    let mut codes: HashMap<&str, usize> = HashMap::new();
    for r in rows { *codes.entry(&r.code).or_default() += 1; }
    let mut out: Vec<Result<usize, Skip>> = rows.iter().map(|r| {
        if r.code.trim().is_empty() { return Err(Skip::Missing); }
        if codes[r.code.as_str()] > 1 { return Err(Skip::Several); }
        match candidates(r, &index).into_iter().collect::<Vec<_>>()[..] {
            [] => Err(Skip::Unknown),
            [i] => same(r, &ours[i]).map(|()| i),
            _ => Err(Skip::Several),
        }
    }).collect();
    let mut taken: HashMap<usize, usize> = HashMap::new();
    for i in out.iter().flatten() { *taken.entry(*i).or_default() += 1; }
    for hit in &mut out { if hit.is_ok_and(|i| taken[&i] > 1) { *hit = Err(Skip::Several); } }
    out
}

/// A broker's whole listing: only `read` makes one.
pub struct Complete(Vec<Listed>);
impl Complete {
    /// Reads page after page: `page` gets the cursor the page before named (None first) and returns its rows and the next
    /// cursor (None: the last page). One failed page, or a cursor that comes twice, and there is no listing.
    pub async fn read<F, P>(mut page: F) -> R<Self> where F: FnMut(Option<String>) -> P, P: std::future::Future<Output = R<(Vec<Listed>, Option<String>)>> {
        let (mut rows, mut cursor, mut seen) = (vec![], None, HashSet::new());
        loop {
            let (more, next) = page(cursor).await?;
            rows.extend(more);
            let Some(next) = next else { return Ok(Self(rows)) };
            if !seen.insert(next.clone()) { return Err(format!("the listing's page {next} came twice; nothing applied")); }
            cursor = Some(next);
        }
    }
}

struct Pair { id: i64, asset: i64, code: String, base: String, available: bool }

/// The assets a bot on the exchange buys: named in its settings, or ever a member of an index it follows (an index can bring
/// one back without its owner; a basket's row for a share taken out of it is history). A deleted bot holds none.
fn held(c: &Connection, exchange_id: i64) -> rusqlite::Result<HashSet<i64>> {
    let mut s = c.prepare("WITH mine AS (SELECT id, type, settings FROM bots WHERE exchange_id = ?1 AND status != ?2) \
        SELECT CAST(a.key AS INTEGER) FROM mine, json_each(mine.settings, '$.allocations') a \
        UNION SELECT json_extract(settings, '$.base_asset_id') FROM mine WHERE json_extract(settings, '$.base_asset_id') IS NOT NULL \
        UNION SELECT m.asset_id FROM bot_index_assets m JOIN mine ON mine.id = m.bot_id \
              WHERE mine.type = 'Bots::DcaIndex' OR json_array_length(mine.settings, '$.index_groups') > 0")?;
    let ids = s.query_map(params![exchange_id, crate::enums::BotStatus::Deleted as i64], |r| r.get(0))?.collect();
    ids
}

/// Writes `listing` as the exchange's pairs, in one transaction with the reads it rests on, so a bot saved meanwhile counts.
/// Returns how many pairs it wrote.
/// ponytail: one write unit for the whole listing (some 10,000 rows), split it if a start waits on it.
pub async fn publish(db: &super::Db, exchange_id: i64, listing: Complete, now: DateTime<Utc>) -> R<usize> {
    db.run(move |c, cipher| import::in_transaction(c, cipher, "broker listing", |c| apply(c, exchange_id, &listing.0, now))).await
}

fn apply(c: &Connection, exchange_id: i64, listing: &[Listed], now: DateTime<Utc>) -> R<(usize, Touched)> {
    let sql = |e: rusqlite::Error| e.to_string();
    let (class, name): (String, String) = c.query_row("SELECT type, coalesce(name, '') FROM exchanges WHERE id = ?1", [exchange_id], |r| Ok((r.get(0)?, r.get(1)?))).map_err(sql)?;
    if !crate::venue::registry::own_listings().contains(&class.as_str()) { return Err(format!("{name}: its pairs are data-api's")); }
    import::ensure_usd(c, false, now)?;
    let ours: Vec<Ours> = c.prepare("SELECT id, external_id, coalesce(symbol, ''), coalesce(isin, ''), country_exchange, instrument_type FROM assets WHERE category = 'Stock' ORDER BY id").map_err(sql)?
        .query_map([], |r| Ok(Ours { id: r.get(0)?, external_id: r.get(1)?, symbol: r.get(2)?, listing: r.get(4)?, kind: r.get(5)?,
            isins: r.get::<_, String>(3)?.split(',').filter(|s| !s.is_empty()).map(String::from).collect() })).map_err(sql)?.collect::<Result<_, _>>().map_err(sql)?;
    let pairs: Vec<Pair> = c.prepare("SELECT id, base_asset_id, ticker, base, available FROM tickers WHERE exchange_id = ?1 ORDER BY id").map_err(sql)?
        .query_map([exchange_id], |r| Ok(Pair { id: r.get(0)?, asset: r.get(1)?, code: r.get(2)?, base: r.get(3)?, available: r.get(4)? })).map_err(sql)?.collect::<Result<_, _>>().map_err(sql)?;
    let held = held(c, exchange_id).map_err(sql)?;
    let mut rows: Vec<Listed> = vec![];
    let mut by_code: HashMap<&str, Vec<&Listed>> = HashMap::new();
    for r in listing { // a row that two pages repeat is one row
        let same_code = by_code.entry(&r.code).or_default();
        if !same_code.contains(&r) { same_code.push(r); rows.push(r.clone()); }
    }

    // What stops first: a pair whose code now names another share, or two at once.
    let index_of_ours = evidence(&ours);
    let mut stop: HashMap<i64, &str> = HashMap::new();
    let asset_at: HashMap<i64, usize> = ours.iter().enumerate().map(|(i, o)| (o.id, i)).collect();
    for p in &pairs {
        let Some(&i) = asset_at.get(&p.asset) else { continue };
        for r in by_code.get(p.code.as_str()).into_iter().flatten() {
            if matches!(same(r, &ours[i]), Err(Skip::Conflict | Skip::NotUs)) || candidates(r, &index_of_ours).iter().any(|other| *other != i) { stop.insert(p.id, "its code names another share now"); }
        }
    }
    let (pair_of, code_of, base_of) = (index(&pairs, |p| p.asset), index(&pairs, |p| p.code.as_str()), index(&pairs, |p| p.base.as_str()));
    let (mut write, mut skipped): (Vec<Value>, std::collections::BTreeMap<&str, Vec<&str>>) = (vec![], Default::default());
    for (r, hit) in rows.iter().zip(matches(&rows, &ours)) {
        let a = match hit { Ok(i) => &ours[i], Err(why) => { skipped.entry(why.reason()).or_default().push(&r.code); continue } };
        if let Some(p) = pair_of.get(&a.id).filter(|_| held.contains(&a.id)) {
            if p.code != r.code { stop.insert(p.id, "the share is listed under another code now"); }
            if p.code != r.code || !p.available { continue; }
        }
        // A pair a bot holds keeps its names too: the new one waits.
        let mut others = code_of.get(r.code.as_str()).into_iter().chain(base_of.get(a.symbol.as_str())).filter(|p| p.asset != a.id && held.contains(&p.asset)).peekable();
        if others.peek().is_some() {
            for p in others.filter(|p| p.code == r.code) { stop.insert(p.id, "its code names another share now"); }
            skipped.entry("a bot holds a pair of that name").or_default().push(&r.code);
            continue;
        }
        let mut row = if r.terms.is_object() { r.terms.clone() } else { json!({}) };
        for (k, v) in [("base", &a.symbol), ("ticker", &r.code), ("base_external_id", &a.external_id)] { row[k] = json!(v); }
        row["quote"] = json!("USD");
        write.push(super::reference::stock_listing(row));
    }
    let mut touched = vec![];
    for p in pairs.iter().filter(|p| p.available) {
        let Some(why) = stop.get(&p.id) else { continue };
        c.execute("UPDATE tickers SET available = 0 WHERE id = ?1", [p.id]).map_err(sql)?;
        if held.contains(&p.asset) { crate::engine::log(&format!("[jobs] {name}: {} ({}) is not bought any more: {why}. Its owner has to pick the share again", p.base, p.code)); }
        touched.push(p.asset);
    }
    for (why, codes) in &skipped {
        crate::engine::log(&format!("[jobs] {name}: {} listed shares skipped, {why}: {}{}", codes.len(), codes[..codes.len().min(20)].join(", "), if codes.len() > 20 { ", ..." } else { "" }));
    }
    let plan = import::plan_tickers(c, exchange_id, &write, None)?;
    let written = import::write_tickers(c, exchange_id, plan, now)?;
    let n = written.len();
    touched.extend(written);
    Ok((n, Touched::Assets(touched)))
}

fn index<'a, K: std::hash::Hash + Eq>(pairs: &'a [Pair], key: impl Fn(&'a Pair) -> K) -> HashMap<K, &'a Pair> { pairs.iter().map(|p| (key(p), p)).collect() }
