//! #1110: a Binance file's dust conversions, judged as whole conversions against whole stored conversions.
//!
//! Every stored conversion near the file's dust is one statement: a retained A12 API pair (its bindings), a stored dust
//! group (any origin: file pair, accepted unit, 2.x multi-leg group, 2.x API pair without a binding), or a groupless
//! dust row. The file's units are assigned one to one to the statements they equal (one rule, independent of the file's
//! row order). An assigned unit is a duplicate; an unassigned unit touching stored history (or not one whole valid
//! pair) is the file's statement, warned about; anything else is new.
use super::{image, insert_from, mine, owned, refused, Binding, DUST_UNIT};
use crate::{sync::{activities::Entry, ledger::BY_TIME, sql_time, Key, SyncError}, v2::BigDec};
use crate::engine::model::FencedTransaction;
use chrono::{DateTime, Duration, Utc};
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Binance's operation name of a dust conversion's rows.
pub(super) const OPERATION: &str = "Small Assets Exchange BNB";
/// An A12 retained id the writer itself makes (what an export of synced history carries).
pub(super) fn reserved(id: &str) -> bool { id.starts_with("binance-a12-v1:") || id.starts_with("dust-a12-v1-") }
/// Whether a file unit is a dust conversion (its group starts `dust`, case-sensitive, or a row is Binance's dust row).
pub(super) fn is_dust(rows: &[&Entry]) -> bool {
    rows.iter().any(|e| e.group_id.as_deref().is_some_and(|g| g.starts_with("dust")) || e.raw.value["operation"] == OPERATION)
}

/// What one dust unit of the file came to.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Verdict {
    /// Already stored: the rows it is.
    Duplicate(Vec<i64>),
    /// A suppressed retained event: skipped, as before.
    Skipped,
    /// The file's statement against stored history: warned, written on the answer (`""`: retained ids, else `DUST_UNIT`).
    Warn(&'static str),
    /// Nothing stored is it or touches it: written.
    New,
}

/// A stored amount: a retained decimal (and the double its row holds, which the export writes) or a stored double.
#[derive(Clone, Debug)]
enum Amount { Exact(BigDec, Option<f64>), Stored(f64) }
impl Amount {
    /// `d` is this amount: exactly, or (a stored double) the same double or its readback, which the export writes.
    fn is(&self, d: &BigDec) -> bool {
        match self { Amount::Exact(x, f) => x == d || f.is_some_and(|f| Amount::Stored(f).is(d)), Amount::Stored(f) => d.to_f() == *f || BigDec::from_f64(*f).is_ok_and(|x| &x == d) }
    }
}
type Money = Option<(Option<String>, Amount)>;
/// A quote: its currency and amount, either may be blank.
type Quote = (Option<String>, Option<Amount>);

#[derive(Clone, Debug)]
struct Leg {
    kind: i64, coin: String, amount: Amount, fee: Money, quote: Quote,
    /// A retained leg's group, which its export names (an edited group is an edited export).
    group: Option<String>,
    /// Milliseconds; `api` legs (a venue read wrote them) carry the venue's fractional time, compared within a second
    /// either side.
    ms: i64, api: bool,
    /// The whole UTC second the ledger holds (what the app's export writes).
    second: i64,
    /// Its stored or retained id.
    id: Option<String>,
    /// An incoming BNB leg the venue charged in BNB: its net, which a Binance-format file (no fee column) states.
    net: Option<BigDec>,
}

#[derive(Debug)]
struct Statement {
    legs: Vec<Leg>, rows: Vec<i64>, accepted: bool,
    /// A suppressed retained pair (`partial`: one leg only, which the file cannot settle).
    suppressed: bool, partial: bool,
    /// A retained API pair: its bindings (indexes), validated before it decides anything.
    bindings: Vec<usize>,
    /// A stored dust group that is not one whole conversion (a leg deleted): touching it refuses.
    broken: bool,
    /// A file pair the API adopted (a retained file twin's group): the API's evidence, as a retained pair is.
    twin: bool,
    /// The adopting API conversion's time (ms), when the twin kept it.
    api_ms: Option<i64>,
}
impl Statement {
    /// #1110 API seniority: the API's own conversion (a retained pair, or the file pair it adopted).
    fn api(&self) -> bool { !self.bindings.is_empty() || self.twin }
}

