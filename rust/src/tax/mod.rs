//! Tax reports (roadmap stage F): Tax::GenerateReportJob#crypto_csv and Tax::Report#to_csv over every venue the user
//! has, for the jurisdictions `jurisdictions::PORTED` names (US DE ES PT SK PL). Byte for byte 2.x's file where 2.x is
//! right; where it is not, a named divergence (the engine's own are listed in fifo.rs):
//! - D-TAX-UNCOVERED: a sale of more than the history holds is incomplete, counted in the incomplete banner, and listed
//!   (`tax_report.warnings.uncovered_sales`).
//! - D-TAX-UNLINKED-DISCLOSED: coin withdrawals not linked to a deposit keep their lots (as 2.x) and are listed.
//! - D-TAX-LOST: lost coins leave the lots with no disposal, and are listed (`tax_report.warnings.lost`).
//! - D-TAX-FEES-DISCLOSED: every coin fee of a row of its own is named in one NOTE block (`tax_report.warnings.coin_fees`),
//!   which replaces 2.x's block of the Alpaca fees whose calendar day is ambiguous.
//! - D-TAX-CFEE-PREVIOUS-DAY: an Alpaca CFEE dated D is the fee on the trades of the UTC day before (`fold_cfees`); 2.x
//!   read day D, and only where the New York day agreed. It is worth what those trades were traded at (`rows::Cfee`).
//! - D-TAX-CFEE-MATCHED-FILL: a CFEE that says when it was charged (raw `created_at`) is the fee of the one fill it was
//!   charged on (`rows::cfee_matches`), worth Alpaca's price of it; a buy that cannot take a fee whole leaves it a row.
//! - D-TAX-STABLE-CASH: where swaps are not taxable and the user treats stablecoins as fiat, a stablecoin row is cash
//!   and reaches no engine (2.x sold the stablecoins again, at a zero basis, after the coin that bought them was sold).
//! - D-TAX-COIN-QUOTE: a coin-for-coin trade booked as one row quoted in a coin is read as its two swap legs
//!   (`rows::split_coin_quoted_trades`, the tracker's own reading, D-TRACKER-COIN-QUOTE), so the quote coin moves too.
//! - D-TAX-STABLE-VALUE: a stablecoin bought or sold for fiat in a two-row group (Kraken) is valued at the fiat that
//!   changed hands, not the dollar peg (`quote_stablecoin_legs`); Portugal's immediate fiat exit follows.
//! - D-TAX-LOCAL-YEAR: income and the excess-ROC refusal by the taxpayer's year, as disposals (2.x: the UTC year).
//! - D-TAX-ORPHAN-SWAP: where swaps are not taxable, swap legs with nothing going the other way are listed.
//! - D-TAX-SK-SWAPS: Slovakia taxes a coin exchanged for a coin as a sale (`jurisdictions::REGISTRY`).
//! - D-TAX-DE-WALLET: Germany keeps lots per wallet (one per venue) from the first row, as the US does from 2025.
//! - D-TAX-US-WALLET: US tax years from 2025, lots per account; a placement at 1 January 2025 that was a choice is listed
//!   lot by lot (`tax_report.warnings.wallet_allocation`), as this report's reconstruction.
//! - Austria (the engine's own in fifo.rs): D-TAX-AT-WALLET, lots per wallet (one per venue) from the first row (VO § 2
//!   Abs. 1, § 6 Z 2); D-TAX-AT-STABLECOIN, a stablecoin is crypto (Rz 6178b), the flag is not read; D-TAX-AT-REWARDS,
//!   staking and airdrops leave the income section and are listed (`zero_cost_rewards`); D-TAX-AT-MONTHLY-VALUE, income
//!   paid more than three times a month valued at the 1st's close (VO § 4 Abs. 2); D-TAX-AT-INCOME-1-MARCH-2022, income
//!   before § 27b listed apart (`income_before_regime`); D-TAX-AT-SPECULATION, § 31 sales listed apart (`speculation`).
//! - Poland is no FIFO: its PIT-38 workpaper and its divergences are pl.rs's (D-TAX-PL-*), its NBP rates nbp.rs's.
//! - Bulgaria (bg.rs): D-TAX-BG-AVERAGE, D-TAX-BG-CURRENCY, D-TAX-BG-ANNUAL, D-TAX-BG-DEPOSIT-ZERO. The Czech Republic
//!   (cz.rs, its ČNB rates cnb.rs's): D-TAX-CZ-CNB, D-TAX-CZ-EMT, D-TAX-CZ-CAP, D-TAX-CZ-PRILOHA2, D-TAX-CZ-MINING
//!   (mining at cost 0, no income), D-TAX-CZ-SWAP-FEE (a swap's in-leg fee is an expense of the disposal). Both:
//!   D-TAX-SWAP-RECEIVED (`value_groups`): a swap's proceeds are the value received.
//! - Denmark (SL § 5 a, PSL § 3, DJV C.C.2.1.3.3.5): D-TAX-DK-PER-PART, a row per FIFO part (`fifo::Options::row_per_lot`);
//!   D-TAX-DK-NO-WASH-SALE, no loss denied and no `loss_denied` column; D-TAX-DK-RUBRIK, rubrik 20 and 58 in place of 2.x's
//!   per-asset lines; D-TAX-DK-SWAP-VALUE, one value for both sides of an exchange (`value_groups`); D-TAX-DK-DEPOSIT-ZERO,
//!   an unlinked deposit at cost 0; D-TAX-DK-STABLECOIN, USDT, USDC and USDP out of the rubrik totals, listed.
//! - Greece: D-TAX-GR-NO-TAX, no tax on an individual's crypto gains is in force up to 2026 (no tax line, a NOTE).
//! - Italy (it.rs; LIFO as 2.x, the engine's D-TAX-IT-FEES and D-TAX-IT-PRE2023-BASIS): D-TAX-IT-SWAPS, D-TAX-IT-DEPOSIT-ZERO,
//!   D-TAX-IT-THRESHOLD, D-TAX-IT-EMT-RATE, D-TAX-IT-RT, D-TAX-IT-INCOME.
//! - Ireland (ie.rs; the engine's s. 581 in fifo.rs): D-TAX-IE-4WEEK (`matching_rule`), D-TAX-IE-RING-FENCE (with the 28
//!   days after the year walked only to fill fences), D-TAX-IE-RATE, D-TAX-IE-PERIODS, D-TAX-IE-SUMMARY, D-TAX-IE-YEARS;
//!   D-TAX-SWAP-RECEIVED as BG and CZ.
//! - Sweden (se.rs; the engine's average, D-TAX-LOST-POOLED, D-TAX-COIN-FEE for acquisitions, D-TAX-SE-SWAP-FEE): D-TAX-SE-K4,
//!   D-TAX-SE-INCOME, D-TAX-SE-AIRDROP, D-TAX-SE-YEARS; D-TAX-SWAP-RECEIVED as BG and CZ.
//! - The United Kingdom (gb.rs; the engine's identification in fifo.rs, `Options::uk`): D-TAX-GB-TAX-YEAR (6 April to 5
//!   April, `in_year`), with the rows to 8 May walked so the year's disposals see their 30 days (r4 item 1; their price
//!   warnings kept); D-TAX-GB-UNSUPPORTED-ACTION (a stock event within a matched pair refuses the report);
//!   D-TAX-GB-DEPOSIT (an unlinked deposit joins the pool, matches nothing); D-TAX-GB-AIRDROP (no income line, listed,
//!   its cost assumed; a fork by its venue label listed too); D-TAX-GB-SA108; D-TAX-SWAP-RECEIVED as BG and CZ.
//! - France (fr.rs; the engine's `Options::pvct_from`): D-TAX-FR-FEE-RATIO, D-TAX-FR-PORTFOLIO-VALUE, D-TAX-FR-INCOMPLETE,
//!   D-TAX-FR-305, D-TAX-FR-RATE, D-TAX-FR-2086, D-TAX-FR-YEARS; here D-TAX-FR-2019 (swaps taxable before 2019 at the value
//!   given, l. 220 from the lots held then), D-TAX-FR-DEPOSIT-ZERO, D-TAX-FR-REWARDS (NOTE `fr_rewards`) and
//!   D-TAX-FR-NETWORK-FEE (NOTE `fr_fees_not_ceded`).
//!
//! The report is read (`prepare`, on a connection) apart from its enrichment (`Report::compute`, with no connection held):
//! the job fetches the prices the table lacks between the enrichment's steps, as the tracker's pass does.
pub mod api;
pub mod broker;
mod bg;
pub mod cnb;
mod cz;
pub mod fifo;
pub mod job;
pub mod jurisdictions;
mod it;
mod ie;
mod se;
mod gb;
mod fr;
mod nl;
mod ch;
pub mod estv;
mod wealth;
pub mod nbp;
pub mod pl;

use crate::figures::{at::At, budget, dec::Dec, FiguresError};
use crate::tracker::prices::{self, alias_coin, catalogue_coin, Fetcher, PriceService, Reference, Unfetched, Venue};
use crate::tracker::rows::{self, Kind, Label, Stored};
use crate::tracker::{fiat, stable, walk};
use crate::web::i18n::{text, Arg};
use chrono::{Datelike, NaiveDate, TimeZone, Utc};
use jurisdictions::Jurisdiction;
use rusqlite::{Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};

/// What the job leaves for the user: the report, or 2.x's refusal (`<path>.refused.json`).
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome { Csv(String), Refused { reason: String, symbols: Vec<String> } }

/// Tax::Report::INCOME_TYPES, by entry type.
const INCOME: [(Kind, &str); 5] = [(Kind::StakingReward, "staking_reward"), (Kind::LendingInterest, "lending_interest"),
                                   (Kind::Airdrop, "airdrop"), (Kind::Mining, "mining"), (Kind::OtherIncome, "other_income")];

/// Tax::GenerateReportJob#perform(user, country, year, stablecoin_as_fiat) for the crypto scope, in one budget, with a
/// provider that has no price (`Unfetched`): what the parity vectors record, where 2.x's market data answers every
/// range with a failure.
pub fn crypto_report(c: &Connection, user_id: i64, country: &str, year: i32, stablecoin_as_fiat: bool, today: NaiveDate) -> Result<Outcome, FiguresError> {
    budget::within(|| match prepare(c, user_id, country, year, stablecoin_as_fiat)? {
        Prepared::Done(outcome) => Ok(outcome),
        Prepared::Report(report) => report.compute(&mut Unfetched, today, &mut |_| {}),
    })
}

/// What the report reads from the database, read before any price is fetched, or the answer already known.
pub enum Prepared { Done(Outcome), Report(Box<Report>) }

/// Every input of one report.
pub struct Report {
    j: &'static Jurisdiction, year: i32, zone: String, stablecoin_as_fiat: bool, banners: Vec<String>, scoped: Vec<Stored>,
    deposits: HashMap<i64, Dec>, reference: Reference, fx: crate::tracker::fx::FxTable,
    /// Poland's NBP rates (D-TAX-PL-NBP); None elsewhere.
    nbp: Option<nbp::Nbp>,
    /// Poland: column d as the user declared it, by year up to the report's (D-TAX-PL-DECLARED-CARRY).
    carry: std::collections::BTreeMap<i32, Dec>,
    /// The Czech Republic's ČNB fixings (D-TAX-CZ-CNB); None elsewhere.
    cnb: Option<cnb::Cnb>,
    /// D-TAX-IE-RING-FENCE (r1 item 4): Ireland's rows of the 28 days after the year, which only fill the year's fences;
    /// GB's to 8 May, which only complete the year's matches.
    ahead: Vec<Stored>,
    /// D-TAX-GB-AIRDROP: the rows whose venue label names a fork.
    forks: HashSet<i64>,
    /// D-TAX-CH-ESTV: Switzerland's Kursliste values; None elsewhere.
    estv: Option<estv::Estv>,
}