fn fee_of(e: &Entry) -> Option<(Option<String>, BigDec)> {
    e.fee_amount.as_ref().filter(|d| !d.is_zero()).map(|d| (e.fee_currency.as_deref().map(str::to_string), d.clone()))
}
fn quote_is(s: &Quote, e: &Entry) -> bool {
    s.0.as_deref() == e.quote_currency.as_deref() && match (&s.1, &e.quote_amount) { (None, None) => true, (Some(a), Some(d)) => a.is(d), _ => false }
}
fn money_is(stored: &Money, file: &Option<(Option<String>, BigDec)>) -> bool {
    match (stored, file) { (None, None) => true, (Some((c, a)), Some((fc, d))) => c == fc && a.is(d), _ => false }
}
fn stored_money(currency: Option<String>, value: Option<f64>, zero_is_none: bool) -> Money {
    value.filter(|v| !zero_is_none || *v != 0.0).map(|v| (currency, Amount::Stored(v)))
}
fn ms(e: &Entry) -> Option<i64> { e.transacted_at.map(|t| t.timestamp_millis()) }
fn tolerance() -> BigDec { BigDec::parse("0.00000001").expect("decimal") }

/// Leg `e` of the file is stored leg `s` of a statement (`accepted`: its ids were stripped, so ids do not count).
fn leg_is(e: &Entry, s: &Leg, accepted: bool) -> bool {
    let Some(t) = ms(e) else { return false };
    if e.entry_type != s.kind || e.base_currency.as_deref() != Some(s.coin.as_str()) { return false }
    let named = e.tx_id.is_some() && !accepted;
    if named && s.id.as_deref() != e.tx_id.as_deref() { return false }
    // A named leg is compared as its export spells it (whole seconds); an API time within a second either side.
    let time = if !named && s.api { (t - s.ms).abs() <= 1000 } else { t.div_euclid(1000) == s.second };
    if !time || !quote_is(&s.quote, e) || (named && s.group.is_some() && e.group_id.as_deref() != s.group.as_deref()) { return false }
    let fee = fee_of(e);
    if let (Some(net), None, None) = (&s.net, &fee, &e.tx_id) {
        let unit = tolerance();
        return e.base_amount >= net - &unit && e.base_amount <= net + &unit;
    }
    s.amount.is(&e.base_amount) && money_is(&s.fee, &fee)
}

/// A perfect matching of `n` file legs to `m` stored legs over `edge` (Kuhn): the stored leg of each file leg.
fn matching(n: usize, m: usize, edge: impl Fn(usize, usize) -> bool) -> Vec<Option<usize>> {
    fn grow(i: usize, m: usize, edge: &dyn Fn(usize, usize) -> bool, seen: &mut [bool], owner: &mut [Option<usize>]) -> bool {
        for j in 0..m {
            if seen[j] || !edge(i, j) { continue }
            seen[j] = true;
            let prev = owner[j];
            if prev.is_none() || prev.is_some_and(|k| grow(k, m, edge, seen, owner)) { owner[j] = Some(i); return true }
        }
        false
    }
    let mut owner = vec![None; m];
    for i in 0..n { grow(i, m, &edge, &mut vec![false; m], &mut owner); }
    let mut of = vec![None; n];
    for (j, i) in owner.iter().enumerate() { if let Some(i) = i { of[*i] = Some(j); } }
    of
}

/// Unit `rows` is statement `s`: as many legs, each leg one of its legs.
fn unit_is(rows: &[&Entry], s: &Statement) -> bool {
    rows.len() == s.legs.len() && matching(rows.len(), s.legs.len(), |i, j| leg_is(rows[i], &s.legs[j], s.accepted)).iter().all(Option::is_some)
}

/// Unit `rows` touches statement `s` without being it: it names one of its legs; or (a suppressed retained event) a leg of
/// a compatible kind and coin falls in its window; or its outgoing leg is the same coin and amount as one of `s`'s
/// outgoing legs within a second; or (a one-leg statement) a leg is that leg but for its id.
fn touches(rows: &[&Entry], s: &Statement) -> bool {
    let named = rows.iter().any(|e| e.tx_id.as_deref().is_some_and(|id| s.legs.iter().any(|l| l.id.as_deref() == Some(id))));
    if named { return true }
    if s.suppressed {
        return rows.iter().any(|e| s.legs.iter().any(|l| e.entry_type == l.kind && e.base_currency.as_deref().is_none_or(|c| c == l.coin)
            && ms(e).is_none_or(|t| (t - l.ms).abs() <= 1000)));
    }
    if s.legs.len() == 1 { return rows.iter().any(|e| leg_is(e, &s.legs[0], true)) }
    rows.iter().filter(|e| e.entry_type == 3 && e.base_currency.as_deref() != Some("BNB")).any(|e| s.legs.iter().any(|l| {
        l.kind == 3 && e.base_currency.as_deref() == Some(l.coin.as_str()) && l.amount.is(&e.base_amount)
            && ms(e).is_some_and(|t| (l.api && (t - l.ms).abs() <= 1000) || t.div_euclid(1000) == l.second)
    }))
}