/// The reads of `crypto_csv` up to the enrichment: the scope, the tokenized refusal, the banners.
pub fn prepare(c: &Connection, user_id: i64, country: &str, year: i32, stablecoin_as_fiat: bool) -> Result<Prepared, FiguresError> {
    let j = jurisdictions::find(country).filter(|_| jurisdictions::ported(country, i64::from(year)))
        .ok_or_else(|| FiguresError::NotComputed(format!("the tax report is not ported for the jurisdiction {country}")))?;
    // D-TAX-STABLECOIN-QUESTION: the flag is read only where the export form asks it (`stablecoin_ambiguous`), and no
    // served country asks it (D-TAX-AT-STABLECOIN, D-TAX-SK-SWAPS). 2.x's form sends a hidden box's value with every
    // request, and REST and MCP take it for any country; this one gate makes every surface compute what the web shows.
    let stablecoin_as_fiat = stablecoin_as_fiat && j.stablecoin_ambiguous;
    let all = rows::load_all(c, user_id)?;
    let deposits: HashMap<i64, Dec> = all.iter().map(|r| (r.id, r.amount.clone())).collect();
    // GenerateReportJob#crypto_transactions: every row of a crypto venue; of a stock venue, those of a crypto symbol.
    let stock: HashSet<i64> = {
        let mut s = c.prepare("SELECT id, type FROM exchanges")?;
        let kinds = s.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)))?.collect::<Result<Vec<_>, _>>()?;
        kinds.into_iter().filter(|(_, t)| t.as_deref().is_some_and(|t| prices::STOCK_TYPES.contains(&t))).map(|(id, _)| id).collect()
    };
    let scope = CryptoScope::new(c, user_id)?;
    let mut rows = vec![];
    for r in all {
        let label = Some(&r.base).filter(|l| !scope.fund(l));
        if crypto_row(stock.contains(&r.exchange_id), label, prices::recorded_class(r.base_asset.as_ref()), || scope.crypto(c, r.base.as_str()))? { rows.push(r); }
    }

    let zone: String = c.query_row("SELECT time_zone FROM users WHERE id = ?1", [user_id], |r| r.get(0))?;
    // D-TAX-CFEE-PREVIOUS-DAY: on the whole history, before the year is cut, so every slice carries the same fold. Poland
    // and the wealth reports keep every fee a row of its own, as they always have.
    if j.code != "PL" && j.method != "wealth_snapshot" {
        let it_from = (j.code == "IT").then(|| local_midnight(&zone, it::FIRST_YEAR)).flatten();
        fold_cfees(&mut rows, matches!(j.code, "SE" | "GB"), &|fee| it_from.is_none_or(|from| fee.at.0 < from.0))?;
    }
    // Tax::Report#rows_until: the end of the year in the user's zone, or in UTC where that is later.
    let utc_end = Utc.with_ymd_and_hms(year + 1, 1, 1, 0, 0, 0).single();
    let local_end = local_midnight(&zone, year + 1);
    let rows_until = utc_end.and_then(At::from_utc).zip(local_end).map(|(u, l)| if l.0 > u.0 { l } else { u })
        .ok_or_else(|| FiguresError::Data("a report year out of range".into()))?;
    // D-TAX-IE-RING-FENCE: in Ireland the year ends at the taxpayer's midnight (east of UTC too, before the UTC end); a row
    // from that instant is the next year's, read only to fill fences, and refuses nothing.
    let ie_end = local_end.filter(|_| j.code == "IE");
    // D-TAX-GB-TAX-YEAR: the United Kingdom's year ends at the taxpayer's midnight starting 6 April (s. 288(1ZA)).
    let gb = j.code == "GB";
    let year_end = if gb { local_start(&zone, (year + 1, 4, 6)) } else { ie_end };
    let tokenized = tokenized_symbols(c, rows.iter().filter(|r| r.at.0 < year_end.unwrap_or(rows_until).0))?;
    if !tokenized.is_empty() { return Ok(Prepared::Done(Outcome::Refused { reason: "tokenized_unsupported".into(), symbols: tokenized })); }
    let banners = sync_issues(c, user_id, j.locale)?;

    // D-TAX-COIN-QUOTE after ordering, so the two legs keep the row's place (a negated id must not anchor the group).
    let stable_cash = !j.swaps_taxable() && stablecoin_as_fiat;
    // D-TAX-IE-RING-FENCE: a loss of 31 December is restricted by a purchase up to 28 January (the window's last day).
    // GB (r4 item 1): the 30 days after 5 April and the two days an Alpaca fee's fills can reach past them, to 8 May.
    let ahead_until = if j.code == "IE" { local_start(&zone, (year + 1, 1, 29)) } else if gb { local_start(&zone, (year + 1, 5, 8)) } else { None };
    let in_year = |r: &Stored| match year_end { Some(end) => r.at.0 < end.0, None => r.at.0 <= rows_until.0 };
    // A rename's group is judged whole, before the year is cut (`drop_renames`).
    let mut sizes: HashMap<(i64, String), usize> = HashMap::new();
    for r in &rows { if let Some(g) = &r.group { *sizes.entry((r.account, g.clone())).or_default() += 1; } }
    let (year_rows, later): (Vec<Stored>, Vec<Stored>) = rows.into_iter().partition(in_year);
    let mut scoped = rows::ordered_legs(year_rows, stable_cash)?;
    quote_stablecoin_legs(&mut scoped)?;
    let mut ahead = rows::ordered_legs(later.into_iter().filter(|r| ahead_until.is_some_and(|u| r.at.0 < u.0)).collect(), stable_cash)?;
    quote_stablecoin_legs(&mut ahead)?;
    let mut symbols = prices::symbols(&scoped);
    symbols.extend(prices::symbols(&ahead));
    let mut reference = Reference::load(c, &Venue::alpaca(c)?, &symbols)?;
    reference.record_coins(c, user_id)?;
    reference.learn(c, &scoped)?;
    reference.learn(c, &ahead)?;
    drop_renames(&mut scoped, &reference, &sizes);
    drop_renames(&mut ahead, &reference, &sizes);
    let fx = crate::tracker::fx::FxTable::load(c)?;
    let nbp = if j.code == "PL" { Some(nbp::Nbp::load(c)?) } else { None };
    let carry = if j.code == "PL" { pl::declared(c, user_id, year)? } else { Default::default() };
    let cnb = if j.code == "CZ" { Some(cnb::Cnb::load(c)?) } else { None };
    let forks = if gb { fork_rows(c, user_id)? } else { HashSet::new() };
    let estv = if j.code == "CH" { Some(estv::Estv::load(c)?) } else { None };
    Ok(Prepared::Report(Box::new(Report { j, year, zone, stablecoin_as_fiat, banners, scoped, deposits, reference, fx, nbp, carry, cnb, ahead, forks, estv })))
}

/// D-TAX-SCOPE-STORED-ASSET (#1061): whether a row is in the crypto report. Every row of a crypto venue; of a stock venue,
/// the asset the row stored decides (a coin in, a security out), and a row that stored none is read by its symbol, as
/// 2.x did. By symbol alone a coin whose symbol a security shares was never crypto, and its rows were missing.
fn crypto_row(stock_venue: bool, label: Option<&Label>, class: Option<bool>, by_symbol: impl FnOnce() -> Result<bool, FiguresError>) -> Result<bool, FiguresError> {
    if !stock_venue { return Ok(true); }
    if let Some(crypto) = label.and_then(label_scope) { return Ok(crypto); }
    match class { Some(security) => Ok(!security), None => by_symbol() }
}

/// Plan r10 §1.6 `row_scope` (both reports read it): on a broker venue, a traded coin is the crypto report's; a security,
/// or an instrument no evidence identifies (the broker report keeps it unclassified, so its summary stays withheld), the
/// broker report's. None for cash and a spelled label: the stored asset, else the symbol, decides as before.
pub(crate) fn label_scope(label: &Label) -> Option<bool> {
    use crate::tracker::spellings::Class;
    match label.class() { Class::Coin => Some(true), Class::Security => Some(false), Class::Unknown if label.keyed() => Some(false), _ => None }
}

/// D-TAX-GB-AIRDROP (r3 item 3): the user's rows whose venue label names a fork: the row's own description (Binance's
/// distributions), or for a KuCoin export the type of the rows it was derived from (`Airdrop/Fork`).
fn fork_rows(c: &Connection, user_id: i64) -> Result<HashSet<i64>, FiguresError> {
    let mut s = c.prepare("SELECT id FROM account_transactions WHERE user_id = ?1 AND lower(coalesce(description, '')) LIKE '%fork%'")?;
    let mut ids: HashSet<i64> = s.query_map([user_id], |r| r.get(0))?.collect::<Result<_, _>>()?;
    // #710: a row's source rows are its account's.
    let imports: bool = c.query_row("SELECT count(*) > 0 FROM pragma_table_info('import_rows') WHERE name = 'account_id'", [], |r| r.get(0))?;
    if imports {
        let mut s = c.prepare(&format!("SELECT DISTINCT t.id FROM account_transactions t, json_each(t.raw_data, '$.source_rows') j \
                               JOIN import_rows i ON i.account_id = {} AND i.row_id = j.value \
                               WHERE t.user_id = ?1 AND json_valid(t.raw_data) AND lower(i.row_type) LIKE '%fork%'", crate::venue_ids::row_account("t")))?;
        ids.extend(s.query_map([user_id], |r| r.get::<_, i64>(0))?.collect::<Result<Vec<_>, _>>()?);
    }
    Ok(ids)
}

/// Midnight starting 1 January of `year` in the user's zone (`ActiveSupport::TimeZone#local`).
fn local_midnight(zone: &str, year: i32) -> Option<At> { local_start(zone, (year, 1, 1)) }

/// Midnight starting a day in the user's zone.
fn local_start(zone: &str, (y, m, d): (i32, u32, u32)) -> Option<At> {
    crate::web::timezone::strict(zone).unwrap_or(chrono_tz::Tz::UTC).with_ymd_and_hms(y, m, d, 0, 0, 0).earliest()
        .and_then(|t| At::from_utc(t.with_timezone(&Utc)))
}

/// § 124b Z 384 lit. a: § 27b EStG applies from 1 March 2022.
const AT_REGIME_FROM: (i32, u32, u32) = (2022, 3, 1);
/// KryptowährungsVO § 7, Rz 6178aa: the moving average from 1 January 2023; Rz 6178p: VO § 4 Abs. 2 from then too.
const AT_AVERAGE_FROM: (i32, u32, u32) = (2023, 1, 1);

/// What a report states beside the disposals: Austria's § 27b income and the rest listed apart; Bulgaria's and the Czech
/// Republic's summaries and notes.
#[derive(Default)]
struct AtNotes { speculation: Vec<(String, Dec)>, before_regime: Vec<(String, Dec)>, zero_cost: Vec<String>, monthly: Vec<String>, averaged: bool,
                 /// D-TAX-SWAP-FEE-EXHAUSTED (any country where swaps are not taxable): the swap-ins of the year and their basis.
                 exhausted: Vec<(String, Dec)>,
                 /// The summary block after the rows (D-TAX-BG-ANNUAL, D-TAX-CZ-PRILOHA2), as CSV lines.
                 summary: String,
                 /// D-TAX-CZ-PRILOHA2: per row, (tax_exempt, exempt_reason).
                 exempt: Vec<(bool, Option<String>)>,
                 /// § 38v: the exempt receipts above 5,000,000 CZK.
                 notice: Vec<(String, Dec)>,
                 /// D-TAX-CZ-MINING: mining receipts held at cost 0.
                 mined: Vec<String>,
                 /// D-TAX-BG-AVERAGE: a disposal took the average.
                 bg_average: bool,

                 /// D-TAX-DK-SWAP-VALUE: the exchanges valued at one value.
                 swap_values: Vec<String>,
                 /// D-TAX-DK-STABLECOIN: the stablecoins held in the year (from the engine's year-start units and the year's rows).
                 stablecoins: Vec<String>,
                 /// Italy's notes (it.rs).
                 it: it::Notes,
                 /// D-TAX-SE-INCOME: Sweden's mining and airdrops of the year, with their values.
                 se_income: Vec<(String, Dec)>,
                 /// Ireland's NOTE blocks (D-TAX-IE-RING-FENCE, `ie_provisional`), as CSV lines at the file's end.
                 tail: String,
                 /// D-TAX-GB-AIRDROP: the year's airdrops with their value, and those whose label names a fork.
                 gb_airdrops: Vec<(String, Dec)>, gb_forks: Vec<String>,
                 /// France: the year's cessions (aligned with the disposals), the rewards held at €0 (D-TAX-FR-REWARDS) and the
                 /// coins paid as fees (D-TAX-FR-NETWORK-FEE).
                 fr: Vec<fr::Cession>, fr_rewards: Vec<(String, Dec)>, fr_fees: Vec<String> }

/// `Report::txs`: the rows kept and what the engine walks.
type Walked = (Vec<Entry>, Vec<fifo::Tx>);

/// An enriched row and what the report reads beside it.
#[derive(Clone)]
struct Entry { id: i64, row: walk::Row, tx_id: Option<String> }

/// A ticker rename (Binance's LUNA to LUNC, 2022-05-28): a group of exactly two rows in the whole history (`sizes`, read
/// before the year is cut, so every year's report decides alike), an unquoted, fee-free swap-out and swap-in at one
/// instant of the same amount of one identified coin. Nothing changed hands, so no report reads them: the holding keeps
/// its cost and date (read as a swap, it was a disposal where swaps are taxable). Ungrouped legs carry no evidence that
/// they belong together (two unrelated trades can share an instant), and any other shape stays as it is.
fn drop_renames(rows: &mut Vec<Stored>, reference: &Reference, sizes: &HashMap<(i64, String), usize>) {
    let coin = |r: &Stored| {
        let id = prices::tax_identity_of(reference, &r.base, reference.venue(&r.venue), Some(r.at.utc().date_naive()));
        let unknown = r.base.is_fiat() || r.base.keyed() && r.base.class() == crate::tracker::spellings::Class::Unknown;
        let known = !(unknown || id.starts_with("unknown:") || id.starts_with("symbol:"));
        known.then_some(id)
    };
    let mut groups: HashMap<(i64, &str), Vec<usize>> = HashMap::new();
    for (i, r) in rows.iter().enumerate() { if let Some(g) = &r.group { groups.entry((r.account, g.as_str())).or_default().push(i); } }
    let mut gone = HashSet::new();
    for ((account, group), set) in &groups {
        let &[a, b] = set.as_slice() else { continue };
        if sizes.get(&(*account, group.to_string())) != Some(&2) { continue; }
        let (x, y) = (&rows[a], &rows[b]);
        let plain = |r: &Stored| r.quote.is_none() && r.fee_amount.as_ref().is_none_or(|f| f.is_zero());
        if matches!((x.kind, y.kind), (Kind::SwapOut, Kind::SwapIn) | (Kind::SwapIn, Kind::SwapOut)) && x.at == y.at && plain(x) && plain(y)
            && x.amount.is_positive() && x.amount == y.amount && coin(x).is_some_and(|c| coin(y).as_ref() == Some(&c)) {
            gone.extend([x.id, y.id]);
        }
    }
    rows.retain(|r| !gone.contains(&r.id));
}


impl Report {
    fn local(&self, at: At) -> NaiveDate { crate::web::timezone::local(at.utc(), &self.zone).date_naive() }

    /// Whether an instant is in the report's year: D-TAX-GB-TAX-YEAR, the tax year from 6 April on the taxpayer's calendar;
    /// elsewhere the local calendar year (D-TAX-LOCAL-YEAR).
    fn in_year(&self, at: At) -> bool {
        let day = self.local(at);
        if self.j.code == "GB" { gb::tax_year(day) == self.year } else { day.year() == self.year }
    }

    /// Midnight starting the local day `days` after `at`'s (s. 581's windows); `at` itself where out of range.
    fn local_day_start(&self, at: At, days: i64) -> At {
        let day = self.local(at) + chrono::Duration::days(days);
        local_start(&self.zone, (day.year(), day.month(), day.day())).unwrap_or(at)
    }

    /// Poland's NBP rates read again (the job loads them after `prepare`, from `nbp_needs`).
    pub fn reload_nbp(&mut self, c: &Connection) -> Result<(), FiguresError> {
        if self.nbp.is_some() { self.nbp = Some(nbp::Nbp::load(c)?); }
        Ok(())
    }

    /// D-TAX-CZ-CNB: the years whose ČNB file the Czech report reads, from the year of its first value less a week (early
    /// January reads December's fixing) to the report year; none elsewhere.
    pub fn cnb_needs(&self) -> Vec<i32> {
        if self.cnb.is_none() { return vec![]; }
        let Some(first) = self.scoped.iter().map(|r| self.local(r.at)).min() else { return vec![] };
        let from = first.checked_sub_days(chrono::Days::new(7)).unwrap_or(first).year();
        (from..=self.year).collect()
    }

    /// The ČNB rates read again (the job loads them after `prepare`, from `cnb_needs`).
    pub fn reload_cnb(&mut self, c: &Connection) -> Result<(), FiguresError> {
        if self.cnb.is_some() { self.cnb = Some(cnb::Cnb::load(c)?); }
        Ok(())
    }

    /// Tax::Report#to_csv from the enrichment on: prices the table lacks are fetched through `fetcher` (2.x's
    /// `prefetch` and single-day fetches), and `on_progress(percent)` is told as PriceService#enrich tells it.
    pub fn compute(&self, fetcher: &mut dyn Fetcher, today: NaiveDate, on_progress: &mut dyn FnMut(u32)) -> Result<Outcome, FiguresError> {
        if self.j.code == "PL" { return self.pl_compute(fetcher, today); }
        // NL and CH (wealth.rs): units at an instant, no enrichment of every row.
        if self.is_wealth() { return self.wealth_report(fetcher, today, on_progress); }
        let (j, year) = (self.j, self.year);
        let currency = j.currency(year);
        let mut ps = PriceService::new(&self.reference, &self.fx, today, fetcher);
        // D-TAX-BG-CURRENCY: BNB's peg over the ECB's rates; D-TAX-CZ-CNB: the ČNB fixing of the day.
        let peg = bg::Peg { fx: &self.fx };
        let none = cnb::Cnb::default();
        let daily = cnb::Daily { cnb: self.cnb.as_ref().unwrap_or(&none), zone: &self.zone };
        ps.statutory = match j.code { "BG" => Some(&peg), "CZ" => Some(&daily), _ => None };
        let mut enriched: Vec<Entry> = walk::enrich_with(&self.scoped, &self.deposits, &mut ps, true, currency, on_progress)?.into_iter().zip(&self.scoped)
            .map(|(row, s)| Entry { id: s.id, row, tx_id: s.tx_id.clone() }).collect();
        if !j.swaps_taxable() && !self.stablecoin_as_fiat { swap_coin_for_stablecoin_groups(&mut enriched, j.code == "IT"); }
        // D-TAX-SWAP-RECEIVED: a swap's proceeds are the value received (BG чл. 33 ал. 5; CZ § 3 odst. 2, GFŘ 2022; IE s. 547
        // and TDM 02-01-03 §4, the money's worth received).
        let received = matches!(j.code, "BG" | "CZ" | "IE" | "SE" | "GB");
        if received { value_groups(&mut enriched, |_, _| Some(true))?; }
        // D-TAX-FR-2019 (BOFiP -30-20 § 130): before 1 January 2019 a swap was taxable, and the coin received cost the value
        // of the coin given; the rows are in time order, so the rows before that instant are a prefix.
        let fr = j.code == "FR";
        let fr_from = if fr { local_midnight(&self.zone, fr::FIRST_YEAR) } else { None };
        if let Some(from) = fr_from {
            let cut = enriched.iter().position(|e| e.row.at.0 >= from.0).unwrap_or(enriched.len());
            value_groups(&mut enriched[..cut], |_, _| Some(false))?;
        }
        // D-TAX-IT-SWAPS: an exchange with an e-money token is a disposal at the value received.
        if j.code == "IT" {
            it::value_received(&mut enriched, &self.scoped, &mut ps, currency)?;
            value_groups(&mut enriched, it::emt_side)?;
            it::emt_groups_as_trades(&mut enriched);
        }
        let austria = (j.code == "AT").then(|| self.austria()).transpose()?;
        let mut notes = AtNotes::default();
        let se = j.code == "SE";
        // D-TAX-SE-AIRDROP: an airdrop's treatment has no guidance; its lot opens at its value, marked assumed.
        if se { for e in enriched.iter_mut().filter(|e| e.row.kind == Kind::Airdrop && !e.row.base.is_fiat()) { e.row.price_missing = true; } }
        if j.code == "CZ" {
            // D-TAX-CZ-MINING: mining is no income when received; the mined units cost 0 (GFŘ 2022 Ad A).
            for e in enriched.iter_mut().filter(|e| e.row.kind == Kind::Mining && !e.row.base.is_fiat()) {
                notes.mined.push(format!("{} {} {}", e.row.base, e.row.amount.to_s_f(), date(e.row.at)));
                (e.row.fiat_value, e.row.price_missing, e.row.value_missing) = (Dec::zero(), false, Some(false));
            }
        }
        // D-TAX-GB-AIRDROP (r2 item 5): an airdrop's purpose is not in the ledger: its lot opens at its value, assumed.
        let gb = j.code == "GB";
        if gb { assume_airdrops(&mut enriched); }
        let dk = j.code == "DK";
        // D-TAX-DK-SWAP-VALUE (SKM2024.218.SKTST): one value for both sides of an exchange.
        if dk { notes.swap_values = value_groups(&mut enriched, dk_value_side)?; }
        if let Some(a) = &austria { notes.monthly = self.value_monthly(&mut enriched, &mut ps, currency, a.average_from)?; }
        // D-TAX-SE-SWAP-FEE, D-TAX-GB-SWAP-FEE: a fiat fee row of a swap's group, its value in the report's currency (a
        // missing rate counts towards the banner).
        if matches!(j.code, "SE" | "GB") { value_fiat_fee_rows(&mut enriched, &mut ps, currency)?; }
        // Income of the UTC year, a fiat row converted at the day's rate (Tax::Report#income_value), valued before the
        // engine: its missing rate counts towards the banner.
        let mut income: Vec<(usize, &str, Dec)> = vec![];
        for (i, e) in enriched.iter().enumerate() {
            let Some((kind, name)) = INCOME.iter().find(|(k, _)| *k == e.row.kind) else { continue };
            // D-TAX-CZ-MINING.
            if j.code == "CZ" && *kind == Kind::Mining && !e.row.base.is_fiat() { continue; }
            if let Some(a) = austria.as_ref().filter(|_| matches!(kind, Kind::StakingReward | Kind::Airdrop) && !e.row.base.is_fiat()) {
                // D-TAX-AT-REWARDS: not income; held at zero, listed (the whole history, as the deposit block).
                if e.row.at.0 >= a.regime_from.0 { notes.zero_cost.push(format!("{} {} {}", e.row.base, e.row.amount.to_s_f(), date(e.row.at))); continue; }
            }
            // D-TAX-LOCAL-YEAR: income by the year the taxpayer was in, as disposals are (2.x: the UTC year).
            if !self.in_year(e.row.at) { continue; }
            let value = if e.row.base.is_fiat() { ps.convert_fiat(&e.row.amount, e.row.base.as_str(), currency, e.row.at)? } else { e.row.fiat_value.clone() };
            // D-TAX-GB-AIRDROP: not income here (income only if given for a service, CRYPTO21250): listed with its value.
            if gb && *kind == Kind::Airdrop && !e.row.base.is_fiat() {
                let label = format!("{} {} {}", e.row.base, e.row.amount.to_s_f(), date(e.row.at));
                if self.forks.contains(&e.id) { notes.gb_forks.push(label.clone()); }
                notes.gb_airdrops.push((label, value));
                continue;
            }
            // D-TAX-AT-INCOME-1-MARCH-2022: before § 27b, no part of the income taxed at 27.5%.
            if austria.as_ref().is_some_and(|a| e.row.at.0 < a.regime_from.0) {
                notes.before_regime.push((format!("{} {} {}", e.row.base, e.row.amount.to_s_f(), date(e.row.at)), value));
                continue;
            }
            // D-TAX-SE-INCOME, D-TAX-SE-AIRDROP: mining (1.6) and airdrops listed; an airdrop leaves the income section.
            if se && matches!(kind, Kind::Mining | Kind::Airdrop) {
                let label = text(j.locale, &format!("tax_report.income.types.{name}"), &[]);
                notes.se_income.push((format!("{label} {} {} {}", e.row.base, e.row.amount.to_s_f(), date(e.row.at)), value.clone()));
                if *kind == Kind::Airdrop { continue; }
            }
            income.push((i, name, value));
        }
        let mut warnings = { let mut seen = HashSet::new(); ps.warnings.iter().filter(|w| seen.insert(w.as_str())).cloned().collect::<Vec<_>>() };
        drop(ps);

        // D-TAX-IE-RING-FENCE (r2 item 4, r3 item 3): the 28 days after the year, enriched apart (their warnings dropped,
        // their uids past the year's), walked after the year's rows; their disposals and income never reach the file.
        // GB (r1 item 5, r3 item 1): the rows to 8 May likewise, their price warnings kept (their acquisitions' costs reach
        // the year's rows), and the fee attribution run over the year and them together.
        let next = enriched.iter().map(|e| e.row.uid + 1).max().unwrap_or(0);
        let mut ahead: Vec<Entry> = vec![];
        if !self.ahead.is_empty() {
            let mut ps = PriceService::new(&self.reference, &self.fx, today, fetcher);
            ahead = walk::enrich_with(&self.ahead, &self.deposits, &mut ps, true, currency, &mut |_| {})?.into_iter().zip(&self.ahead)
                .map(|(mut row, s)| { row.uid += next; Entry { id: s.id, row, tx_id: s.tx_id.clone() } }).collect();
            // D-TAX-GB-SWAP-FEE: the look-ahead's swaps carry their fiat fee rows too.
            value_fiat_fee_rows(&mut ahead, &mut ps, currency)?;
            if received { value_groups(&mut ahead, |_, _| Some(true))?; }
            if gb {
                assume_airdrops(&mut ahead);
                for w in &ps.warnings { if !warnings.contains(w) { warnings.push(w.clone()); } }
            }
        }
        let together: Vec<Entry>;
        let walked = if gb && !ahead.is_empty() { together = enriched.iter().chain(&ahead).cloned().collect(); &together } else { &enriched };
        let (taxable, mut txs) = self.txs(walked)?;
        let standing_fees: Vec<&walk::Row> = taxable.iter().filter(|e| e.row.kind == Kind::Fee && !e.row.base.is_fiat() && e.row.amount.is_positive() && e.row.uid < next)
            // GB: a fee row of a swap is that swap's fee (D-TAX-GB-SWAP-FEE), not one matched to no trade.
            .filter(|e| !(gb && e.row.group.is_some()))
            .map(|e| &e.row).collect();
        if !gb && !ahead.is_empty() { txs.extend(self.txs(&ahead)?.1); }
        // D-TAX-FR-REWARDS (a reading): staking, lending, mining and other income add nothing to l. 220 (no legal tender paid),
        // on the engine's copy; an airdrop keeps its value (a gratuitous acquisition, III-B al. 2). Listed with their values.
        if fr {
            let paid_nothing = |k: Kind| matches!(k, Kind::StakingReward | Kind::LendingInterest | Kind::Mining | Kind::OtherIncome);
            for t in txs.iter_mut().filter(|t| paid_nothing(t.row.kind) && !t.row.base.is_fiat()) {
                (t.row.fiat_value, t.row.price_missing, t.row.value_missing) = (Dec::zero(), false, Some(false));
            }
            for r in enriched.iter().map(|e| &e.row).filter(|r| paid_nothing(r.kind) && !r.base.is_fiat()) {
                let name = INCOME.iter().find(|(k, _)| *k == r.kind).map_or("other_income", |(_, n)| n);
                let label = text(j.locale, &format!("tax_report.income.types.{name}"), &[]);
                notes.fr_rewards.push((format!("{label} {} {} {}", r.base, r.amount.to_s_f(), date(r.at)), r.fiat_value.clone()));
            }
        }

        let holding = self.holding_rule();
        // D-TAX-DE-WALLET: Germany keeps the order of use per wallet from the first row (BMF 6 March 2025, Rz. 61).
        // D-TAX-AT-WALLET: Austria's average is per wallet (VO § 2 Abs. 1; an exchange account is one, § 6 Z 2).
        let per_venue_from = match j.code { "US" if year >= 2025 => local_midnight(&self.zone, 2025), "DE" | "AT" => Some(At(i64::MIN)), _ => None };
        // D-TAX-CZ-SWAP-FEE: a fee on a swap's in-leg is an expense of the disposal (§ 10 odst. 5), from the start of time.
        // D-TAX-SE-SWAP-FEE, D-TAX-GB-SWAP-FEE: a swap's fee to the coin given (SE: all of it; GB: half), from the start.
        let swap_cost_to_disposed_from = if matches!(j.code, "CZ" | "SE" | "GB") { Some(At(i64::MIN)) } else { per_venue_from.filter(|_| j.code == "US") };
        let pooled = matches!(j.code, "SE" | "GB");
        // D-TAX-US-WALLET: per venue, a withdrawal to another venue is walked within its instant as soon as its funds allow
        // (`transfers_first`, the tracker's own order), so a same-instant sale on the far venue takes the lots it brought.
        // The pooled years keep 2.x's order.
        if let Some(from) = per_venue_from {
            let order = walk::transfers_first(&txs.iter().map(|t| t.row.clone()).collect::<Vec<_>>(), from)?;
            let mut by_uid: HashMap<usize, fifo::Tx> = txs.drain(..).map(|t| (t.row.uid, t)).collect();
            txs.extend(order.iter().filter_map(|r| by_uid.remove(&r.uid)));
        }
        // Italy's regime (L. 197/2022) and Ireland's s. 581 windows, on the taxpayer's calendar.
        let (it, ie) = (j.code == "IT", j.code == "IE");
        let it_from = if it { local_midnight(&self.zone, it::FIRST_YEAR) } else { None };
        let ie_from = |at: At| self.local_day_start(at, -28);
        let ie_until = |at: At| self.local_day_start(at, 29);
        let uk_day = |at: At| self.local(at);
        let mut engine = fifo::Fifo::new(fifo::Options {
            swaps_taxable: j.swaps_taxable(), stablecoin_as_fiat: self.stablecoin_as_fiat,
            holding: holding.as_ref().map(|h| h as &dyn Fn(At, At) -> bool), swap_resets_holding_period: j.swap_resets_holding_period, per_venue_from,
            swap_cost_to_disposed_from, austria,
            // D-TAX-BG-AVERAGE, D-TAX-BG-DEPOSIT-ZERO; D-TAX-DK-PER-PART, D-TAX-DK-DEPOSIT-ZERO, Denmark's mining provenance
            // and year-start units.
            // D-TAX-SE-AVERAGE (genomsnittsmetoden), GB's s. 104 pool: one average per coin per person.
            // D-TAX-FR-DEPOSIT-ZERO (BOFiP -30-20 § 90): no proof of cost, cost nil.
            average_all: matches!(j.code, "BG" | "SE" | "GB"), row_per_lot: dk, deposit_cost_zero: j.code == "BG" || dk || it || fr, tag_mining: dk,
            // D-TAX-IT-DEPOSIT-ZERO (art. 68 c. 9-bis); the year-start units for Italy's stablecoin NOTE too.
            snapshot_at: if dk || it { local_midnight(&self.zone, year) } else { None },
            // D-TAX-IT-FEES, D-TAX-IT-PRE2023-BASIS; LIFO as 2.x.
            // D-TAX-FR-2019: swaps taxable before 1 January 2019 (their value given, above).
            lifo: it, fees_ignored_from: it_from, swaps_taxable_before: it_from.or(fr_from),
            ireland: ie.then_some(fifo::Ireland { from: &ie_from, until: &ie_until }),
            // D-TAX-LOST-POOLED, D-TAX-COIN-FEE (acquisitions), D-TAX-GB-SWAP-FEE, and the funding order of a swap's fees.
            lost_kept: pooled, own_fee_disposed: pooled, swap_fee_split: j.code == "GB", defer_group_fees: pooled,
            // D-TAX-GB-S104, D-TAX-GB-POOL, D-TAX-GB-SAME-DAY, D-TAX-GB-30DAY: the identification, on the taxpayer's calendar.
            uk: gb.then_some(fifo::Uk { day: &uk_day }),
            // France's PVCT from 1 January 2019 (D-TAX-FR-2019: l. 220 opens at the lots held then).
            pvct_from: fr_from,
        });
        engine.calculate(&txs)?;
        // Tax::Report#refuse_excess_return_of_capital: this year's only (D-TAX-LOCAL-YEAR: the taxpayer's year).
        let mut symbols: Vec<String> = engine.excess_roc_rows.iter().map(|&i| &txs[i].row).filter(|r| self.in_year(r.at)).map(|r| r.base.to_string()).collect();
        symbols.sort();
        symbols.dedup();
        if !symbols.is_empty() { return Ok(Outcome::Refused { reason: "excess_return_of_capital".into(), symbols }); }
        // D-TAX-GB-UNSUPPORTED-ACTION (r2 item 3): a split or a return of capital within a pair matched by a disposal of the
        // year: the match cannot be restated.
        let mut symbols: Vec<String> = engine.unsupported.iter().filter(|(_, day)| gb::tax_year(*day) == year).map(|&(i, _)| txs[i].row.base.to_string()).collect();
        symbols.sort();
        symbols.dedup();
        if !symbols.is_empty() { return Ok(Outcome::Refused { reason: "unsupported_corporate_action".into(), symbols }); }
        // France: every cession from 2019 in order (l. 221 and the contamination run across years), the year's kept.
        let mut cessions: HashMap<usize, fr::Cession> = HashMap::new();
        if fr {
            let mut ps = PriceService::new(&self.reference, &self.fx, today, fetcher);
            let mut inputs = vec![];
            for p in &engine.pvct.points {
                let Some(d) = engine.disposals.iter().find(|d| d.source == p.uid) else { continue };
                let (value, unpriced) = fr::value(&mut ps, currency, p, d)?;
                let own = txs.iter().find(|t| t.row.uid == p.uid).is_some_and(|t| t.row.value_missing.unwrap_or(t.row.price_missing) || t.row.fee_missing);
                inputs.push(fr::Input { source: p.uid, proceeds: d.proceeds.clone(), fee: d.fee.clone(), gross: p.gross.clone(), value,
                                        missing: p.uncertain || unpriced || own || d.uncovered.is_positive() });
            }
            cessions = fr::chain(inputs)?.into_iter().map(|c| (c.source, c)).collect();
            for w in ps.warnings { if !warnings.contains(&w) { warnings.push(w); } }
        }
        let mut results: Vec<fifo::Disposal> = engine.disposals.into_iter().filter(|d| self.in_year(d.at)).collect();
        if fr {
            notes.fr = results.iter().map(|d| cessions.remove(&d.source).ok_or_else(|| FiguresError::Data("a French cession without its point".into()))).collect::<Result<_, _>>()?;
            let rows: Vec<(&fifo::Disposal, &fr::Cession)> = results.iter().zip(&notes.fr).collect();
            notes.summary = fr::summary(j.locale, year, &rows, &|at| self.local(at))?;
            // D-TAX-FR-NETWORK-FEE (a reading): the year's coins paid as a fee, none computed as a cession.
            let own_rows: HashSet<usize> = standing_fees.iter().map(|r| r.uid).collect();
            for r in enriched.iter().map(|e| &e.row).filter(|r| self.in_year(r.at)) {
                let coin_fee = r.fee_currency.as_ref().map(Label::as_str).filter(|c| !c.trim().is_empty() && !fiat(c)).zip(r.fee_amount.as_ref().filter(|a| a.is_positive()));
                let listed = match r.kind {
                    Kind::Fee => own_rows.contains(&r.uid).then(|| (r.base.to_string(), r.amount.clone())),
                    Kind::Withdrawal if r.linked => r.transfer_fee.clone().filter(Dec::is_positive).map(|f| (r.base.to_string(), f)),
                    _ => coin_fee.map(|(c, a)| (c.to_string(), a.clone())),
                };
                if let Some((coin, units)) = listed { notes.fr_fees.push(format!("{coin} {} {}", units.to_s_f(), date(r.at))); }
                // A linked withdrawal's fee in another coin is paid beside its network fee (branch review).
                if r.kind == Kind::Withdrawal && r.linked {
                    if let Some((c, a)) = coin_fee.filter(|(c, _)| *c != r.base.as_str()) { notes.fr_fees.push(format!("{c} {} {}", a.to_s_f(), date(r.at))); }
                }
            }
        }
        // D-TAX-SE-K4: Sweden's rows too, so the K4 sums are the printed rows'.
        if matches!(j.code, "BG" | "CZ" | "SE") {
            // Each printed row reconciles in cents (proceeds − cost − fee = gain), and the summary adds the printed figures.
            for d in &mut results {
                (d.proceeds, d.cost_basis, d.fee) = (d.proceeds.round(2)?, d.cost_basis.round(2)?, d.fee.round(2)?);
                d.gain_loss = (&(&d.proceeds - &d.cost_basis)? - &d.fee)?;
            }
        }
        if j.code == "BG" {
            bg::annual(&mut notes.summary, j.locale, year, &results)?;
            notes.bg_average = !results.is_empty();
        }
        if it { (notes.summary, notes.it) = self.it_year(&mut results, &txs, &enriched, &income, engine.snapshot.as_ref())?; }
        if let Some(czech) = j.czech_exemptions {
            let y = cz::year(j.locale, year, &results, &|d| self.local(d.at), jurisdictions::ymd(czech.exemptions_from))?;
            (notes.summary, notes.exempt, notes.notice) = (y.summary, y.exempt, y.notice);
        }
        if let Some(a) = &austria {
            // D-TAX-AT-SPECULATION: before § 27b, a sale held a year or less was § 31 income.
            notes.speculation = results.iter().filter(|d| d.at.0 < a.regime_from.0 && d.long_held != Some(true))
                .map(|d| (format!("{} {} {}", d.asset, d.amount.to_s_f(), date(d.at)), d.gain_loss.clone())).collect();
            notes.averaged = results.iter().any(|d| d.averaged);
        }
        // D-TAX-ORPHAN-SWAP: where swaps are not taxable, a swap leg with nothing going the other way carries no basis.
        let unmatched: Vec<&walk::Row> = if j.swaps_taxable() { vec![] } else {
            txs.iter().map(|t| &t.row).filter(|r| r.orphan && matches!(r.kind, Kind::SwapIn | Kind::SwapOut) && !(self.stablecoin_as_fiat && r.base.is_stable())).collect()
        };
        // D-TAX-SWAP-FEE-EXHAUSTED: the swaps of the taxpayer's year whose fee took everything received.
        for (uid, basis) in &engine.exhausted {
            let Some(r) = txs.iter().map(|t| &t.row).find(|r| r.uid == *uid).filter(|r| self.in_year(r.at)) else { continue };
            notes.exhausted.push((format!("{} {} {}", r.base, r.amount.to_s_f(), date(r.at)), basis.clone()));
        }
        if dk {
            // D-TAX-DK-STABLECOIN: held at the year's start, or any row of it in the year.
            let mut held: Vec<String> = engine.snapshot.iter().flatten().filter(|(sym, units)| dk_stablecoin(sym, None) && units.is_positive()).map(|(sym, _)| sym.clone())
                .chain(enriched.iter().map(|e| &e.row).filter(|r| dk_stablecoin(r.base.as_str(), r.base.coin()) && self.local(r.at).year() == year).map(|r| r.base.to_string())).collect();
            held.sort();
            held.dedup();
            notes.stablecoins = held;
        }
        if se {
            let capital: Vec<Dec> = income.iter().filter(|(_, n, _)| matches!(*n, "staking_reward" | "lending_interest")).map(|(_, _, v)| v.clone()).collect();
            notes.summary = se::k4(j.locale, &results, &capital)?;
        }
        if gb {
            let y = gb::year(j.locale, year, &results, &|d| self.local(d.at), today)?;
            (notes.summary, notes.tail) = (y.summary, y.notes);
        }
        if j.code == "IE" {
            let y = ie::year(j.locale, j.annual_exemption.unwrap_or(0), &results, &|d| self.local(d.at), today)?;
            (notes.summary, notes.tail) = (y.summary, y.notes);
        }
        let allocation = if engine.allocation_chosen { engine.allocation.as_slice() } else { &[] };
        Ok(Outcome::Csv(self.csv(currency, &results, &enriched, &income, &warnings, &standing_fees, &unmatched, allocation, &notes)?))
    }