/// One whole valid pair: one incoming BNB and one outgoing non-BNB leg, at one time, both positive.
pub(super) fn whole(rows: &[&Entry]) -> bool {
    let (inn, out): (Vec<_>, Vec<_>) = (rows.iter().filter(|e| e.entry_type == 2).collect(), rows.iter().filter(|e| e.entry_type == 3).collect());
    let [inn] = inn[..] else { return false };
    let [out] = out[..] else { return false };
    rows.len() == 2 && inn.base_currency.as_deref() == Some("BNB") && out.base_currency.as_deref().is_some_and(|c| c != "BNB")
        && out.transacted_at.is_some_and(|t| inn.transacted_at.is_some_and(|i| i.timestamp() == t.timestamp())) && out.base_amount.is_positive() && inn.base_amount.is_positive()
}

/// Today's check of a retained pair's live rows (each exists, is this account's, keeps its id, group, raw identity, kind
/// and coin, and its group holds exactly the pair), or the stored-state refusal.
fn validate(c: &FencedTransaction<'_>, key: &Key, bindings: &[Binding], pair: &[usize]) -> Result<(), SyncError> {
    let mut images = vec![];
    for &b in pair {
        let a = &bindings[b];
        let row = match image(c, a.row_id) {
            Ok(row) => row,
            Err(rusqlite::Error::QueryReturnedNoRows) => return Err(refused("CSV alias points to deleted row")),
            Err(error) => return Err(error.into()),
        };
        images.push(row);
    }
    for (&b, row) in pair.iter().zip(&images) {
        let a = &bindings[b];
        if !owned(row, key) || row["tx_id"] != a.tx_id || row["group_id"] != json!(a.group) || row["entry_type"] != a.kind || row["base_currency"] != a.coin {
            return Err(refused("CSV alias changed"))
        }
        let mut raw: Value = serde_json::from_str(row["raw_data"].as_str().ok_or_else(|| refused("missing CSV candidate raw data"))?).map_err(|_| refused("unreadable CSV candidate raw data"))?;
        if let Some(raw) = raw.as_object_mut() { raw.remove("file_twin_at"); }
        if !a.event.legacy(&raw, a.at).is_ok_and(|e| e.equivalent(&a.event)) { return Err(refused("CSV candidate identity changed")) }
    }
    for &b in pair {
        let a = &bindings[b];
        let n: i64 = c.query_row(&format!("SELECT count(*) FROM account_transactions WHERE user_id=?1 AND exchange_id=?2 AND {} AND group_id=?3", mine(key)),
                                 params![key.user_id, key.exchange_id, a.group], |r| r.get(0))?;
        if n != 2 { return Err(refused("CSV candidate is not one whole pair")) }
    }
    Ok(())
}