    /// Tax::Report#taxable_entries: no fiat row reaches the engine (D-TAX-STABLE-CASH: nor a stablecoin row where a
    /// stablecoin is cash; an Alpaca CFEE went to its fills in `prepare`, `fold_cfees`). Returns the rows kept and what the
    /// engine walks.
    fn txs(&self, enriched: &[Entry]) -> Result<Walked, FiguresError> {
        let stable_cash = !self.j.swaps_taxable() && self.stablecoin_as_fiat;
        // D-TAX-SE-SWAP-FEE, D-TAX-GB-SWAP-FEE: a fiat fee row of a group stays, as the swap's fee (it moves no coin).
        let swap_fee = |e: &Entry| matches!(self.j.code, "SE" | "GB") && e.row.kind == Kind::Fee && e.row.group.is_some();
        let taxable: Vec<Entry> = enriched.iter().filter(|e| swap_fee(e) || !(e.row.base.is_fiat() || stable_cash && e.row.base.is_stable())).cloned().collect();
        let identity = |label: &Label, r: &walk::Row| prices::tax_identity_of(&self.reference, label, self.reference.venue(&r.exchange), Some(r.at.utc().date_naive()));
        let mut entries: Vec<(i64, fifo::Tx)> = taxable.iter()
            .map(|e| (e.id, fifo::Tx { row: e.row.clone(), tx_id: e.tx_id.clone(), fiat_exit: e.row.quote.as_ref().is_some_and(Label::is_fiat),
                                            asset: identity(&e.row.base, &e.row),
                                            fee_asset: e.row.fee_currency.as_ref().filter(|f| !f.as_str().trim().is_empty()).map(|f| identity(f, &e.row)),
                                            to_asset: e.row.to_base.as_ref().map(|l| identity(l, &e.row)),
                                            cash_group: false })).collect();
        // Groups with a fiat leg, read before the fiat rows leave.
        let cash_groups: HashSet<(i64, String)> = enriched.iter().filter(|e| e.row.base.is_fiat() && !swap_fee(e))
            .filter_map(|e| e.row.group.clone().map(|g| (e.row.account, g))).collect();
        for (_, t) in &mut entries { t.cash_group = t.row.group.as_ref().is_some_and(|g| cash_groups.contains(&(t.row.account, g.clone()))); }
        Ok((taxable, entries.into_iter().map(|(_, t)| t).collect()))
    }

    fn austria(&self) -> Result<fifo::Austria, FiguresError> {
        let at = |day| local_start(&self.zone, day).ok_or_else(|| FiguresError::Data("an Austrian date out of range".into()));
        Ok(fifo::Austria { new_stock_from: at(self.j.old_stock_cutoff.unwrap_or((2021, 3, 1)))?, regime_from: at(AT_REGIME_FROM)?, average_from: at(AT_AVERAGE_FROM)? })
    }

    /// D-TAX-AT-MONTHLY-VALUE (VO § 4 Abs. 2, from 2023, Rz 6178p): income at receipt from one process paid more than three
    /// times in a calendar month (the user's zone) is valued, for the income and the cost, at the closing price of the
    /// 1st: the app's daily price dated the 2nd (the provider's 00:00 UTC point). The ledger has no process id: a process
    /// is read as (venue, coin, entry type), and each group so valued is listed.
    fn value_monthly(&self, enriched: &mut [Entry], ps: &mut PriceService, currency: &str, from: At) -> Result<Vec<String>, FiguresError> {
        let mut groups: std::collections::BTreeMap<(String, String, &str, i32, u32), Vec<usize>> = Default::default();
        for (i, e) in enriched.iter().enumerate() {
            let r = &e.row;
            let Some((_, name)) = INCOME.iter().find(|(k, _)| *k == r.kind && !matches!(k, Kind::StakingReward | Kind::Airdrop)) else { continue };
            if r.at.0 < from.0 || r.base.is_fiat() { continue; }
            let day = self.local(r.at);
            groups.entry((r.exchange.clone(), r.base.to_string(), name, day.year(), day.month())).or_default().push(i);
        }
        let mut listed = vec![];
        for ((venue, base, name, y, m), rows) in groups.into_iter().filter(|(_, rows)| rows.len() > 3) {
            let second = NaiveDate::from_ymd_opt(y, m, 2).and_then(|d| d.and_hms_opt(0, 0, 0)).and_then(|t| At::from_utc(t.and_utc()))
                .ok_or_else(|| FiguresError::Data("a month out of range".into()))?;
            let price = ps.price_at(&base, currency, second, Some(&self.scoped[rows[0]].venue))?;
            for &i in &rows {
                let r = &mut enriched[i].row;
                r.fiat_value = (&price * &r.amount)?;
                if price.is_zero() { (r.price_missing, r.value_missing) = (true, Some(true)); }
            }
            let label = text(self.j.locale, &format!("tax_report.income.types.{name}"), &[]);
            listed.push(format!("{venue} {base} {label} {y}-{m:02} {}", rows.len()));
        }
        Ok(listed)
    }

    /// Tax::Report#holding_rule: the period on the calendar in the user's zone; AT's old stock only before its cutoff;
    /// the Czech exemption only from the day it took force.
    fn holding_rule(&self) -> Option<impl Fn(At, At) -> bool + '_> {
        let (period, inclusive) = self.j.holding_period()?;
        let cutoff = self.j.old_stock_cutoff.map(jurisdictions::ymd);
        let in_force = self.j.czech_exemptions.map(|cz| jurisdictions::ymd(cz.exemptions_from));
        Some(move |acquired: At, disposed: At| {
            let (acquired, disposed) = (self.local(acquired), self.local(disposed));
            if cutoff.is_some_and(|c| acquired >= c) || in_force.is_some_and(|f| disposed < f) { return false; }
            jurisdictions::held_long(acquired, disposed, period, inclusive)
        })
    }

    fn t(&self, key: &str) -> Cell { Cell::Text(text(self.j.locale, key, &[])) }

    /// The file, in 2.x's order, with Rust's warning blocks where they belong.
    #[allow(clippy::too_many_arguments)]
    fn csv(&self, currency: &str, results: &[fifo::Disposal], enriched: &[Entry], income: &[(usize, &str, Dec)], warnings: &[String],
           standing_fees: &[&walk::Row], unmatched: &[&walk::Row], allocation: &[fifo::Placed], at: &AtNotes) -> Result<String, FiguresError> {
        let (j, l) = (self.j, self.j.locale);
        let mut out = String::new();
        // 2.x's weighted-average columns (SE): an average has no acquisition date or holding days.
        let average = j.method == "weighted_average";
        let pvct = j.method == "pvct";
        let mut keys = if pvct { vec!["date", "asset", "amount", "proceeds", "total_acquisition_cost", "portfolio_value", "gain_loss", "currency", "fee", "exchange",
                                      "tx_id", "data_incomplete"] }
            else if average { vec!["date", "asset", "amount", "proceeds", "cost_basis", "gain_loss", "currency", "fee", "exchange", "tx_id",
                                         "cost_basis_complete", "data_incomplete"] }
            else { vec!["date", "acquisition_date", "asset", "amount", "proceeds", "cost_basis", "gain_loss", "currency", "holding_days", "fee",
                        "exchange", "tx_id", "cost_basis_complete", "data_incomplete"] };
        if j.holding_exemption.is_some() { keys.push("tax_exempt"); }
        if j.old_stock_cutoff.is_some() { keys.push("old_stock"); }
        if j.short_long_term { keys.push("term"); }
        if matches!(j.method, "fifo_4week" | "share_pooling") { keys.push("matching_rule"); }
        if j.split_payment { keys.push("period"); }
        if j.tax_rate.is_some() { keys.push("tax_rate"); }
        if j.czech_exemptions.is_some() { keys.extend(["tax_exempt", "exempt_reason"]); }
        line(&mut out, &keys.iter().map(|k| self.t(&format!("tax_report.headers.{k}"))).collect::<Vec<_>>());
        for b in &self.banners { line(&mut out, &[s(b.clone())]); }
        let uncovered: Vec<&fifo::Disposal> = results.iter().filter(|d| d.uncovered.is_positive()).collect();
        // D-TAX-UNCOVERED: an uncovered sale is a value missing too.
        let missing = warnings.len() + uncovered.len();
        if missing > 0 {
            let banner = text(l, "tax_report.incomplete_banner", &[("missing", Arg::Text(&missing.to_string()))]);
            line(&mut out, &[s(format!("{}: {banner}", text(l, "tax_report.incomplete_banner_prefix", &[])))]);
        }
        if results.is_empty() { line(&mut out, &[self.t("tax_report.no_taxable_transactions")]); }
        for (i, d) in results.iter().enumerate() {
            let held = d.long_held == Some(true);
            // D-TAX-FR-2086: 2.x's PVCT columns with l. 213, l. 223, V, the gain and l. 214.
            if pvct {
                let c = &at.fr[i];
                line(&mut out, &[s(iso(d.at)), s(d.asset.clone()), n(&d.amount), cents(&c.proceeds)?, cents(&c.pta()?)?, cents(&c.value)?, cents(&c.gain)?, s(currency),
                                 cents(&c.fee)?, s(d.exchange.clone()), d.tx_id.clone().map_or(Cell::Nil, s), Cell::Raw(c.incomplete.to_string())]);
                continue;
            }
            if average {
                line(&mut out, &[s(iso(d.at)), s(d.asset.clone()), n(&d.amount), cents(&d.proceeds)?, cents(&d.cost_basis)?, cents(&d.gain_loss)?, s(currency),
                                 cents(&d.fee)?, s(d.exchange.clone()), d.tx_id.clone().map_or(Cell::Nil, s), Cell::Raw(d.complete.to_string()),
                                 Cell::Raw(d.incomplete.to_string())]);
                continue;
            }
            let mut row = vec![s(iso(d.at)), d.acquired.map_or(Cell::Nil, |a| s(iso(a))), s(d.asset.clone()), n(&d.amount), cents(&d.proceeds)?,
                               cents(&d.cost_basis)?, cents(&d.gain_loss)?, s(currency),
                               // 2.x's pool rows have no holding days.
                               if d.rule == Some("section104") { Cell::Nil } else { Cell::Raw(d.holding_days.to_string()) }, cents(&d.fee)?,
                               s(d.exchange.clone()), d.tx_id.clone().map_or(Cell::Nil, s), Cell::Raw(d.complete.to_string()), Cell::Raw(d.incomplete.to_string())];
            if j.holding_exemption.is_some() { row.push(Cell::Raw(held.to_string())); }
            if j.old_stock_cutoff.is_some() { row.push(Cell::Raw(held.to_string())); }
            if j.short_long_term { row.push(self.t(&format!("tax_report.values.term_{}", if held { "long" } else { "short" }))); }
            // D-TAX-IE-4WEEK: `4_week_rule` where a part was an acquisition of the 4 weeks before (2.x's values).
            if j.method == "fifo_4week" { row.push(s(if d.recent { "4_week_rule" } else { "fifo" })); }
            if j.method == "share_pooling" { row.push(s(d.rule.unwrap_or("section104"))); }
            // December's disposals are the later period (s. 959AQ), on the taxpayer's calendar.
            if j.split_payment { row.push(s(if self.local(d.at).month() == 12 { "later" } else { "initial" })); }
            if let Some(rate) = j.tax_rate { row.push(s(it::rate(rate, self.local(d.at), &d.asset, coin_of_id(&d.asset_id)))); }
            if j.czech_exemptions.is_some() {
                let (exempt, reason) = at.exempt.get(i).cloned().unwrap_or((false, None));
                row.extend([Cell::Raw(exempt.to_string()), reason.map_or(Cell::Nil, s)]);
            }
            line(&mut out, &row);
        }
        out.push_str(&at.summary);
        // D-TAX-GR-NO-TAX: Σ gains and Σ losses (2.x's two lines), no taxable income and no tax line.
        if j.code == "GR" && !results.is_empty() {
            let (mut gains, mut losses) = (Dec::zero(), Dec::zero());
            for d in results {
                if d.gain_loss.is_positive() { gains = (&gains + &d.gain_loss)?; } else if d.gain_loss.is_negative() { losses = (&losses - &d.gain_loss)?; }
            }
            line(&mut out, &[]);
            line(&mut out, &[self.t("tax_report.summary.total_gains"), cents(&gains)?]);
            line(&mut out, &[self.t("tax_report.summary.total_losses"), cents(&losses)?]);
        }
        if j.code == "DK" && (!results.is_empty() || !income.is_empty()) { self.dk_summary(&mut out, results, income)?; }
        if !income.is_empty() {
            line(&mut out, &[]);
            line(&mut out, &[self.t("tax_report.income.header")]);
            let label = |name: &str| text(l, &format!("tax_report.income.types.{name}"), &[]);
            for (i, name, value) in income {
                let r = &enriched[*i].row;
                line(&mut out, &[s(self.local(r.at).format("%Y-%m-%d").to_string()), s(label(name)), s(r.base.to_string()), n(&r.amount), cents(value)?, s(currency)]);
            }
            let mut kinds: Vec<&str> = vec![];
            for (_, name, _) in income { if !kinds.contains(name) { kinds.push(name); } }
            for name in kinds {
                let mut total = Dec::zero();
                for (_, _, v) in income.iter().filter(|(_, k, _)| *k == name) { total = (&total + v)?; }
                let label = text(l, "tax_report.income.total", &[("type", Arg::Text(&label(name)))]);
                line(&mut out, &[Cell::Nil, s(label), Cell::Nil, Cell::Nil, cents(&total)?, s(currency)]);
            }
        }
        if !warnings.is_empty() {
            line(&mut out, &[]);
            line(&mut out, &[s(format!("WARNING: {}:", text(l, "tax_report.warnings.missing_prices", &[])))]);
            for w in warnings { line(&mut out, &[s(w.clone())]); }
            line(&mut out, &[self.t("tax_report.warnings.upgrade_hint")]);
        }
        let listed = |r: &walk::Row, amount: &Dec| format!("{} {} {}", r.base, amount.to_s_f(), date(r.at));
        self.block(&mut out, "WARNING", "uncovered_sales", "uncovered_sales_hint",
                   uncovered.iter().map(|d| format!("{} {} {}", d.asset, d.uncovered.to_s_f(), date(d.at))))?;
        let deposits: Vec<String> = enriched.iter().map(|e| &e.row).filter(|r| r.kind == Kind::Deposit && !r.linked && !r.base.is_fiat())
            .map(|r| listed(r, &r.amount)).collect();
        // D-TAX-BG-DEPOSIT-ZERO, D-TAX-DK-DEPOSIT-ZERO: at cost 0, not at an assumed market value.
        let (heading, hint) = match j.code { "BG" => ("deposit_basis_zero", "deposit_basis_zero_hint_bg"),
            "DK" => ("deposit_basis_zero", "deposit_basis_zero_hint_dk"), "IT" => ("deposit_basis_zero", "deposit_basis_zero_hint_it"),
            "FR" => ("deposit_basis_zero", "deposit_basis_zero_hint_fr"),
            // D-TAX-GB-DEPOSIT: assets brought in, not acquisitions: not matched.
            "GB" => ("deposit_basis_assumed", "deposit_basis_assumed_hint_gb"), _ => ("deposit_basis_assumed", "deposit_basis_assumed_hint") };
        self.block(&mut out, "WARNING", heading, hint, deposits.into_iter())?;
        self.block(&mut out, "WARNING", "unlinked_withdrawals", "unlinked_withdrawals_hint",
                   enriched.iter().map(|e| &e.row).filter(|r| r.kind == Kind::Withdrawal && !r.linked && !r.base.is_fiat()).map(|r| listed(r, &r.amount)))?;
        // D-TAX-LOST-POOLED: no disposal; in Sweden no deduction, in the UK a negligible value claim is the user's.
        let (lost, lost_hint) = match j.code { "SE" => ("lost_se", "lost_hint_se"), "GB" => ("lost_gb", "lost_hint_gb"), _ => ("lost", "lost_hint") };
        self.block(&mut out, "WARNING", lost, lost_hint,
                   enriched.iter().map(|e| &e.row).filter(|r| r.kind == Kind::Lost && !r.base.is_fiat()).map(|r| listed(r, &r.amount)))?;
        // § 38v ZDP.
        self.valued(&mut out, "WARNING", "cz_notice_38v", &at.notice, None)?;
        let stated: Vec<&walk::Row> = enriched.iter().map(|e| &e.row).filter(|r| r.stated_value).collect();
        if !stated.is_empty() {
            line(&mut out, &[]);
            line(&mut out, &[s(format!("NOTE: {}:", text(l, "tax_report.warnings.stated_values", &[])))]);
            for r in stated { line(&mut out, &[s(listed(r, &r.amount)), cents(&r.fiat_value)?]); }
            line(&mut out, &[self.t("tax_report.warnings.stated_values_hint")]);
        }
        self.block(&mut out, "WARNING", "unmatched_swaps", "unmatched_swaps_hint", unmatched.iter().map(|r| listed(r, &r.amount)))?;
        self.valued(&mut out, "NOTE", "swap_fee_exhausted", &at.exhausted, Some(currency))?;
        let unsynced = text(l, "tax_report.warnings.wallet_allocation_unsynced", &[]);
        let placed: Vec<String> = allocation.iter().map(|p| Ok::<_, FiguresError>(format!("{} {} {} {} {}", p.venue.as_deref().unwrap_or(&unsynced), p.symbol,
                                                     p.amount.to_s_f(), p.cost.round(2)?.to_s_f(), date(p.acquired)))).collect::<Result<_, _>>()?;
        self.block(&mut out, "NOTE", "wallet_allocation", "wallet_allocation_hint", placed.into_iter())?;
        // D-TAX-AT-FEES: in Austria a fee row of its own is a disposal.
        let hint = if j.code == "IT" { "coin_fees_hint_it" } else if j.swaps_taxable() || j.code == "AT" { "coin_fees_hint_disposal" } else { "coin_fees_hint_no_proceeds" };
        // D-TAX-FR-NETWORK-FEE: France lists every coin paid as a fee in its own block.
        if pvct { self.block(&mut out, "NOTE", "fr_fees_not_ceded", "fr_fees_not_ceded_hint", at.fr_fees.iter().cloned())?; }
        else { self.block(&mut out, "NOTE", "coin_fees", hint, standing_fees.iter().map(|r| listed(r, &r.amount)))?; }
        self.valued(&mut out, "NOTE", "fr_rewards", &at.fr_rewards, Some(currency))?;
        self.valued(&mut out, "NOTE", "speculation", &at.speculation, None)?;
        self.valued(&mut out, "NOTE", "income_before_regime", &at.before_regime, None)?;
        self.block(&mut out, "NOTE", "cz_mining", "cz_mining_hint", at.mined.iter().cloned())?;
        self.block(&mut out, "NOTE", "zero_cost_rewards", "zero_cost_rewards_hint", at.zero_cost.iter().cloned())?;
        self.block(&mut out, "NOTE", "monthly_value", "monthly_value_hint", at.monthly.iter().cloned())?;
        self.valued(&mut out, "NOTE", "gb_airdrops", &at.gb_airdrops, Some(currency))?;
        self.block(&mut out, "NOTE", "gb_forks", "gb_forks_hint", at.gb_forks.iter().cloned())?;
        if at.averaged {
            line(&mut out, &[]);
            line(&mut out, &[s(format!("NOTE: {}:", text(l, "tax_report.warnings.average_cost", &[])))]);
            line(&mut out, &[self.t("tax_report.warnings.average_cost_hint")]);
        }
        if at.bg_average {
            line(&mut out, &[]);
            line(&mut out, &[s(format!("NOTE: {}:", text(l, "tax_report.warnings.average_cost_bg", &[])))]);
            line(&mut out, &[self.t("tax_report.warnings.average_cost_hint_bg")]);
        }
        if j.code == "DK" { self.dk_notes(&mut out, results, enriched, income, at)?; }
        if j.code == "IT" { self.it_notes(&mut out, &at.it, currency)?; }
        self.valued(&mut out, "NOTE", "se_income", &at.se_income, None)?;
        if j.code == "GR" && !results.is_empty() {
            line(&mut out, &[]);
            line(&mut out, &[s(format!("NOTE: {}:", text(l, "tax_report.warnings.gr_no_tax", &[])))]);
            line(&mut out, &[self.t("tax_report.warnings.gr_no_tax_hint")]);
        }
        out.push_str(&at.tail);
        Ok(out)
    }

    /// D-TAX-DK-RUBRIK: rubrik 20 = the gains, part by part, and the assets received (staking, lending, airdrops); rubrik 58
    /// = the losses, part by part. Contract stablecoins (D-TAX-DK-STABLECOIN) and sales of mined assets stay out.
    fn dk_summary(&self, out: &mut String, results: &[fifo::Disposal], income: &[(usize, &str, Dec)]) -> Result<(), FiguresError> {
        let (mut gains, mut losses, mut received) = (Dec::zero(), Dec::zero(), Dec::zero());
        for d in results.iter().filter(|d| !dk_contract(&d.asset, coin_of_id(&d.asset_id)) && !d.mined) {
            let v = d.gain_loss.round(2)?;
            if v.is_positive() { gains = (&gains + &v)?; } else { losses = (&losses - &v)?; }
        }
        for (_, _, v) in income.iter().filter(|(_, n, _)| DK_RECEIVED.contains(n)) { received = (&received + &v.round(2)?)?; }
        line(out, &[]);
        line(out, &[self.t("tax_report.dk.rubrik_20"), cents(&(&gains + &received)?)?]);
        line(out, &[s(format!("  {}", text(self.j.locale, "tax_report.dk.of_which_gains", &[]))), cents(&gains)?]);
        line(out, &[s(format!("  {}", text(self.j.locale, "tax_report.dk.of_which_income", &[]))), cents(&received)?]);
        line(out, &[self.t("tax_report.dk.rubrik_58"), cents(&losses)?]);
        line(out, &[self.t("tax_report.dk.hint")]);
        Ok(())
    }

    /// Denmark's NOTE blocks: D-TAX-DK-SWAP-VALUE, D-TAX-DK-STABLECOIN, and mining and other income (hobby, apart).
    fn dk_notes(&self, out: &mut String, results: &[fifo::Disposal], enriched: &[Entry], income: &[(usize, &str, Dec)], at: &AtNotes) -> Result<(), FiguresError> {
        let l = self.j.locale;
        self.block(out, "NOTE", "dk_swap_value", "dk_swap_value_hint", at.swap_values.iter().cloned())?;
        if !at.stablecoins.is_empty() {
            line(out, &[]);
            line(out, &[s(format!("NOTE: {}:", text(l, "tax_report.warnings.dk_stablecoins", &[])))]);
            let (contracts, others): (Vec<&String>, Vec<&String>) = at.stablecoins.iter().partition(|c| dk_contract(c, None));
            if !contracts.is_empty() {
                line(out, &[self.t("tax_report.warnings.dk_stablecoins_contracts")]);
                for c in contracts {
                    let mut result = Dec::zero();
                    for d in results.iter().filter(|d| d.asset == **c) { result = (&result + &d.gain_loss.round(2)?)?; }
                    line(out, &[s(c.clone()), cents(&result)?]);
                }
            }
            if !others.is_empty() {
                line(out, &[self.t("tax_report.warnings.dk_stablecoins_other")]);
                for c in others { line(out, &[s(c.clone())]); }
            }
            line(out, &[self.t("tax_report.warnings.dk_stablecoins_hint")]);
        }
        let mut apart: Vec<(String, Dec)> = vec![];
        for (i, name, value) in income.iter().filter(|(_, n, _)| !DK_RECEIVED.contains(n)) {
            let r = &enriched[*i].row;
            let label = text(l, &format!("tax_report.income.types.{name}"), &[]);
            apart.push((format!("{label} {} {} {}", r.base, r.amount.to_s_f(), date(r.at)), value.clone()));
        }
        let sold = text(l, "tax_report.headers.proceeds", &[]);
        for d in results.iter().filter(|d| d.mined) { apart.push((format!("{sold} {} {} {}", d.asset, d.amount.to_s_f(), date(d.at)), d.proceeds.clone())); }
        self.valued(out, "NOTE", "dk_mining_other", &apart, None)
    }

    /// A block whose lines carry an amount, as the stated-values one. `currency`: written after each amount
    /// (D-TAX-SWAP-FEE-EXHAUSTED, whose block may stand with no other figure).
    fn valued(&self, out: &mut String, label: &str, heading: &str, lines: &[(String, Dec)], currency: Option<&str>) -> Result<(), FiguresError> {
        if lines.is_empty() { return Ok(()); }
        line(out, &[]);
        line(out, &[s(format!("{label}: {}:", text(self.j.locale, &format!("tax_report.warnings.{heading}"), &[])))]);
        for (x, v) in lines {
            let mut cells = vec![s(x.clone()), cents(v)?];
            if let Some(c) = currency { cells.push(s(c.to_string())); }
            line(out, &cells);
        }
        line(out, &[self.t(&format!("tax_report.warnings.{heading}_hint"))]);
        Ok(())
    }

    /// A warning block as 2.x lays out the deposit-basis one: a blank line, "<LABEL>: <heading>:", the lines, the hint.
    fn block(&self, out: &mut String, label: &str, heading: &str, hint: &str, lines: impl Iterator<Item = String>) -> Result<(), FiguresError> {
        let lines: Vec<String> = lines.collect();
        if lines.is_empty() { return Ok(()); }
        line(out, &[]);
        line(out, &[s(format!("{label}: {}:", text(self.j.locale, &format!("tax_report.warnings.{heading}"), &[])))]);
        for x in lines { line(out, &[s(x)]); }
        line(out, &[self.t(&format!("tax_report.warnings.{hint}"))]);
        Ok(())
    }
}