/// The statements near the file's dust: retained pairs among `bindings`, stored dust groups and groupless dust rows.
fn statements(c: &FencedTransaction<'_>, key: &Key, bindings: &[Binding], twins: &HashMap<String, Option<i64>>, seconds: &HashSet<i64>) -> Result<Vec<Statement>, SyncError> {
    let mut out = vec![];
    let mut pairs: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, a) in bindings.iter().enumerate() { if let Some(p) = a.event.pair_key() { pairs.entry(p.tuple().to_string()).or_default().push(i); } }
    let mut bound: HashSet<i64> = HashSet::new();
    for pair in pairs.into_values() {
        let legs = pair.iter().map(|&i| {
            let a = &bindings[i];
            let after = |k: &str| a.after[k].as_str().map(str::to_string);
            let net = (a.kind == 2).then(|| BigDec::parse(&a.net).ok()).flatten();
            Ok(Leg { kind: a.kind, coin: a.coin.clone(), amount: Amount::Exact(BigDec::parse(&a.amount).map_err(|_| refused("unreadable retained identity evidence"))?, a.after["base_amount"].as_f64()),
                     fee: stored_money(after("fee_currency"), a.after["fee_amount"].as_f64(), true), quote: (after("quote_currency"), a.after["quote_amount"].as_f64().map(Amount::Stored)),
                     group: a.group.clone(),
                     ms: a.at, api: true, id: Some(a.tx_id.clone()), net,
                     second: a.after["transacted_at"].as_str().and_then(|t| crate::codec::parse_time(t).ok()).map_or(a.at.div_euclid(1000), |t| t.timestamp()) })
        }).collect::<Result<Vec<_>, SyncError>>()?;
        bound.extend(pair.iter().map(|&i| bindings[i].row_id));
        let suppressed = pair.iter().filter(|&&i| bindings[i].suppressed).count();
        out.push(Statement { legs, rows: pair.iter().map(|&i| bindings[i].row_id).collect(), accepted: false, suppressed: suppressed > 0, partial: suppressed > 0 && suppressed < pair.len(), bindings: pair, broken: false, twin: false, api_ms: None });
    }
    let accepted = if crate::tracker::import::origins_ready(c)? {
        format!("EXISTS(SELECT 1 FROM import_row_origins o WHERE o.transaction_id=a.id AND o.import_kind='{}')", crate::tracker::import::BINANCE_ACCEPTED)
    } else { "0".into() };
    let rid = key.scope.row_id("a");
    // A row a file wrote (its origin recorded): its time is the file's whole second, never the venue's.
    let filed = if crate::tracker::import::origins_ready(c)? { "EXISTS(SELECT 1 FROM import_row_origins o WHERE o.transaction_id=a.id)" } else { "0" };
    let columns = format!("a.id, {rid}, a.entry_type, a.base_currency, a.base_amount, a.quote_currency, a.quote_amount, a.fee_currency, a.fee_amount, a.transacted_at, a.group_id, {accepted}, {filed}");
    type Row = (i64, Option<String>, i64, String, f64, Option<String>, Option<f64>, Option<String>, Option<f64>, String, Option<String>, bool, bool);
    let read = |r: &rusqlite::Row<'_>| -> rusqlite::Result<Row> {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?, r.get(12)?))
    };
    let mut seen: HashSet<i64> = HashSet::new();
    let mut groups: BTreeMap<String, Vec<Row>> = BTreeMap::new();
    let mut lone: Vec<Row> = vec![];
    let mut sorted: Vec<i64> = seconds.iter().copied().collect();
    sorted.sort_unstable();
    for s in sorted {
        let (from, to) = (sql_time(DateTime::<Utc>::from_timestamp(s - 1, 0).unwrap_or_default()), sql_time(DateTime::<Utc>::from_timestamp(s + 2, 0).unwrap_or_default()));
        let mut q = c.prepare_cached(&format!("SELECT {columns} FROM account_transactions a WHERE a.user_id=?1 AND a.exchange_id=?2 AND {} AND a.group_id IN \
            (SELECT b.group_id FROM account_transactions b {BY_TIME} WHERE b.user_id=?1 AND b.exchange_id=?2 AND {} AND b.transacted_at>=?3 AND b.transacted_at<?4 AND b.group_id GLOB 'dust*') ORDER BY a.id",
            key.scope.rows("a"), key.scope.rows("b")))?;
        for r in q.query_map(params![key.user_id, key.exchange_id, from, to], read)? {
            let r = r?;
            if bound.contains(&r.0) || !seen.insert(r.0) { continue }
            groups.entry(r.10.clone().unwrap_or_default()).or_default().push(r);
        }
        let mut q = c.prepare_cached(&format!("SELECT {columns} FROM account_transactions a {BY_TIME} WHERE a.user_id=?1 AND a.exchange_id=?2 AND {} AND a.group_id IS NULL \
            AND a.transacted_at>=?3 AND a.transacted_at<?4 AND ((a.entry_type IN (2,3,11) AND json_valid(a.raw_data) AND json_extract(a.raw_data,'$.operation')=?5) OR (a.entry_type IN (2,3) AND {accepted}))",
            key.scope.rows("a")))?;
        for r in q.query_map(params![key.user_id, key.exchange_id, from, to, OPERATION], read)? {
            let r = r?;
            if bound.contains(&r.0) || !seen.insert(r.0) { continue }
            lone.push(r);
        }
    }
    let leg = |r: &Row| -> Result<Leg, SyncError> {
        let at = crate::codec::parse_time(&r.9).map_err(|e| SyncError(format!("dust row time {}: {e:?}", r.9)))?;
        let fee = stored_money(r.7.clone(), r.8, true);
        // An incoming BNB leg the venue charged in BNB (a 2.x API pair has no binding yet): a Binance-format file states
        // its net.
        let net = match (&fee, r.2, &r.1) {
            (Some((Some(cur), Amount::Stored(f))), 2, Some(_)) if cur == "BNB" && r.3 == "BNB" && !r.12 => BigDec::from_f64(r.4).ok().zip(BigDec::from_f64(*f).ok()).map(|(a, f)| &a - &f),
            _ => None,
        };
        Ok(Leg { kind: r.2, coin: r.3.clone(), amount: Amount::Stored(r.4), fee, quote: (r.5.clone(), r.6.map(Amount::Stored)), group: None, ms: at.timestamp_millis(),
                 api: r.1.is_some() && !r.12, id: r.1.clone(), net, second: at.timestamp() })
    };
    for (group, rows) in groups {
        let legs = rows.iter().map(leg).collect::<Result<Vec<_>, _>>()?;
        // An accepted group is the file's statement as the user gave it, whole whatever its shape.
        let accepted = rows.iter().all(|r| r.11);
        let broken = !accepted && (legs.len() < 2 || !legs.iter().any(|l| l.kind == 2 && l.coin == "BNB") || !legs.iter().any(|l| l.kind == 3 && l.coin != "BNB"));
        out.push(Statement { accepted, rows: rows.iter().map(|r| r.0).collect(), legs, suppressed: false, partial: false, bindings: vec![], broken, twin: !broken && twins.contains_key(&group), api_ms: twins.get(&group).copied().flatten() });
    }
    for r in &lone { out.push(Statement { legs: vec![leg(r)?], rows: vec![r.0], accepted: r.11, suppressed: false, partial: false, bindings: vec![], broken: false, twin: false, api_ms: None }); }
    // Deterministic: by time, then row.
    out.sort_by_key(|s| (s.legs.iter().map(|l| l.ms).min().unwrap_or_default(), s.rows.iter().min().copied().unwrap_or_default()));
    Ok(out)
}

/// A unit's content, for an order of units that does not depend on the file's row order.
fn content(rows: &[&Entry]) -> String {
    let mut legs: Vec<String> = rows.iter().map(|e| format!("{}|{:?}|{}|{:?}|{:?}|{:?}|{:?}|{:?}", e.entry_type, e.base_currency, e.base_amount.to_s_f(),
        fee_of(e).map(|(c, d)| (c, d.to_s_f())), e.quote_currency, e.quote_amount.as_ref().map(BigDec::to_s_f), ms(e), e.tx_id)).collect();
    legs.sort();
    legs.join(";")
}

/// The verdict of each dust unit (`units`: each unit's rows), in `units`' order; a stored-state refusal fails the file.
pub(super) fn judge(c: &FencedTransaction<'_>, key: &Key, bindings: &[Binding], twins: &HashMap<String, Option<i64>>, units: &[Vec<&Entry>]) -> Result<Vec<Verdict>, SyncError> {
    let seconds: HashSet<i64> = units.iter().flatten().filter_map(|e| e.transacted_at).map(|t| t.timestamp()).collect();
    let stored = statements(c, key, bindings, twins, &seconds)?;
    let mut order: Vec<usize> = (0..units.len()).collect();
    let keys: Vec<String> = units.iter().map(|u| content(u)).collect();
    order.sort_by(|a, b| keys[*a].cmp(&keys[*b]).then(a.cmp(b)));
    let assigned = matching(order.len(), stored.len(), |i, j| unit_is(&units[order[i]], &stored[j]));
    let mut statement_of = vec![None; units.len()];
    for (i, j) in assigned.into_iter().enumerate() { statement_of[order[i]] = j; }
    let mut checked: HashSet<usize> = HashSet::new();
    let mut check = |j: usize| -> Result<(), SyncError> {
        if stored[j].partial { return Err(refused("partial suppressed pair")) }
        if checked.insert(j) && !stored[j].bindings.is_empty() && !stored[j].suppressed { validate(c, key, bindings, &stored[j].bindings)?; }
        Ok(())
    };
    let names = |rows: &[&Entry], s: &Statement| rows.iter().any(|e| e.tx_id.as_deref().is_some_and(|id| s.legs.iter().any(|l| l.id.as_deref() == Some(id))));
    let mut verdicts: Vec<Option<Verdict>> = vec![None; units.len()];
    // #1110 API seniority: an API conversion a unit is (whole), or names, is that unit's; no other unit uses it.
    let mut held: HashSet<usize> = statement_of.iter().flatten().copied().collect();
    for (u, rows) in units.iter().enumerate() {
        // A retained pair the unit names is checked whatever the unit comes to (an accepted twin hides no deleted leg).
        for j in (0..stored.len()).filter(|&j| !stored[j].bindings.is_empty() && names(rows, &stored[j])) { check(j)?; }
        if let Some(j) = statement_of[u] {
            let s = &stored[j];
            check(j)?;
            verdicts[u] = Some(if s.suppressed { Verdict::Skipped } else { Verdict::Duplicate(s.rows.clone()) });
            continue;
        }
        // A unit naming the API's leg it is not (an edited or row-limited export of synced history): the API's version.
        if let Some(j) = (0..stored.len()).find(|&j| stored[j].api() && !stored[j].suppressed && names(rows, &stored[j])) {
            held.insert(j);
            verdicts[u] = Some(Verdict::Skipped);
        }
    }
    // Then one to one, the API conversions left to the units' outgoing coins (same coin within the API's window; equal
    // amounts first): a unit holding one is the API's conversion as the file states it (owner, 2026-12-06: same coin and
    // time is the same trade), skipped whole.
    // In the units' content order (and each unit's legs by content): the file's row order decides nothing.
    let legs_of = |u: usize| { let mut l: Vec<&Entry> = units[u].clone(); l.sort_by_cached_key(|e| content(&[*e])); l };
    let outgoing: Vec<(usize, &Entry)> = order.iter().copied().filter(|&u| verdicts[u].is_none())
        .flat_map(|u| legs_of(u).into_iter().filter(|e| e.entry_type == 3 && e.base_currency.as_deref() != Some("BNB")).map(move |e| (u, e))).collect();
    let details: Vec<(usize, &Leg)> = (0..stored.len()).filter(|j| stored[*j].api() && !stored[*j].suppressed && !held.contains(j))
        .flat_map(|j| stored[j].legs.iter().filter(|l| l.kind == 3 && l.coin != "BNB").map(move |l| (j, l))).collect();
    // An adopted file pair's legs are the file's; its API time (or, a twin kept before, the second either side) counts.
    let near = |e: &Entry, j: usize, l: &Leg| e.base_currency.as_deref() == Some(l.coin.as_str())
        && ms(e).is_some_and(|t| (l.api && (t - l.ms).abs() <= 1000) || t.div_euclid(1000) == l.second
            || stored[j].twin && match stored[j].api_ms { Some(at) => (t - at).abs() <= 1000, None => (t.div_euclid(1000) - l.second).abs() <= 1 });
    let mut owner: Vec<Option<usize>> = vec![None; details.len()];
    for strict in [true, false] {
        let free: Vec<usize> = (0..outgoing.len()).filter(|i| !owner.contains(&Some(*i))).collect();
        let open: Vec<usize> = (0..details.len()).filter(|d| owner[*d].is_none()).collect();
        let got = matching(free.len(), open.len(), |i, d| { let (e, (j, l)) = (outgoing[free[i]].1, details[open[d]]); near(e, j, l) && (!strict || l.amount.is(&e.base_amount)) });
        for (i, d) in got.into_iter().enumerate() { if let Some(d) = d { owner[open[d]] = Some(free[i]); } }
    }
    for (d, i) in owner.iter().enumerate() {
        let Some(i) = i else { continue };
        let j = details[d].0;
        held.insert(j);
        check(j)?;
        verdicts[outgoing[*i].0] = Some(Verdict::Skipped);
    }
    // A unit with no outgoing coin (a lone BNB credit) at an API conversion's time no other unit took is that
    // conversion's credit as the file states it.
    let credits: Vec<(usize, &Entry)> = order.iter().copied().filter(|&u| verdicts[u].is_none() && !units[u].iter().any(|e| e.entry_type == 3))
        .flat_map(|u| legs_of(u).into_iter().filter(|e| [2, 11].contains(&e.entry_type) && e.base_currency.as_deref() == Some("BNB")).map(move |e| (u, e))).collect();
    let receipts: Vec<(usize, &Leg)> = (0..stored.len()).filter(|j| stored[*j].api() && !stored[*j].suppressed && !held.contains(j))
        .flat_map(|j| stored[j].legs.iter().filter(|l| l.kind == 2 && l.coin == "BNB").map(move |l| (j, l))).collect();
    for (i, d) in matching(credits.len(), receipts.len(), |i, d| near(credits[i].1, receipts[d].0, receipts[d].1)).into_iter().enumerate() {
        let Some(d) = d else { continue };
        check(receipts[d].0)?;
        verdicts[credits[i].0] = Some(Verdict::Skipped);
    }
    // A unit the API's conversion settled still answers for the stored state it touches (a broken pair refuses).
    for u in (0..units.len()).filter(|&u| statement_of[u].is_none() && verdicts[u].is_some()) {
        let touched: Vec<usize> = (0..stored.len()).filter(|&j| touches(&units[u], &stored[j])).collect();
        for &j in &touched { check(j)?; }
        if touched.iter().any(|&j| stored[j].broken) { return Err(refused("partial existing CSV dust pair")) }
    }
    for (u, rows) in units.iter().enumerate() {
        if verdicts[u].is_some() { continue; }
        let touched: Vec<usize> = (0..stored.len()).filter(|&j| touches(rows, &stored[j])).collect();
        for &j in &touched { check(j)?; }
        if touched.iter().any(|&j| stored[j].broken) { return Err(refused("partial existing CSV dust pair")) }
        // A unit naming a retained API pair's id it is not: an edited export of synced history (rule P6).
        let named = touched.iter().any(|&j| !stored[j].bindings.is_empty() && names(rows, &stored[j]));
        let held = rows.iter().filter_map(|e| e.tx_id.as_deref()).map(|id| crate::venue_ids::known(c, &key.scope, id)).collect::<rusqlite::Result<Vec<_>>>()?.into_iter().any(|k| k);
        let retained = named || touched.iter().any(|&j| stored[j].suppressed) || rows.iter().any(|e| e.tx_id.as_deref().is_some_and(reserved));
        let ids: Vec<&str> = rows.iter().filter_map(|e| e.tx_id.as_deref()).collect();
        let shared = ids.len() != ids.iter().collect::<HashSet<_>>().len();
        verdicts[u] = if retained { Some(Verdict::Warn("")) }
            else if !whole(rows) || !touched.is_empty() || held || shared { Some(Verdict::Warn(DUST_UNIT)) }
            else { None };
    }
    // Two new units the file cannot tell apart, or sharing an id, are the file's statement too (only one could be new).
    let new: Vec<usize> = (0..units.len()).filter(|&u| verdicts[u].is_none()).collect();
    let mut by_content: HashMap<String, Vec<usize>> = HashMap::new();
    let mut by_id: HashMap<&str, Vec<usize>> = HashMap::new();
    for &u in &new {
        let stripped: Vec<Entry> = units[u].iter().map(|e| Entry { tx_id: None, ..(*e).clone() }).collect();
        by_content.entry(content(&stripped.iter().collect::<Vec<_>>())).or_default().push(u);
        for id in units[u].iter().filter_map(|e| e.tx_id.as_deref()) { by_id.entry(id).or_default().push(u); }
    }
    for group in by_content.values().chain(by_id.values()) {
        if group.len() > 1 { for &u in group { verdicts[u] = Some(Verdict::Warn(DUST_UNIT)); } }
    }
    Ok(verdicts.into_iter().map(|v| v.unwrap_or(Verdict::New)).collect())
}