/// D-TAX-GB-AIRDROP: every airdrop's lot opens at its value marked assumed (a disposal using it is incomplete).
fn assume_airdrops(rows: &mut [Entry]) {
    for e in rows.iter_mut().filter(|e| e.row.kind == Kind::Airdrop && !e.row.base.is_fiat()) { e.row.price_missing = true; }
}

/// D-TAX-COIN-QUOTE, grouped legs: where swaps are not taxable and a stablecoin is a coin, a group of coin legs only (no
/// fiat) booked as buy and sell, both ways present (Kraken's ledger, which the enrichment reads with a stablecoin as
/// cash), is the swap it is: its legs walk as swap legs. A coin for a stablecoin and a stablecoin for another are both
/// crypto for crypto. 2.x taxed the leg given as sold.
/// D-TAX-IT-SWAPS (`italy`): a group with an e-money token leg is left as booked (a sale and a purchase).
fn swap_coin_for_stablecoin_groups(rows: &mut [Entry], italy: bool) {
    let mut groups: HashMap<(i64, String), Vec<usize>> = HashMap::new();
    for (i, e) in rows.iter().enumerate() { if let Some(g) = &e.row.group { groups.entry((e.row.account, g.clone())).or_default().push(i); } }
    for legs in groups.values() {
        if legs.iter().any(|&i| rows[i].row.base.is_fiat() || !matches!(rows[i].row.kind, Kind::Buy | Kind::Sell)) { continue; }
        if !(legs.iter().any(|&i| rows[i].row.kind == Kind::Buy) && legs.iter().any(|&i| rows[i].row.kind == Kind::Sell)) { continue; }
        if italy && legs.iter().any(|&i| it::emt(rows[i].row.base.as_str(), rows[i].row.base.coin())) { continue; }
        for &i in legs { rows[i].row.kind = if rows[i].row.kind == Kind::Buy { Kind::SwapIn } else { Kind::SwapOut }; }
    }
}

/// D-TAX-SE-SWAP-FEE, D-TAX-GB-SWAP-FEE: a fiat fee row of a swap's group, its value in the report's currency.
fn value_fiat_fee_rows(rows: &mut [Entry], ps: &mut PriceService, currency: &str) -> Result<(), FiguresError> {
    for e in rows.iter_mut().filter(|e| e.row.kind == Kind::Fee && e.row.group.is_some() && e.row.base.is_fiat()) {
        e.row.fiat_value = ps.convert_fiat(&e.row.amount, e.row.base.as_str(), currency, e.row.at)?;
    }
    Ok(())
}

/// D-TAX-DK-RUBRIK: the income types in rubrik 20 (mining is a hobby account, other income for the user to classify).
const DK_RECEIVED: [&str; 3] = ["staking_reward", "lending_interest", "airdrop"];

/// D-TAX-DK-STABLECOIN: the stablecoins Skattestyrelsen treats as financial contracts (SKM2022.300.SR as skat.dk applies it).
fn dk_contract(symbol: &str, coin: Option<&str>) -> bool { named(symbol, coin, "USDT", "tether") || named(symbol, coin, "USDC", "usd-coin") || named(symbol, coin, "USDP", "paxos-standard") }
/// Every stablecoin the NOTE names: the contracts, and the others as not classified.
fn dk_stablecoin(symbol: &str, coin: Option<&str>) -> bool { stable(symbol) || named(symbol, coin, "USDP", "paxos-standard") }

/// Plan r10 C2–C6: whether a statutory list's `symbol` (its coin `id`) names a holding printed `printed`: a known coin by
/// its identity, anything else (cash, a unit no evidence identifies, a hand-built row) by the printed name, as main read it.
pub(super) fn named(printed: &str, coin: Option<&str>, symbol: &str, id: &str) -> bool { match coin { Some(c) => c == id, None => printed == symbol } }
/// A disposal's coin, from its asset identity (`prices::identity`): a coin id has no `:`; a key or a spelling is no coin.
pub(super) fn coin_of_id(id: &str) -> Option<&str> { (!id.contains(':')).then_some(id) }

/// D-TAX-DK-SWAP-VALUE: the side whose value both take, `true` for the coins received: a fiat stablecoin's side, else
/// Bitcoin's, else Ether's, else the side received (Skattestyrelsen's list ends with 2022; no historical rank is held).
fn dk_value_side(ins: &[&walk::Row], outs: &[&walk::Row]) -> Option<bool> {
    let tests: [fn(&str, Option<&str>) -> bool; 3] = [|b, c| dk_contract(b, c) || named(b, c, "EURC", "euro-coin"), |b, c| named(b, c, "BTC", "bitcoin"), |b, c| named(b, c, "ETH", "ethereum")];
    for t in tests {
        let (i, o) = (ins.iter().any(|r| t(r.base.as_str(), r.base.coin())), outs.iter().any(|r| t(r.base.as_str(), r.base.coin())));
        if i || o { return Some(i); }
    }
    Some(true)
}

/// D-TAX-SWAP-RECEIVED (BG, CZ, IE: `side` always the coins received; IT: only a group with an e-money token),
/// D-TAX-DK-SWAP-VALUE (DK: `dk_value_side`).
/// One value for both sides of an exchange of coins (a group of coin legs only): the side `side` names (`true`: the
/// coins received) gives its total, which the other side's legs share by their own values (evenly where one is
/// unpriced), the last taking the rest; set on this report's copy of the rows before the engine. Returns each group so
/// valued, listed.
fn value_groups(rows: &mut [Entry], side: fn(&[&walk::Row], &[&walk::Row]) -> Option<bool>) -> Result<Vec<String>, FiguresError> {
    let mut order: Vec<(i64, String)> = vec![];
    let mut groups: HashMap<(i64, String), Vec<usize>> = HashMap::new();
    for (i, e) in rows.iter().enumerate() {
        let Some(g) = &e.row.group else { continue };
        let k = (e.row.account, g.clone());
        if !groups.contains_key(&k) { order.push(k.clone()); }
        groups.entry(k).or_default().push(i);
    }
    let mut listed = vec![];
    for k in order {
        // The trade's legs; a fee row booked in the group is no leg (it is walked on its own).
        let legs: Vec<usize> = groups[&k].iter().copied().filter(|&i| rows[i].row.kind.in_leg() || rows[i].row.kind.out_leg()).collect();
        if legs.iter().any(|&i| rows[i].row.base.is_fiat()) { continue; }
        let (ins, outs): (Vec<usize>, Vec<usize>) = legs.iter().partition(|&&i| rows[i].row.kind.in_leg());
        if ins.is_empty() || outs.is_empty() { continue; }
        // `None`: the group is not valued at all (Italy: only an exchange with an e-money token is a disposal).
        let Some(received) = side(&ins.iter().map(|&i| &rows[i].row).collect::<Vec<_>>(), &outs.iter().map(|&i| &rows[i].row).collect::<Vec<_>>()) else { continue };
        let (from, to) = if received { (&ins, &outs) } else { (&outs, &ins) };
        // A side whose value is not known values nothing: the other side keeps its own values as an estimate, marked
        // missing, so the disposal is incomplete and counted in the banner.
        if from.iter().any(|&i| rows[i].row.value_missing.unwrap_or(rows[i].row.price_missing)) {
            for &i in to { let r = &mut rows[i].row; (r.price_missing, r.value_missing) = (true, Some(true)); }
            continue;
        }
        let mut value = Dec::zero();
        for &i in from { value = (&value + &rows[i].row.fiat_value)?; }
        if !value.is_positive() { continue; }
        let even = to.iter().any(|&i| !rows[i].row.fiat_value.is_positive());
        let mut weight = Dec::zero();
        for &i in to { weight = (&weight + &if even { Dec::one() } else { rows[i].row.fiat_value.clone() })?; }
        let mut left = value.clone();
        for (n, &i) in to.iter().enumerate() {
            let r = &mut rows[i].row;
            let share = if n == to.len() - 1 { left.clone() } else { (&value * &if even { Dec::one() } else { r.fiat_value.clone() })?.div(&weight)? };
            left = (&left - &share)?;
            r.fiat_value = share;
            (r.price_missing, r.value_missing) = (r.fee_missing, Some(false));
        }
        let legs = |side: &[usize]| side.iter().map(|&i| format!("{} {}", rows[i].row.base, rows[i].row.amount.to_s_f())).collect::<Vec<_>>().join(" + ");
        listed.push(format!("{} → {} {}", legs(&outs), legs(&ins), date(rows[outs[0]].row.at)));
    }
    Ok(listed)
}