/// A new whole pair (`whole`), its ids kept: today's `dustcsv_a12_v1_` group, whose name gets `,n` while rows the user
/// accepted earlier hold it; any other holder is stored state the file cannot settle.
pub(super) fn insert_new(c: &FencedTransaction<'_>, key: &Key, rows: &[&Entry], origin: &str, used: &mut HashSet<i64>, now: DateTime<Utc>) -> Result<(), SyncError> {
    let out = rows.iter().find(|e| e.entry_type == 3).expect("a whole pair");
    let inn = rows.iter().find(|e| e.entry_type == 2).expect("a whole pair");
    let at = out.transacted_at.expect("a whole pair");
    let tuple = json!([key.user_id, key.exchange_id, out.group_id, out.base_currency, out.base_amount.to_s_f(), inn.base_amount.to_s_f(), at.timestamp_micros()]).to_string();
    let group = free_group(c, key, "dustcsv_a12_v1_", &tuple, true)?;
    for e in rows { let mut e = (*e).clone(); e.group_id = Some(group.as_str().into()); used.insert(insert_from(c, key, &e, Some(origin), now)?); }
    Ok(())
}

/// A unit the user imported past the warning: its rows, ids stripped, origin `binance_accepted`, in one group
/// (`dustacc_a12_v1_`), so its replay is one statement equal to it.
pub(super) fn insert_accepted(c: &FencedTransaction<'_>, key: &Key, rows: &[&Entry], used: &mut HashSet<i64>, now: DateTime<Utc>) -> Result<usize, SyncError> {
    let group = free_group(c, key, "dustacc_a12_v1_", &json!([key.user_id, key.exchange_id, content(rows)]).to_string(), false)?;
    for e in rows {
        let e = Entry { tx_id: None, group_id: Some(group.as_str().into()), ..(*e).clone() };
        used.insert(insert_from(c, key, &e, Some(crate::tracker::import::BINANCE_ACCEPTED), now)?);
    }
    Ok(rows.len())
}

/// `prefix` + the digest of `tuple`, then of `tuple,n` (n = 1..) while that name is held. `strict`: the first name held by
/// a row the user did not accept refuses.
fn free_group(c: &FencedTransaction<'_>, key: &Key, prefix: &str, tuple: &str, strict: bool) -> Result<String, SyncError> {
    let accepted = if crate::tracker::import::origins_ready(c)? {
        format!("EXISTS(SELECT 1 FROM import_row_origins o WHERE o.transaction_id=account_transactions.id AND o.import_kind='{}')", crate::tracker::import::BINANCE_ACCEPTED)
    } else { "0".into() };
    for n in 0..=super::LIMIT {
        let name = format!("{prefix}{}", super::hash(&if n == 0 { tuple.to_string() } else { format!("{tuple},{n}") }));
        let (held, foreign): (i64, i64) = c.query_row(&format!("SELECT count(*), coalesce(sum(NOT {accepted}),0) FROM account_transactions WHERE user_id=?1 AND exchange_id=?2 AND {} AND group_id=?3", mine(key)),
                                                     params![key.user_id, key.exchange_id, name], |r| Ok((r.get(0)?, r.get(1)?)))?;
        if held == 0 { return Ok(name) }
        if strict && foreign > 0 { return Err(refused("CSV group is already occupied")) }
    }
    Err(refused("CSV group is already occupied"))
}