/// D-TAX-STABLE-VALUE: a venue's ledger that books a stablecoin bought or sold for fiat as two grouped rows and no quote
/// (Kraken) gets the quote it left out, on this report's copy of the rows: the stablecoin legs (one coin, one direction)
/// take the fiat legs (one currency, the other direction, nothing else in the group) as their quote, shared by quantity,
/// the last taking what is left. 2.x values them at the dollar peg instead of the cash that changed hands, and so never
/// sees the Portuguese immediate fiat exit there. The tracker's enrichment is untouched.
fn quote_stablecoin_legs(rows: &mut [Stored]) -> Result<(), FiguresError> {
    let mut groups: HashMap<(i64, String), Vec<usize>> = HashMap::new();
    for (i, r) in rows.iter().enumerate() { if let Some(g) = &r.group { groups.entry((r.account, g.clone())).or_default().push(i); } }
    let direction = |k: Kind| if k.in_leg() { Some(true) } else if k.out_leg() { Some(false) } else { None };
    for legs in groups.values() {
        let (coins, cash): (Vec<usize>, Vec<usize>) = legs.iter().partition(|&&i| rows[i].base.is_stable());
        let (Some(&first), Some(&paid)) = (coins.first(), cash.first()) else { continue };
        let side = direction(rows[first].kind);
        if side.is_none() || !coins.iter().all(|&i| rows[i].base == rows[first].base && direction(rows[i].kind) == side && rows[i].quote_amount.is_none())
            || !cash.iter().all(|&i| rows[i].base.is_fiat() && rows[i].base == rows[paid].base && direction(rows[i].kind) == side.map(|d| !d)) { continue; }
        let mut total = Dec::zero();
        for &i in &cash { total = (&total + &rows[i].amount)?; }
        let mut quantity = Dec::zero();
        for &i in &coins { quantity = (&quantity + &rows[i].amount)?; }
        if !quantity.is_positive() { continue; }
        let mut left = total.clone();
        for (n, &i) in coins.iter().enumerate() {
            let share = if n == coins.len() - 1 { left.clone() } else { (&total * &rows[i].amount)?.div(&quantity)? };
            left = (&left - &share)?;
            rows[i].quote = Some(rows[paid].base.clone());
            rows[i].quote_amount = Some(share);
        }
    }
    Ok(())
}

/// Tax::CryptoScope#crypto? over the catalogue and the user's own classifications.
pub(crate) struct CryptoScope { classified: HashSet<String>, memo: std::cell::RefCell<HashMap<String, bool>> }

impl CryptoScope {
    /// The categories `crypto?` yields when the ticker resolves to more than one (sorted, distinct).
    pub(crate) fn ambiguous(&self, c: &Connection, symbol: &str) -> Result<Option<Vec<String>>, FiguresError> {
        if symbol.trim().is_empty() { return Ok(None); }
        let mut s = c.prepare_cached("SELECT DISTINCT category FROM assets WHERE symbol = ?1 AND category IS NOT NULL ORDER BY category")?;
        let categories: Vec<String> = s.query_map([symbol], |r| r.get(0))?.collect::<Result<_, _>>()?;
        Ok((categories.len() > 1).then_some(categories))
    }

    pub(crate) fn new(c: &Connection, user_id: i64) -> Result<CryptoScope, FiguresError> {
        let mut s = c.prepare("SELECT symbol FROM fund_classifications WHERE user_id = ?1")?;
        let classified = s.query_map([user_id], |r| r.get(0))?.collect::<Result<_, _>>()?;
        Ok(CryptoScope { classified, memo: Default::default() })
    }

    /// Whether the user saved a label's spelling as a fund: the saved classification decides it, not the label (plan r10 §1.6).
    pub(crate) fn fund(&self, label: &Label) -> bool { self.classified.contains(label.as_str().split_once(" (").map_or(label.as_str(), |(s, _)| s)) }

    pub(crate) fn crypto(&self, c: &Connection, symbol: &str) -> Result<bool, FiguresError> {
        if let Some(&known) = self.memo.borrow().get(symbol) { return Ok(known); }
        let mut s = c.prepare_cached("SELECT category, instrument_type FROM assets WHERE symbol = ?1")?;
        let assets: Vec<(Option<String>, Option<String>)> = s.query_map([symbol], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
        let mut categories: Vec<&str> = assets.iter().filter_map(|(c, _)| c.as_deref()).collect();
        categories.sort_unstable();
        categories.dedup();
        let crypto = !symbol.trim().is_empty() && !assets.is_empty() && !self.classified.contains(symbol)
            && !assets.iter().any(|(_, t)| matches!(t.as_deref(), Some("stock" | "etf" | "tokenized")))
            && categories == ["Cryptocurrency"];
        self.memo.borrow_mut().insert(symbol.to_string(), crypto);
        Ok(crypto)
    }
}

/// Tax::Report#tokenized_symbols_in_scope: the wrappers the rows touch, by what the row's venue lists under the symbol,
/// then by the coin the symbol means there; the catalogue's spelling, sorted.
fn tokenized_symbols<'a>(c: &Connection, rows: impl Iterator<Item = &'a Stored>) -> Result<Vec<String>, FiguresError> {
    let canonical = |s: &str| s.strip_suffix("SPV").map_or_else(|| s.to_string(), |head| format!("{head}x")).to_uppercase();
    // Plan r10 step 5: every leg (base, quote, fee) but cash; a coin label by its resolved coin, any other by its spelling
    // (a decorated label's text before its detail).
    let spelling = |l: &Label| l.as_str().split_once(" (").map_or(l.as_str(), |(s, _)| s).to_string();
    let legs: Vec<(&Stored, &Label)> = rows.flat_map(|r| std::iter::once(&r.base).chain(r.quote.as_ref()).chain(r.fee_currency.as_ref()).map(move |l| (r, l)))
        .filter(|(_, l)| !l.as_str().trim().is_empty() && !l.is_cash()).collect();
    let names: HashSet<String> = legs.iter().filter(|(_, l)| l.coin().is_none()).flat_map(|(_, l)| [spelling(l), canonical(&spelling(l))]).collect();
    let reference = Reference::load(c, &Venue::alpaca(c)?, &names)?;
    let mut listed = c.prepare("SELECT a.symbol, a.instrument_type FROM tickers t JOIN assets a ON a.id = t.base_asset_id \
                                WHERE t.exchange_id = ?1 AND t.base IN (?2, ?3) ORDER BY t.id LIMIT 1")?;
    let mut wrapper = c.prepare("SELECT symbol FROM assets WHERE external_id = ?1 AND instrument_type = 'tokenized' LIMIT 1")?;
    let mut out = vec![];
    for (r, l) in legs {
        let found = if let Some(coin) = l.coin() { wrapper.query_row([coin], |x| x.get::<_, Option<String>>(0)).optional()?.flatten() } else {
            let base = spelling(l);
            let venue_asset: Option<(Option<String>, Option<String>)> =
                listed.query_row(rusqlite::params![r.exchange_id, base, canonical(&base)], |x| Ok((x.get(0)?, x.get(1)?))).optional()?;
            let venue = reference.venue(&r.venue);
            match venue_asset {
                Some((symbol, Some(t))) if t == "tokenized" => symbol,
                _ => match alias_coin(&base, venue, Some(r.date()))
                    .or_else(|| venue.and_then(|v| catalogue_coin(&reference, &base, v)))
                    .or_else(|| venue.and_then(|v| catalogue_coin(&reference, &canonical(&base), v))) {
                    Some(coin) => wrapper.query_row([coin], |x| x.get::<_, Option<String>>(0)).optional()?.flatten(),
                    None => None,
                },
            }
        };
        if let Some(symbol) = found { if !out.contains(&symbol) { out.push(symbol); } }
    }
    out.sort();
    Ok(out)
}

/// ApiKey#sync_issue for every key but those of a stock venue other than Alpaca, as banner lines in the report's locale.
fn sync_issues(c: &Connection, user_id: i64, locale: &str) -> Result<Vec<String>, FiguresError> {
    // #710: each key's venue named by its account (`Kraken 2` while the exchange has two live accounts).
    let keys = crate::identity::with_key_account("k", |account| c.prepare(&format!("SELECT {}, k.key_type, k.status, k.last_sync_error, k.last_synced_at FROM api_keys k \
                           JOIN exchanges e ON e.id = k.exchange_id WHERE k.user_id = ?1 AND e.type IS NOT 'Exchanges::Ibkr' AND {} ORDER BY k.id", crate::identity::plain_label_sql("e.name", account),
                           if account == "NULL" { "1".to_string() } else { crate::identity::key_counted(c, user_id, "k")? }))?
        .query_map([user_id], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?,
                                      r.get::<_, Option<String>>(3)?, r.get::<_, Option<String>>(4)?)))?.collect::<rusqlite::Result<Vec<_>>>())?;
    let prefix = text(locale, "tax_report.incomplete_banner_prefix", &[]);
    let mut out = vec![];
    for (name, key_type, status, error, synced) in keys {
        let name = name.unwrap_or_default();
        // key_type 1 is :withdrawal; status 1 is :correct.
        let reason = if key_type == 1 { None }
            else if error.is_some_and(|e| !e.trim().is_empty()) { Some("exchange_sync_failed") }
            else if status == 1 && synced.is_none() { Some("exchange_never_synced") }
            else { None };
        if let Some(reason) = reason {
            out.push(format!("{prefix}: {}", text(locale, &format!("tax_report.warnings.{reason}"), &[("exchange", Arg::Text(&name))])));
        }
    }
    Ok(out)
}

/// D-TAX-CFEE-PREVIOUS-DAY: Tax::Report#attribute_trade_fees, on the stored rows of the whole history, before the
/// report's year is cut from it. An Alpaca CFEE (a coin fee of its own row, dated 00:00 UTC the day after the trades it
/// was charged on: `rows::cfee_fills`) goes to those fills, buys first (fewer coins, same cost), else sales (more coins
/// out, same proceeds), pro rata by amount, the last fill taking what is left; the fee's row leaves. The amounts the
/// rows are valued on stay (`Cfee::folded` is what the walk moves). 2.x took the fee's own UTC day, and only when the
/// New York day gave the same fills: a fee then went to the trades of the day after the right one, or to none.
/// D-TAX-CFEE-MATCHED-FILL: a timed CFEE goes to its one fill (`Cfee::fill`), where the report has it. A fee a buy cannot
/// take whole (it would leave the buy no units, or fewer than none) stays a row of its own; 2.x clamped the buy at zero.
/// `expense` (SE, GB): the fee stays a row of its own (a coin paid as a fee is a disposal), and each fill carries its
/// share of the fee's value as its expense instead. `folds(fee)`: whether this fee is attributed at all (IT: before 2023).
fn fold_cfees(rows: &mut Vec<Stored>, expense: bool, folds: &dyn Fn(&Stored) -> bool) -> Result<(), FiguresError> {
    let place: HashMap<i64, usize> = rows.iter().enumerate().map(|(i, r)| (r.id, i)).collect();
    let mut places = rows::cfee_places(rows);
    places.extend(rows.iter().enumerate().filter(|(_, r)| r.cfee.timed()).filter_map(|(i, r)| Some((i, vec![*place.get(&r.cfee.fill?)?]))));
    places.sort_by_key(|(i, _)| *i);
    let mut gone = HashSet::new();
    for (i, fills) in places {
        crate::figures::budget::check()?;
        let fee = &rows[i];
        if !(fee.amount.is_positive() && folds(fee)) { continue; }
        let fee = fee.clone();
        let amount = |r: &Stored| r.cfee.folded.clone().unwrap_or_else(|| r.amount.clone());
        let weights: Vec<Dec> = fills.iter().map(|&j| amount(&rows[j])).collect();
        let mut total = Dec::zero();
        for w in &weights { total = (&total + w)?; }
        if !total.is_positive() { continue; }
        if expense {
            let of = std::sync::Arc::new(rows::Attribution { fee: fee.clone(), weights, total });
            for (index, &j) in fills.iter().enumerate() { rows[j].cfee.expenses.push(rows::Expense { of: of.clone(), index }); }
            continue;
        }
        let mut left = fee.amount.clone();
        let mut folded = Vec::with_capacity(fills.len());
        for (n, &j) in fills.iter().enumerate() {
            let share = if n == fills.len() - 1 { left.clone() } else { (&fee.amount * &weights[n])?.div(&total)? };
            left = (&left - &share)?;
            folded.push(if rows[j].kind == Kind::Buy { (&weights[n] - &share)? } else { (&weights[n] + &share)? });
        }
        if fills.iter().zip(&folded).any(|(&j, net)| rows[j].kind == Kind::Buy && !net.is_positive()) { continue; }
        for (&j, net) in fills.iter().zip(folded) { rows[j].cfee.folded = Some(net); }
        gone.insert(fee.id);
    }
    rows.retain(|r| !gone.contains(&r.id));
    Ok(())
}

/// A cell as 2.x's CSV writes it through CsvSafe: a String (escaped when it reads as a formula after 2.x's lstrip, which
/// takes a NUL too; `v2::strip` answers the same, as what lstrip leaves never starts with what strip removes), anything
/// else as its `to_s`, or nil.
pub(crate) enum Cell { Text(String), Raw(String), Nil }

fn s(v: impl Into<String>) -> Cell { Cell::Text(v.into()) }
fn n(v: &Dec) -> Cell { Cell::Raw(v.to_s_f()) }
fn cents(v: &Dec) -> Result<Cell, FiguresError> { Ok(Cell::Raw(v.round(2)?.to_s_f())) }
fn iso(at: At) -> String { at.utc().format("%Y-%m-%dT%H:%M:%SZ").to_string() }
fn date(at: At) -> String { at.utc().format("%Y-%m-%d").to_string() }