/// #1110 rule N1 (D2 for a non-dust unit the retained-id rules would warn about): the unused accepted rows it is, one to
/// one, ids aside; None when it is not all of them.
pub(super) fn accepted_twin(c: &FencedTransaction<'_>, key: &Key, rows: &[&Entry], used: &HashSet<i64>) -> Result<Option<Vec<i64>>, SyncError> {
    if !crate::tracker::import::origins_ready(c)? { return Ok(None) }
    let mut legs: Vec<(i64, Leg)> = vec![];
    let mut seen = HashSet::new();
    for e in rows {
        let Some(t) = e.transacted_at else { return Ok(None) };
        let (from, to) = (sql_time(t - Duration::seconds(1)), sql_time(t + Duration::seconds(2)));
        let mut q = c.prepare_cached(&format!("SELECT a.id, a.entry_type, a.base_currency, a.base_amount, a.quote_currency, a.quote_amount, a.fee_currency, a.fee_amount, a.transacted_at \
            FROM account_transactions a {BY_TIME} JOIN import_row_origins o ON o.transaction_id=a.id AND o.import_kind=?5 WHERE a.user_id=?1 AND a.exchange_id=?2 AND {} \
            AND a.transacted_at>=?3 AND a.transacted_at<?4", key.scope.rows("a")))?;
        let found = q.query_map(params![key.user_id, key.exchange_id, from, to, crate::tracker::import::BINANCE_ACCEPTED], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?, r.get::<_, f64>(3)?, r.get::<_, Option<String>>(4)?, r.get::<_, Option<f64>>(5)?, r.get::<_, Option<String>>(6)?, r.get::<_, Option<f64>>(7)?, r.get::<_, String>(8)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        for (id, kind, coin, amount, qc, qa, fc, fa, at) in found {
            if used.contains(&id) || !seen.insert(id) { continue }
            let at = crate::codec::parse_time(&at).map_err(|e| SyncError(format!("accepted row time {at}: {e:?}")))?;
            legs.push((id, Leg { kind, coin, amount: Amount::Stored(amount), fee: stored_money(fc, fa, true), quote: (qc, qa.map(Amount::Stored)), group: None, ms: at.timestamp_millis(), api: false, id: None, net: None, second: at.timestamp() }));
        }
    }
    let of = matching(rows.len(), legs.len(), |i, j| leg_is(rows[i], &legs[j].1, true));
    Ok(of.iter().all(Option::is_some).then(|| of.into_iter().flatten().map(|j| legs[j].0).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matching_finds_a_perfect_assignment_whatever_the_first_choice() {
        // Unit 0 fits both, unit 1 only the first: both are assigned.
        let edges = [[true, true], [true, false]];
        assert_eq!(matching(2, 2, |i, j| edges[i][j]), vec![Some(1), Some(0)]);
        assert_eq!(matching(2, 1, |i, j| edges[i][j]), vec![Some(0), None]);
    }
    #[test]
    fn a_stored_double_is_its_own_value_and_its_readback() {
        let stored = Amount::Stored(123456789.12345678);
        assert!(stored.is(&BigDec::parse("123456789.12345678").unwrap()));
        assert!(stored.is(&BigDec::from_f64(123456789.12345678).unwrap()));
        assert!(!stored.is(&BigDec::parse("123456789.1").unwrap()));
    }
}