pub(crate) fn line(out: &mut String, cells: &[Cell]) {
    const LEADERS: [char; 7] = ['=', '+', '-', '@', '\t', '\r', '\n'];
    let fields: Vec<String> = cells.iter().map(|c| match c {
        Cell::Nil => String::new(),
        Cell::Raw(v) => quote(v),
        Cell::Text(v) if v.is_empty() => "\"\"".into(),
        Cell::Text(v) if v.starts_with(LEADERS) || crate::v2::strip(v).starts_with(LEADERS) => quote(&format!("'{v}")),
        Cell::Text(v) => quote(v),
    }).collect();
    out.push_str(&fields.join(","));
    out.push('\n');
}

fn quote(v: &str) -> String {
    if v.contains([',', '"', '\r', '\n']) { format!("\"{}\"", v.replace('"', "\"\"")) } else { v.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #1061: Alpaca's BTC security (an ETF) beside the BTC coin, both stored as `BTC`; ids 1 and 2.
    fn shared_symbol() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../../tests/fixtures/settings_primary_schema.sql")).unwrap();
        c.execute_batch("PRAGMA foreign_keys = OFF;
            INSERT INTO users (id, email, created_at, updated_at, time_zone) VALUES (1, 'o@example.com', '2026-01-01', '2026-01-01', 'UTC');
            INSERT INTO exchanges (id, type, name, created_at, updated_at) VALUES (1, 'Exchanges::Alpaca', 'Alpaca', '2026-01-01', '2026-01-01');
            INSERT INTO assets (id, external_id, symbol, name, category, instrument_type, created_at, updated_at) VALUES
              (1, 'BTC.ARCX', 'BTC', 'Grayscale Bitcoin Mini Trust', 'ETF', 'etf', '2026-01-01', '2026-01-01'),
              (2, 'bitcoin', 'BTC', 'Bitcoin', 'Cryptocurrency', NULL, '2026-01-01', '2026-01-01');").unwrap();
        let mut day = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
        while day <= NaiveDate::from_ymd_opt(2025, 12, 31).unwrap() {
            c.execute("INSERT INTO fx_rates (currency, date, rate) VALUES ('USD', ?1, '1.08')", [day.to_string()]).unwrap();
            day = day.succ_opt().unwrap();
        }
        // The coin's buy and sale, the security's buy and its 2:1 split.
        for (kind, asset, amount, usd, at) in [(0, 2, "1", "60000", "2025-02-01 10:00:00"), (0, 1, "10", "300", "2025-02-02 10:00:00"),
                                               (15, 1, "10", "0", "2025-03-01 10:00:00"), (1, 2, "1", "70000", "2025-04-01 10:00:00")] {
            c.execute("INSERT INTO account_transactions (user_id, exchange_id, entry_type, base_currency, base_amount, quote_currency, quote_amount, base_asset_id, transacted_at, raw_data, created_at, updated_at) \
                       VALUES (1, 1, ?1, 'BTC', ?2, 'USD', ?3, ?4, ?5, '{}', '2026-01-01', '2026-01-01')", rusqlite::params![kind, amount, usd, asset, at]).unwrap();
        }
        c
    }

    #[test]
    fn a_rows_stored_asset_decides_its_scope_on_a_stock_venue() {
        let never = || -> Result<bool, FiguresError> { panic!("the stored class decides") };
        let spelled = Label::spelled("AAPL");
        assert!(crypto_row(false, Some(&spelled), Some(true), never).unwrap(), "a crypto venue keeps every row");
        assert!(crypto_row(false, Some(&spelled), Some(false), never).unwrap());
        assert!(crypto_row(false, Some(&spelled), None, never).unwrap());
        assert!(crypto_row(true, Some(&spelled), Some(false), never).unwrap(), "a coin");
        assert!(!crypto_row(true, Some(&spelled), Some(true), never).unwrap(), "a security");
        for by_symbol in [true, false] { assert_eq!(crypto_row(true, Some(&spelled), None, || Ok(by_symbol)).unwrap(), by_symbol, "no stored asset: by symbol"); }
    }

    /// D-TAX-SCOPE-STORED-ASSET (#1061): on a stock venue the asset a row stored decides whether it is crypto; the coin's
    /// rows are reported, the security's left to the broker report, and its split never reaches the coin's basis.
    #[test]
    fn a_coin_sharing_a_securitys_symbol_is_in_the_crypto_report() {
        let c = shared_symbol();
        let Prepared::Report(report) = prepare(&c, 1, "DE", 2025, false).unwrap() else { panic!("refused") };
        assert_eq!(report.scoped.iter().map(|r| (r.kind, r.amount.to_s_f())).collect::<Vec<_>>(), [(Kind::Buy, "1.0".to_string()), (Kind::Sell, "1.0".to_string())]);
        let Outcome::Csv(csv) = report.compute(&mut Unfetched, NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(), &mut |_| {}).unwrap() else { panic!("refused") };
        let disposals: Vec<Vec<&str>> = csv.lines().skip(1).map(|l| l.split(',').collect()).collect();
        assert_eq!(disposals.len(), 1, "{csv}");
        // Quantity, then the cost: the 60,000 USD purchase at 1.08, not 11/21 of it. D-TAX-COIN-IDENTITY: the coin shares
        // its spelling with the owner's ETF, so it prints its name.
        assert_eq!((disposals[0][2], disposals[0][3], disposals[0][5]), ("BTC (Bitcoin)", "1.0", "55555.56"), "{csv}");
    }

    /// #710 slice 7a: a group id is its account's. A fiat leg on account 1 and an unrelated coin leg on account 2 of one
    /// venue that happen to share a group id are no trade for cash: Poland converts no cash for them (`pl_components`) and
    /// the wealth reports count no fiat paid (`fiat_trades`).
    #[test]
    fn one_group_id_on_two_accounts_is_no_trade_for_cash() {
        let c = shared_symbol();
        c.execute_batch(include_str!("../../migrations/20261103000001_nbp_rates.sql")).unwrap();
        c.execute_batch(include_str!("../../migrations/20261104000001_rust_tax_pl_carry.sql")).unwrap();
        let Prepared::Report(mut report) = prepare(&c, 1, "PL", 2025, false).unwrap() else { panic!("refused") };
        let leg = |id: i64, kind: Kind, base: &str, account: i64| Stored { base: base.into(), quote: None, quote_amount: None, group: Some("g".into()), account,
                                                                             ..btc(id, kind, "100", None, "2025-03-01 10:00:00") };
        report.scoped = vec![leg(1, Kind::Sell, "EUR", 1), leg(2, Kind::Buy, "BTC", 2)];
        assert_eq!(report.nbp_needs(), [], "no cash converted");
        let mut fetcher = Unfetched;
        let (paid, received) = {
            let mut ps = PriceService::new(&report.reference, &report.fx, NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(), &mut fetcher);
            report.fiat_trades(&mut ps, "EUR").unwrap()
        };
        assert_eq!((paid.to_s_f(), received.to_s_f()), ("0.0".to_string(), "0.0".to_string()), "no fiat paid");
        // The same legs on one account are a trade for cash.
        report.scoped = vec![leg(1, Kind::Sell, "EUR", 1), leg(2, Kind::Buy, "BTC", 1)];
        assert_eq!(report.nbp_needs().len(), 1);
    }

    // ---- D-TAX-CFEE-MATCHED-FILL: the fold ----
    fn d(s: &str) -> Dec { Dec::strict(s).unwrap() }
    fn btc(id: i64, kind: Kind, amount: &str, paid: Option<&str>, at: &str) -> Stored {
        Stored { id, exchange_id: 1, venue: "alpaca".into(), kind, base: "BTC".into(), amount: d(amount), quote: paid.map(|_| "USD".into()), quote_amount: paid.map(d),
                 fee_currency: None, fee_amount: None, tx_id: None, group: None, at: At::from_sql(at).unwrap(), per_share: None, stated: None, linked_to: None,
                 to_venue: None, to_exchange_id: None, base_asset: None, bot_order: None, account: 1, to_account: None, to_base: None,
                 cfee: rows::Cfee { price: paid.map(|p| d(p).div(&d(amount)).unwrap()), symbol: Some("BTC/USD".into()), ..Default::default() } }
    }
    fn legacy(id: i64, amount: &str, at: &str) -> Stored { Stored { cfee: rows::Cfee { fee: true, ..Default::default() }, ..btc(id, Kind::Fee, amount, None, at) } }
    fn timed(id: i64, amount: &str, price: &str, booked: &str, created: &str) -> Stored {
        let raw = serde_json::json!({ "activity_type": "CFEE", "created_at": created, "symbol": "BTCUSD", "price": price });
        Stored { cfee: rows::Cfee { fee: true, charged: rows::charged(&raw), price: Some(d(price)), symbol: Some("BTCUSD".into()), raw_price: rows::raw_price("BTC", &raw), ..Default::default() },
                 ..btc(id, Kind::Fee, amount, None, &format!("{booked} 00:00:00")) }
    }
    fn folded(mut rows: Vec<Stored>, expense: bool) -> Vec<Stored> {
        rows::place_cfees(&mut rows).unwrap();
        fold_cfees(&mut rows, expense, &|_| true).unwrap();
        rows
    }
    /// Each row left: id, the amount it is walked on, its quote, and how many fees it carries as its expense.
    fn left(rows: &[Stored]) -> Vec<(i64, String, Option<String>, usize)> {
        rows.iter().map(|r| (r.id, r.cfee.folded.clone().unwrap_or_else(|| r.amount.clone()).to_s_f(), r.quote_amount.as_ref().map(Dec::to_s_f), r.cfee.expenses.len())).collect()
    }
    fn row(id: i64, amount: &str, quote: Option<&str>, expenses: usize) -> (i64, String, Option<String>, usize) { (id, amount.into(), quote.map(String::from), expenses) }

    /// A legacy and a timed fee on one buy, in either order: both leave it, 0.97 BTC for its 100 dollars. A fee that would
    /// leave the buy nothing (or less) stays a row of its own, and the buy keeps what it had.
    #[test]
    fn a_buy_takes_a_legacy_and_a_timed_fee_whole_or_not_at_all() {
        let timed_first = folded(vec![btc(1, Kind::Buy, "1", Some("100"), "2026-03-02 10:00:00"), timed(2, "0.02", "100", "2026-03-02", "2026-03-02T10:00:02Z"),
                                      legacy(3, "0.01", "2026-03-03 00:00:00")], false);
        let legacy_first = folded(vec![btc(1, Kind::Buy, "1", Some("100"), "2026-03-07 10:00:00"), legacy(3, "0.01", "2026-03-08 00:00:00"),
                                       timed(2, "0.02", "100", "2026-03-09", "2026-03-07T10:00:02Z")], false);
        for rows in [timed_first, legacy_first] { assert_eq!(left(&rows), [row(1, "0.97", Some("100.0"), 0)]); }
        let rows = folded(vec![btc(1, Kind::Buy, "0.025", Some("2.5"), "2026-03-02 10:00:00"), timed(2, "0.02", "100", "2026-03-02", "2026-03-02T10:00:02Z"),
                               legacy(3, "0.01", "2026-03-03 00:00:00")], false);
        assert_eq!(left(&rows), [row(1, "0.005", Some("2.5"), 0), row(3, "0.01", None, 0)]);
        let rows = folded(vec![btc(1, Kind::Buy, "0.02", Some("2"), "2026-03-02 10:00:00"), timed(2, "0.02", "100", "2026-03-02", "2026-03-02T10:00:02Z")], false);
        assert_eq!(left(&rows), [row(1, "0.02", Some("2.0"), 0), row(2, "0.02", None, 0)], "matched for its time, a row of its own in tax");
    }

    /// A sale takes a fee larger than itself: a legacy 0.02 BTC fee on a 0.01 BTC sale of the day before disposes of 0.03
    /// BTC for the sale's proceeds; SE and GB keep the fee a row and the sale carries it as its expense.
    #[test]
    fn a_sale_takes_a_fee_larger_than_itself() {
        let rows = || vec![btc(1, Kind::Buy, "1", Some("100"), "2026-03-01 10:00:00"), btc(2, Kind::Sell, "0.01", Some("5"), "2026-03-02 10:00:00"), legacy(3, "0.02", "2026-03-03 00:00:00")];
        assert_eq!(left(&folded(rows(), false)), [row(1, "1.0", Some("100.0"), 0), row(2, "0.03", Some("5.0"), 0)]);
        assert_eq!(left(&folded(rows(), true)), [row(1, "1.0", Some("100.0"), 0), row(2, "0.01", Some("5.0"), 1), row(3, "0.02", None, 0)]);
    }

    /// SE and GB: a timed fee is the expense of its one fill, not of the day's others.
    #[test]
    fn a_timed_fee_is_the_expense_of_its_fill_only() {
        let rows = folded(vec![btc(1, Kind::Buy, "0.5", Some("50"), "2026-03-02 10:00:00"), btc(2, Kind::Buy, "0.5", Some("51"), "2026-03-02 23:00:00"),
                               timed(3, "0.001", "100", "2026-03-02", "2026-03-02T10:00:03Z")], true);
        assert_eq!(left(&rows), [row(1, "0.5", Some("50.0"), 1), row(3, "0.001", None, 0), row(2, "0.5", Some("51.0"), 0)]);
    }

    /// A legacy fee on the day after a coin sale and a buy of the BTC security: the security is out of the crypto report
    /// before the fold, so the fee goes to the coin's sale, as before.
    #[test]
    fn a_legacy_fee_beside_a_securitys_buy_folds_into_the_coins_sale() {
        let c = shared_symbol();
        c.execute_batch("INSERT INTO account_transactions (user_id, exchange_id, entry_type, base_currency, base_amount, quote_currency, quote_amount, base_asset_id, transacted_at, raw_data, created_at, updated_at) VALUES
            (1, 1, 0, 'BTC', 5, 'USD', 150, 1, '2025-04-01 11:00:00', '{}', '2026-01-01', '2026-01-01'),
            (1, 1, 10, 'BTC', 0.001, NULL, NULL, 2, '2025-04-02 00:00:00', '{\"activity_type\":\"CFEE\"}', '2026-01-01', '2026-01-01');").unwrap();
        let Prepared::Report(report) = prepare(&c, 1, "DE", 2025, false).unwrap() else { panic!("refused") };
        assert_eq!(report.scoped.iter().map(|r| (r.kind, r.cfee.folded.clone().unwrap_or_else(|| r.amount.clone()).to_s_f())).collect::<Vec<_>>(),
                   [(Kind::Buy, "1.0".to_string()), (Kind::Sell, "1.001".to_string())]);
    }
}
