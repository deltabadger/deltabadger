//! Tax::Methods::Fifo with AcquisitionFee and ReturnOfCapital, method by method,
//! over the rows Tax::Report hands it, with Report#calculation_options.
//! LIFO and the 4-week rule (A12-4) hang on `take`.
//!
//! Where Rust departs from 2.x, by name:
//! - D-TAX-ASSET-IDENTITY: lots are kept per coin (`Tx::asset`, the coin the symbol means on its venue that day), not
//!   per ticker, so two coins sharing a symbol never take each other's basis.
//! - D-TAX-UNCOVERED: a disposal some unit of which no lot covered is `data_incomplete` and not `cost_basis_complete`,
//!   its uncovered quantity kept for the report's warning block (2.x marks it complete when any lot existed).
//! - D-TAX-LOST: a `lost` row takes its lots in FIFO order with no disposal row (2.x has no branch, and sells the lost
//!   coins again later at their old basis).
//! - D-TAX-COIN-FEE: where spending a coin is a disposal (`crypto_to_crypto_taxable`), every fee paid in a coin is one:
//!   a fee of a row of its own, a fee in a third coin on a trade, and a linked transfer's network fee are each a
//!   disposal of that coin at its value, its basis from the lots, no fee column. Elsewhere their lots go at zero, as 2.x,
//!   and so do a non-taxable swap out-leg's (2.x never took those).
//! - D-TAX-SWAP-FEE: a fee on a swap-in that carries several tranches joins the cost once (2.x weighted it twice, so
//!   two equal tranches carried half of it).
//! - D-TAX-US-SWAP-COST: US, from 2025 (Treas. Reg. 1.1012-1(h)(2)): the cost of a coin-for-coin exchange belongs to the
//!   coin given up; a fee on the in-leg comes off the out-leg's proceeds instead of joining the new coin's basis.
//! - D-TAX-ORPHAN-SWAP: where swaps are not taxable, a swap-in with nothing to carry opens at market value marked assumed.
//! - D-TAX-US-WALLET (`Options::per_venue_from`): from the start of 2025 in the user's zone, lots per account (one per
//!   venue in this app: one key of each type per user and exchange). Before it one pool, as 2.x; at the boundary the
//!   pool as it stands is placed on the venues that hold the units then, the oldest lots to the venue first seen, and the
//!   placement is kept for the report (`allocation`), so no lot an earlier year's report used is used again. A linked
//!   transfer between venues carries its lots; an unlinked withdrawal takes them off the venue.
//! - Austria (`Options::austria`; EStG §§ 27b, 124b Z 384, KryptowährungsVO), each its own name:
//!   - D-TAX-AT-SWAP-1-MARCH-2022: before `regime_from` a swap is a Tausch under § 31 (the coin given is sold at its
//!     value, the coin received bought at it) and fees are costs; from it, § 27b: a swap carries the cost.
//!   - D-TAX-AT-AVERAGE: from `average_from` every store holds its new stock as one lot at the moving average, behind
//!     its old stock (VO § 2 Abs. 1, § 3 Z 2; re-averaged once at the instant, Rz 6178aa); before it FIFO (Rz 6103l).
//!     Every arrival goes through `receive`.
//!   - D-TAX-AT-OLD-SWAP: from `regime_from`, old stock given in a swap enters it at its value, dated at the swap (Rz 6103k).
//!   - D-TAX-AT-FEES: from `regime_from`, a coin paid on a swap leaves the store and its cost stays (Rz 6178ad); a coin
//!     paid for any other service (a third-coin fee, a network fee, linked or not, a fee row) is a disposal (Rz 6178v).
//!   - D-TAX-AT-SALE-FEE: from `regime_from`, a sale fee does not reduce the gain (§ 20 Abs. 2 Z 3 lit. a); it stays shown.
//!   - D-TAX-AT-REWARDS: from `regime_from`, staking rewards and airdrops open at cost zero (§ 27a Abs. 4 Z 5).
use crate::tracker::spellings::Label;
use crate::figures::{at::At, budget, dec::Dec, FiguresError};
use crate::tracker::rows::Kind;
use crate::tracker::walk::Row;
use crate::tracker::{fiat, stable};
use chrono::NaiveDate;
use std::collections::{HashMap, VecDeque};

/// Tax::Methods::Fifo::IMMEDIATE_EXIT, in seconds.
const IMMEDIATE_EXIT: f64 = 24.0 * 3600.0;
/// Fifo::CENTS.
const CENTS: i64 = 2;

/// A row as the engine reads it: the enriched row, whether it leaves for fiat (`fiat_exit?`), and the identity of its
/// base and fee coins (D-TAX-ASSET-IDENTITY).
pub struct Tx { pub row: Row, pub tx_id: Option<String>, pub fiat_exit: bool, pub asset: String, pub fee_asset: Option<String>,
                /// A linked withdrawal's arrival identity when its quantity arrives under another label (`Stored::to_base`).
                pub to_asset: Option<String>,
                /// Whether the row's group has a fiat leg (fiat rows reach no engine).
                pub cash_group: bool }

/// Report#calculation_options for this engine.
#[derive(Default, Clone)]
pub struct Options<'a> {
    pub swaps_taxable: bool,
    pub stablecoin_as_fiat: bool,
    /// `holding_rule`: (acquired_at, disposed_at) → held long.
    pub holding: Option<&'a dyn Fn(At, At) -> bool>,
    pub swap_resets_holding_period: bool,
    /// D-TAX-US-WALLET: the instant lots start being kept per venue.
    pub per_venue_from: Option<At>,
    /// D-TAX-US-SWAP-COST: the instant a swap's cost starts belonging to the coin given up.
    pub swap_cost_to_disposed_from: Option<At>,
    /// Austria's own rules, from the instants they take effect.
    pub austria: Option<Austria>,
    /// D-TAX-BG-AVERAGE: every store holds one lot at the weighted average from the first row (`receive` merges every
    /// arrival into it).
    pub average_all: bool,
    /// D-TAX-BG-DEPOSIT-ZERO, D-TAX-DK-DEPOSIT-ZERO: an unlinked deposit opens at cost 0 (no documented purchase), neither
    /// assumed nor unpriced.
    pub deposit_cost_zero: bool,
    /// D-TAX-DK-PER-PART: a sale gives one row per FIFO part (a lot or its share, an uncovered part its own row).
    pub row_per_lot: bool,
    /// Denmark's mining provenance: lots from mining carry `mined` to their disposal rows.
    pub tag_mining: bool,
    /// D-TAX-DK-STABLECOIN: the instant each coin's units held are recorded (`Fifo::snapshot`).
    pub snapshot_at: Option<At>,
    /// Italy (Circolare 30/E p. 54): lots leave newest first, everywhere they leave (2.x's Lifo overrides the dequeue).
    pub lifo: bool,
    /// D-TAX-IT-FEES: from this instant fees count nowhere: none joins a cost, none comes off a gain, and units paid as an
    /// own-coin fee on an acquisition leave at their share of its cost.
    pub fees_ignored_from: Option<At>,
    /// D-TAX-IT-PRE2023-BASIS: before this instant a swap is an exchange (the coin given sold, the coin received bought at
    /// its value) even where `swaps_taxable` is false.
    pub swaps_taxable_before: Option<At>,
    /// Ireland's s. 581: the 4-week matching (D-TAX-IE-4WEEK) and the loss restriction (D-TAX-IE-RING-FENCE).
    pub ireland: Option<Ireland<'a>>,
    /// D-TAX-LOST-POOLED (SE, GB): lost keys and theft are no disposal; a `lost` row leaves the pool as it is.
    pub lost_kept: bool,
    /// D-TAX-COIN-FEE, acquisitions (SE, GB): a fee paid in the coin received is a cost of the acquisition and a disposal
    /// of those units (the row acquires its gross units).
    pub own_fee_disposed: bool,
    /// D-TAX-GB-SWAP-FEE (CRYPTO22150): a swap's fee goes half to the coin given, half to the coin received (with
    /// `swap_cost_to_disposed_from`, which otherwise moves all of it to the coin given: D-TAX-SE-SWAP-FEE, US).
    pub swap_fee_split: bool,
    /// SE, GB: a fee of a group's row in a coin the group receives is spent after the group's last in-leg (the coin it
    /// is paid in arrives first), and a fee row of the group is the swap's fee.
    pub defer_group_fees: bool,
    /// The United Kingdom's identification (TCGA 1992 ss. 104, 105, 106A): the engine walks twice (`calculate`).
    pub uk: Option<Uk<'a>>,
    /// France's PVCT (CGI art. 150 VH bis III): from this instant `Fifo::pvct` records the acquisition price paid and, before
    /// each cession, the units held.
    pub pvct_from: Option<At>,
}

/// `Options::pvct_from`: what France's formula reads from the walk. `opening` is the cost of the lots held at the instant (l. 220
/// starts from it: § 130); `acquired` the fiat spent on acquisitions since (l. 220's additions, each at its spending before
/// any fee took its units, a third coin's fee value left out: that coin's own cost is already in); `uncertain` whether any of
/// it rests on an assumed or unpriced value (the opening lots, or an acquisition since).
#[derive(Debug, Clone)]
pub struct Pvct { pub opening: Option<Dec>, pub acquired: Dec, pub uncertain: bool, pub points: Vec<Point> }

impl Default for Pvct { fn default() -> Pvct { Pvct { opening: None, acquired: Dec::zero(), uncertain: false, points: vec![] } } }

/// Before one cession (its row's uid): each coin held across every store (identity, symbol, venue of a lot, units), l. 220
/// at that moment and whether it was uncertain then.
#[derive(Debug, Clone)]
pub struct Point { pub uid: usize, pub held: Vec<(String, String, String, Dec)>, pub gross: Dec, pub uncertain: bool }

/// GB: `day(at)` is the taxpayer's calendar day of an instant (the same day, the 30 days after).
#[derive(Clone, Copy)]
pub struct Uk<'a> { pub day: &'a dyn Fn(At) -> NaiveDate }

/// s. 581's windows, on the taxpayer's calendar: `from(at)` the first instant of the 4 weeks before a disposal at `at`
/// (its local date − 28 days, from midnight), `until(at)` the first instant after the 4 weeks after it (its local date + 29
/// days, midnight): day 28 is inside both ways.
#[derive(Clone, Copy)]
pub struct Ireland<'a> { pub from: &'a dyn Fn(At) -> At, pub until: &'a dyn Fn(At) -> At }

/// The order lots leave a store in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    Fifo,
    /// Newest first; the parts come back oldest first (2.x's `unshift`).
    Lifo,
    /// D-TAX-IE-4WEEK (s. 581(1)–(2)): the lots dated from `.0` to `.1` newest first, then the rest oldest first.
    Recent(At, At),
}

/// The instants Austria's rules turn on, in the taxpayer's zone.
#[derive(Clone, Copy, Debug)]
pub struct Austria {
    /// § 124b Z 384 lit. a: acquired from 1 March 2021, new stock; before it, old stock (outside § 27b).
    pub new_stock_from: At,
    /// § 124b Z 384 lit. a: § 27b's rules (swaps no realisation, its fees) apply from 1 March 2022.
    pub regime_from: At,
    /// KryptowährungsVO § 7: the moving average, mandatory for realisations from 1 January 2023.
    pub average_from: At,
}

#[derive(Clone, Debug)]
pub struct Lot { pub amount: Dec, pub cost_per_unit: Dec, pub date: At, pub basis_assumed: bool, pub unpriced: Dec,
                 holding_start: Option<At>, technical_start: Option<At>,
                 /// D-TAX-AT-AVERAGE: more than one acquisition averaged into this lot.
                 pub averaged: bool,
                 /// `Options::tag_mining`: acquired by mining.
                 pub mined: bool,
                 /// D-TAX-IE-RING-FENCE: restricted loss carried by this lot (never part of its cost), and the units it covers.
                 pub fenced: Dec, pub fenced_units: Dec }

#[derive(Clone, Debug)]
struct Tranche { amount: Dec, cost: Dec, date: At, basis_assumed: bool, unpriced: Dec, holding_start: Option<At>,
                 technical_start: Option<At>, weight: Dec, averaged: bool, mined: bool, fenced: Dec, recent: bool }

/// One disposal row (`disposal_row`), `long_held` set where a holding rule split the sale.
#[derive(Clone, Debug)]
pub struct Disposal {
    pub at: At, pub acquired: Option<At>, pub asset: String, pub amount: Dec, pub proceeds: Dec, pub cost_basis: Dec, pub fee: Dec,
    pub gain_loss: Dec, pub holding_days: i64, pub complete: bool, pub incomplete: bool, pub tx_id: Option<String>,
    pub exchange: String, pub long_held: Option<bool>,
    /// D-TAX-UNCOVERED: the units of this row no lot covered.
    pub uncovered: Dec,
    /// D-TAX-AT-AVERAGE: some of it came from an averaged lot.
    pub averaged: bool,
    /// `Options::tag_mining`: some of it came from a mined lot (with `row_per_lot`, all of it).
    pub mined: bool,
    /// The row it disposes of (`Row::uid`): the rows of one disposal share it.
    pub source: usize,
    /// D-TAX-IE-4WEEK: some part was matched with an acquisition of the 4 weeks before.
    pub recent: bool,
    /// D-TAX-IE-RING-FENCE: the part of this row's loss restricted by a reacquisition within 4 weeks after it.
    pub restricted: Dec,
    /// D-TAX-IE-RING-FENCE: restricted losses this row's parts used (each up to its own gain), and what they could not.
    pub released: Dec, pub unusable: Dec,
    /// The instant it takes effect: its own, or the walk's clock for a row walked out of time order (a CFEE after its fills).
    pub effective: At,
    /// GB's identification (`same_day`, `bed_and_breakfast`, `section104`: 2.x's values); None elsewhere.
    pub rule: Option<&'static str>,
    /// The coin's identity (`Tx::asset`), which `asset` spells as its symbol.
    pub asset_id: String,
}

/// D-TAX-IE-RING-FENCE: a loss waiting for a reacquisition: the store, the window (after the disposal, before `until`),
/// the units still to cover, the loss per unit, and the row.
struct Fence { key: Key, after: At, until: At, units: Dec, per_unit: Dec, loss_left: Dec, row: usize }

/// D-TAX-US-WALLET: one lot as placed at the boundary (`venue` None: held on no synced venue).
#[derive(Clone, Debug)]
pub struct Placed { pub venue: Option<String>, pub symbol: String, pub amount: Dec, pub cost: Dec, pub acquired: At }

type Key = (Option<String>, String);
/// A group's in-legs, out-legs, whether it has a cash leg, and its fee rows.
type SwapLegs<'r> = (Vec<&'r Row>, Vec<&'r Row>, bool, Vec<&'r Row>);
/// A fee waiting for its group's last in-leg (`Options::defer_group_fees`): a fee row, a coin fee of a row (its amount),
/// an own-coin acquisition fee; each by the row's index.
enum Deferred { Row(usize), Fee(usize, Dec), Own(usize) }
type Group = (String, String);
/// D-TAX-SWAP-FEE-EXHAUSTED, Austria: an exhausted leg waiting for its swap's pool: (uid, basis, assumed).
type Held = (usize, Dec, bool);
struct InGroup { shares: HashMap<usize, Dec>, basis_assumed: bool }
struct OutGroup { weights: HashMap<usize, Dec>, value: Dec }

/// What one disposal sells: which coin (its identity and its symbol), how much, for what, and whether its value is known.
struct Sale<'s> { asset: &'s str, symbol: &'s str, amount: Dec, proceeds: Dec, fee: Dec, price_missing: bool }

pub struct Fifo<'a> {
    o: Options<'a>,
    lots: HashMap<Key, VecDeque<Lot>>,
    in_groups: HashMap<Group, InGroup>,
    out_groups: HashMap<Group, OutGroup>,
    transferred: HashMap<Group, Vec<Tranche>>,
    /// D-TAX-US-SWAP-COST: the in-legs whose fee moved, and what each out-leg's proceeds bear of it.
    moved_in: HashMap<usize, Dec>,
    moved_out: HashMap<usize, Dec>,
    per_venue: bool,
    /// D-TAX-AT-AVERAGE: past `average_from`.
    averaging: bool,
    /// D-TAX-US-WALLET, before the boundary: what each venue holds of each coin, in the order first touched.
    held: Vec<((String, String), Dec)>,
    symbols: HashMap<String, String>,
    /// The venue of each coin's first row (its identity's venue where lots are not kept per venue).
    venues: HashMap<String, String>,
    /// wallet (`wallet`) → its venue.
    wallets: HashMap<String, String>,
    pub disposals: Vec<Disposal>,
    /// `excess_roc_rows`, as indexes into the rows.
    pub excess_roc_rows: Vec<usize>,
    pub excess_roc: Dec,
    /// Basis that left the lots with no disposal row: fees in kind, transfer fees, lost coins, coins off a venue.
    pub consumed: Dec,
    /// D-TAX-SWAP-FEE-EXHAUSTED: swap-ins whose own-coin fee took every unit received, with the basis they could not
    /// carry (row uid, cost); listed by the report, never a loss.
    pub exhausted: Vec<(usize, Dec)>,
    /// Austria: an exhausted leg's basis waiting for a same-coin leg of its swap, by (group, coin): (uid, basis, assumed).
    held_back: HashMap<(Group, String), Vec<Held>>,
    /// D-TAX-US-WALLET: the lots as placed at the boundary, and whether the placement was a choice (a coin held on more
    /// than one venue, or off every synced one).
    pub allocation: Vec<Placed>,
    pub allocation_chosen: bool,
    /// D-TAX-DK-STABLECOIN: each coin's units held at `Options::snapshot_at`, by symbol.
    pub snapshot: Option<Vec<(String, Dec)>>,
    fences: Vec<Fence>,
    /// The row being walked (its index in the rows).
    index: usize,
    /// `Options::defer_group_fees`: per group, the assets its in-legs receive and the uid of its last in-leg; the groups
    /// whose last in-leg was walked; the fees waiting for it.
    group_in: HashMap<Group, (std::collections::HashSet<String>, usize)>,
    flushed: std::collections::HashSet<Group>,
    deferred: Vec<(Group, Deferred)>,
    /// D-TAX-GB-SWAP-FEE: the part of a swap's fee each in-leg's cost bears (a fee row's, an out-leg's).
    added_in: HashMap<usize, Dec>,
    /// The latest instant walked: a row walked out of time order (an Alpaca CFEE after its day's fills) takes effect then.
    clock: At,
    /// `Options::uk`: the walk's events and, in walk 2, the identification it applies.
    uk: UkWalk,
    /// D-TAX-GB-UNSUPPORTED-ACTION: a stock event (a split, a return of capital) dated within a matched pair's days, as
    /// (row index, the pair's disposal day).
    pub unsupported: Vec<(usize, NaiveDate)>,
    /// `Options::pvct_from`.
    pub pvct: Pvct,
}

fn sum<'a>(it: impl Iterator<Item = &'a Dec>) -> Result<Dec, FiguresError> {
    let mut t = Dec::zero();
    for v in it { t = (&t + v)?; }
    Ok(t)
}
fn unit(cost: &Dec, amount: &Dec) -> Result<Dec, FiguresError> { Ok(if amount.is_positive() { cost.div(amount)? } else { Dec::zero() }) }
fn max0(v: Dec) -> Dec { if v.is_negative() { Dec::zero() } else { v } }
fn present(s: Option<&str>) -> bool { s.is_some_and(|s| !s.trim().is_empty()) }

impl<'a> Fifo<'a> {
    pub fn new(o: Options<'a>) -> Fifo<'a> {
        Fifo { o, lots: HashMap::new(), in_groups: HashMap::new(), out_groups: HashMap::new(), transferred: HashMap::new(),
               moved_in: HashMap::new(), moved_out: HashMap::new(), per_venue: false, averaging: false, held: vec![], symbols: HashMap::new(), venues: HashMap::new(), wallets: HashMap::new(), disposals: vec![],
               excess_roc_rows: vec![], excess_roc: Dec::zero(), consumed: Dec::zero(), exhausted: vec![], held_back: HashMap::new(), allocation: vec![], allocation_chosen: false, snapshot: None, fences: vec![], clock: At(i64::MIN),
               index: 0, group_in: HashMap::new(), flushed: Default::default(), deferred: vec![], added_in: HashMap::new(),
               uk: UkWalk::default(), unsupported: vec![], pvct: Pvct::default() }
    }

    /// The lots left standing, per (venue, coin).
    pub fn lots(&self) -> impl Iterator<Item = (&Key, &VecDeque<Lot>)> { self.lots.iter() }

    fn key(&self, venue: &str, asset: &str) -> Key { (self.per_venue.then(|| venue.to_string()), asset.to_string()) }
    fn store(&mut self, venue: &str, asset: &str) -> &mut VecDeque<Lot> { let k = self.key(venue, asset); self.lots.entry(k).or_default() }

    /// Whether a swap at `at` is a disposal: where the law says so, and in Austria before § 27b (a Tausch under § 31).
    fn swaps_taxable_at(&self, at: At) -> bool {
        self.o.swaps_taxable || self.o.austria.is_some_and(|a| at.0 < a.regime_from.0) || self.o.swaps_taxable_before.is_some_and(|b| at.0 < b.0)
    }
    /// D-TAX-IT-FEES.
    fn fees_ignored(&self, at: At) -> bool { self.o.fees_ignored_from.is_some_and(|f| at.0 >= f.0) }
    /// The order every lot leaves in, but a disposal's under s. 581.
    fn order(&self) -> Order { if self.o.lifo { Order::Lifo } else { Order::Fifo } }
    /// Whether Austria's § 27b is in force at `at`.
    fn austrian(&self, at: At) -> bool { self.o.austria.is_some_and(|a| at.0 >= a.regime_from.0) }
    /// D-TAX-COIN-FEE, D-TAX-AT-FEES: whether a coin paid for a service (not on a non-taxable swap) is a disposal.
    fn coin_fees_disposed(&self, at: At) -> bool { self.swaps_taxable_at(at) || self.austrian(at) }
    /// D-TAX-AT-SALE-FEE: whether a sale's fee comes off its gain.
    fn fee_deducted(&self, at: At) -> bool { !self.austrian(at) && !self.fees_ignored(at) }

    /// D-TAX-AT-AVERAGE: every arrival. Averaging, new stock joins the store's one averaged lot (last), old stock goes
    /// ahead of it in date order; otherwise the lot queues.
    fn receive(&mut self, k: Key, lot: Lot) -> Result<(), FiguresError> {
        if self.o.average_all {
            // D-TAX-BG-AVERAGE: the weighted average of every unit held (ЗДДФЛ чл. 33 ал. 4).
            let lots = self.lots.entry(k).or_default();
            match lots.back_mut() { Some(average) => *average = merge(average, lot)?, None => lots.push_back(lot) }
            return Ok(());
        }
        let new_from = self.o.austria.filter(|_| self.averaging).map(|a| a.new_stock_from);
        let lots = self.lots.entry(k).or_default();
        match new_from {
            Some(from) if lot.date.0 >= from.0 => match lots.back_mut().filter(|l| l.date.0 >= from.0) {
                Some(average) => *average = merge(average, lot)?,
                None => lots.push_back(lot),
            },
            Some(_) => { let at = lots.iter().position(|l| l.date.0 > lot.date.0).unwrap_or(lots.len()); lots.insert(at, lot); }
            None => lots.push_back(lot),
        }
        Ok(())
    }

    /// D-TAX-AT-AVERAGE at `average_from`: each store's new stock left is averaged once, total cost over units (Rz 6178aa).
    fn reaverage(&mut self, new_from: At) -> Result<(), FiguresError> {
        self.averaging = true;
        for lots in self.lots.values_mut() {
            let (old, new): (Vec<Lot>, Vec<Lot>) = lots.drain(..).partition(|l| l.date.0 < new_from.0);
            lots.extend(old);
            let mut new = new.into_iter();
            let Some(mut average) = new.next() else { continue };
            for l in new { average = merge(&average, l)?; }
            lots.push_back(average);
        }
        Ok(())
    }

    /// D-TAX-AT-FEES: units paid as a swap's fee leave the store and their cost stays in it (Rz 6178ad), on its first
    /// new-stock lot (an old unit's cost is outside the tax and goes); with no such lot it goes.
    fn shed(&mut self, k: &Key, amount: &Dec, new_from: At) -> Result<(), FiguresError> {
        let lots = self.lots.entry(k.clone()).or_default();
        let (taken, _) = take(lots, amount, Order::Fifo)?;
        let (mut kept, mut gone) = (Dec::zero(), Dec::zero());
        for l in &taken {
            let cost = (&l.amount * &l.cost_per_unit)?;
            if l.date.0 < new_from.0 { gone = (&gone + &cost)?; } else { kept = (&kept + &cost)?; }
        }
        match lots.iter_mut().find(|l| l.date.0 >= new_from.0 && l.amount.is_positive()) {
            Some(l) => l.cost_per_unit = (&(&l.amount * &l.cost_per_unit)? + &kept)?.div(&l.amount)?,
            None => gone = (&gone + &kept)?,
        }
        self.consumed = (&self.consumed + &gone)?;
        Ok(())
    }

    /// `calculate(transactions, **options)`. GB walks twice: walk 1 records the events, `identify` matches them, and this
    /// engine's walk applies the identification (its events asserted the same).
    pub fn calculate(&mut self, txs: &[Tx]) -> Result<(), FiguresError> {
        if self.o.uk.is_some() && self.uk.ident.is_none() {
            let mut first = Fifo::new(self.o.clone());
            first.walk(txs)?;
            self.uk.ident = Some(identify(std::mem::take(&mut first.uk.events))?);
        }
        self.walk(txs)?;
        if self.uk.ident.is_some() { self.resolve()?; }
        Ok(())
    }

    fn walk(&mut self, txs: &[Tx]) -> Result<(), FiguresError> {
        for tx in txs {
            self.symbols.entry(tx.asset.clone()).or_insert_with(|| tx.row.base.to_string());
            self.venues.entry(tx.asset.clone()).or_insert_with(|| tx.row.exchange.clone());
            // Each wallet's venue, for what the report names (`allocation`, the PVCT holdings).
            self.wallets.entry(wallet(&tx.row)).or_insert_with(|| tx.row.exchange.clone());
            if let (Some(a), Some(v)) = (tx.row.to_account, &tx.row.to_exchange) { self.wallets.entry(a.to_string()).or_insert_with(|| v.clone()); }
            if let (Some(a), Some(s)) = (&tx.fee_asset, &tx.row.fee_currency) { self.symbols.entry(a.clone()).or_insert_with(|| s.to_string()); }
        }
        if !self.o.swaps_taxable {
            self.in_groups = self.build_in_groups(txs)?;
            self.out_groups = self.build_out_groups(txs)?;
        }
        self.move_swap_costs(txs)?;
        self.group_ins(txs);
        for (index, tx) in txs.iter().enumerate() {
            budget::check()?;
            if tx.row.at.0 > self.clock.0 { self.clock = tx.row.at; }
            if let Some(a) = self.o.austria.filter(|a| !self.averaging && tx.row.at.0 >= a.average_from.0) { self.reaverage(a.new_stock_from)?; }
            if self.o.snapshot_at.is_some_and(|s| self.snapshot.is_none() && tx.row.at.0 >= s.0) { self.take_snapshot()?; }
            if self.o.pvct_from.is_some_and(|f| self.pvct.opening.is_none() && tx.row.at.0 >= f.0) { self.open_pvct()?; }
            if self.o.pvct_from.is_some_and(|f| tx.row.at.0 >= f.0) { self.pvct_spent(tx)?; }
            self.enter_row(tx)?;
            self.walk_row(tx, index)?;
            // SE, GB: a group's fees in a coin it receives, once its last in-leg is walked.
            if let Some(k) = group_key(&tx.row).filter(|k| self.group_in.get(k).is_some_and(|g| g.1 == tx.row.uid)) { self.flush(txs, &k)?; }
        }
        let open: Vec<Group> = self.deferred.iter().map(|(k, _)| k.clone()).collect();
        for k in open { self.flush(txs, &k)?; }
        if self.o.per_venue_from.is_some() && !self.per_venue { self.place()?; }
        // Austria: a basis no leg of its swap took is listed after all.
        let mut held: Vec<Held> = self.held_back.drain().flat_map(|(_, v)| v).collect();
        held.sort_by_key(|h| h.0);
        for (uid, basis, _) in held { self.list_exhausted(uid, basis)?; }
        if self.o.snapshot_at.is_some() && self.snapshot.is_none() { self.take_snapshot()?; }
        if self.o.pvct_from.is_some() && self.pvct.opening.is_none() { self.open_pvct()?; }
        Ok(())
    }

    /// `Options::pvct_from` reached: the cost of every lot held, and whether any is assumed or unpriced.
    fn open_pvct(&mut self) -> Result<(), FiguresError> {
        let mut cost = Dec::zero();
        for l in self.lots.values().flatten() {
            cost = (&cost + &(&l.amount * &l.cost_per_unit)?)?;
            if l.amount.is_positive() && (l.basis_assumed || l.unpriced.is_positive()) { self.pvct.uncertain = true; }
        }
        self.pvct.opening = Some(cost);
        Ok(())
    }

    /// The fiat a row spends on an acquisition (l. 220): an income row or a purchase at its value plus a fiat fee; a swap-in at
    /// the cash its group spent plus a fiat fee; an unlinked deposit at its cost (0 where `deposit_cost_zero`). A coin-for-coin
    /// swap and a linked deposit spend nothing; a fee in a third coin is not spending (that coin's cost is already counted).
    fn pvct_spent(&mut self, tx: &Tx) -> Result<(), FiguresError> {
        let r = &tx.row;
        if r.base.is_fiat() { return Ok(()); }
        let fiat_fee = if r.fee_currency.as_ref().map(Label::as_str).is_none_or(|f| f.trim().is_empty() || fiat(f)) { r.fee_fiat_value.clone() } else { Dec::zero() };
        let (spent, priced) = match r.kind {
            Kind::Buy | Kind::StakingReward | Kind::LendingInterest | Kind::Airdrop | Kind::Mining | Kind::OtherIncome => ((&r.fiat_value + &fiat_fee)?, !value_missing(r)),
            Kind::Deposit if !r.linked => (if self.o.deposit_cost_zero { Dec::zero() } else { r.fiat_value.clone() }, self.o.deposit_cost_zero),
            Kind::SwapIn if !self.swaps_taxable_at(r.at) => match self.swap_cash_cost(r)? {
                (true, cash) => ((&cash + &fiat_fee)?, true),
                // r5 item 2: a fiat leg in its group whose value was lost (a missing rate): the spending is unknown.
                _ if tx.cash_group => (Dec::zero(), false),
                _ => return Ok(()),
            },
            // r5 item 2: the same for a swap-out that left for fiat but lost its quote: a cession this walk cannot see.
            Kind::SwapOut if tx.cash_group && !self.fiat_disposal(r) && !self.swaps_taxable_at(r.at) => (Dec::zero(), false),
            _ => return Ok(()),
        };
        if !priced || r.price_missing && spent.is_positive() { self.pvct.uncertain = true; }
        self.pvct.acquired = (&self.pvct.acquired + &spent)?;
        Ok(())
    }

    /// Before a cession from `Options::pvct_from`: the units held of every coin (the coin sold included), l. 220 and its state.
    fn pvct_point(&mut self, uid: usize) -> Result<(), FiguresError> {
        let mut held: Vec<(String, String, String, Dec)> = vec![];
        for ((venue, asset), lots) in &self.lots {
            let units = sum(lots.iter().map(|l| &l.amount))?;
            if !units.is_positive() { continue; }
            let symbol = self.symbols.get(asset).cloned().unwrap_or_else(|| asset.clone());
            match held.iter_mut().find(|(a, ..)| a == asset) {
                Some((.., u)) => *u = (&*u + &units)?,
                None => held.push((asset.clone(), symbol, venue.as_ref().map(|w| self.wallets.get(w).cloned().unwrap_or_else(|| w.clone())).or_else(|| self.venues.get(asset).cloned()).unwrap_or_default(), units)),
            }
        }
        held.sort_by(|a, b| a.0.cmp(&b.0));
        let gross = (&self.pvct.opening.clone().unwrap_or_else(Dec::zero) + &self.pvct.acquired)?;
        self.pvct.points.push(Point { uid, held, gross, uncertain: self.pvct.uncertain });
        Ok(())
    }

    /// One row of the walk (`calculate`'s case statement).
    fn walk_row(&mut self, tx: &Tx, index: usize) -> Result<(), FiguresError> {
        self.index = index;
        let r = &tx.row;
        let (asset, amount, fiat_value) = (tx.asset.as_str(), &r.amount, &r.fiat_value);
        match r.kind {
            Kind::Buy | Kind::StakingReward | Kind::LendingInterest | Kind::Airdrop | Kind::Mining | Kind::OtherIncome => {
                let (lot_amount, lot_cost) = self.apply_acquisition_fee(tx, amount, fiat_value)?;
                // D-TAX-AT-REWARDS: staking and airdrops cost nothing (§ 27b Abs. 2, § 27a Abs. 4 Z 5).
                let zero = matches!(r.kind, Kind::StakingReward | Kind::Airdrop) && self.austrian(r.at);
                let lot = Lot { cost_per_unit: if zero { Dec::zero() } else { unit(&lot_cost, &lot_amount)? }, date: r.at, basis_assumed: r.price_missing && !zero,
                                unpriced: if value_missing(r) && !zero { lot_amount.clone() } else { Dec::zero() }, amount: lot_amount,
                                holding_start: None, technical_start: None, averaged: false, mined: self.o.tag_mining && r.kind == Kind::Mining,
                                fenced: Dec::zero(), fenced_units: Dec::zero() };
                let k = self.key(&wallet(r), asset);
                // D-TAX-IE-RING-FENCE: a purchase is a reacquisition (income is not: this report's reading).
                let mut lot = lot;
                if r.kind == Kind::Buy { self.fence_fill(&k, &mut lot)?; }
                self.acquire(tx, k, lot)?;
                self.own_fee(tx)?;
            }
            Kind::Deposit => {
                if r.linked {
                    // D-TAX-FR-NETWORK-FEE (r4 item 2): a fee attached to a linked deposit leaves its coin's units (no cession here);
                    // elsewhere as before (moving it would restate every other report's figures: a later slice's question).
                    if self.o.pvct_from.is_some() {
                        if let Some(fee) = r.fee_amount.clone().filter(Dec::is_positive) {
                            let symbol = r.fee_currency.as_ref().map(Label::as_str).unwrap_or_default().to_string();
                            let asset = if symbol == r.base.as_str() { tx.asset.clone() } else { tx.fee_asset.clone().unwrap_or_else(|| symbol.clone()) };
                            self.consume_fee_in_kind(&wallet(r), &symbol, &asset, &fee)?;
                        }
                    }
                    return Ok(());
                }
                let (lot_amount, lot_cost) = self.apply_acquisition_fee(tx, amount, fiat_value)?;
                // D-TAX-DK-DEPOSIT-ZERO (and BG's): with no documented purchase the cost is 0, a fact, not an assumption.
                let zero = self.o.deposit_cost_zero;
                let lot = Lot { cost_per_unit: if zero { Dec::zero() } else { unit(&lot_cost, &lot_amount)? }, date: r.at, basis_assumed: !zero,
                                unpriced: if value_missing(r) && !zero { lot_amount.clone() } else { Dec::zero() }, amount: lot_amount,
                                holding_start: None, technical_start: None, averaged: false, mined: false, fenced: Dec::zero(), fenced_units: Dec::zero() };
                let k = self.key(&wallet(r), asset);
                self.receive(k, lot)?;
                // D-TAX-COIN-FEE (SE, GB): its own-coin fee, spent on the way in, is a disposal.
                self.own_fee(tx)?;
            }
            Kind::SwapIn => {
                if self.non_taxable_stablecoin_swap(r.base.as_str()) { return Ok(()); }
                self.add_swap_in_lot(tx)?;
            }
            Kind::SwapOut => {
                if self.non_taxable_stablecoin_swap(r.base.as_str()) { return Ok(()); }
                if !self.swaps_taxable_at(r.at) && !self.fiat_disposal(r) { self.transfer_swap_out(tx)?; }
                else { self.sell(tx)?; }
            }
            Kind::Sell => self.sell(tx)?,
            Kind::Adjustment => { self.stock_event(tx, index); let at = r.at; let lots = self.store(&wallet(r), asset); apply_split(lots, amount, at)?; }
            Kind::ReturnOfCapital => {
                self.stock_event(tx, index);
                let lots = self.key(&wallet(r), asset);
                let excess = reduce_lot_basis(self.lots.entry(lots).or_default(), r)?;
                self.excess_roc = (&self.excess_roc + &excess)?;
                if excess.is_positive() { self.excess_roc_rows.push(index); }
            }
            // The swap's fee in a coin it receives waits for that coin.
            Kind::Fee if self.waits(r, asset).is_some() => {
                let k = self.waits(r, asset).expect("a group");
                self.deferred.push((k, Deferred::Row(index)));
            }
            // D-TAX-COIN-FEE, D-TAX-AT-FEES.
            Kind::Fee if self.coin_fees_disposed(r.at) && !r.base.is_fiat() && amount.is_positive() => {
                let sale = Sale { asset, symbol: r.base.as_str(), amount: amount.clone(), proceeds: fiat_value.clone(), fee: r.fee_fiat_value.clone(),
                                  price_missing: r.price_missing };
                self.dispose(tx, sale, true)?;
            }
            Kind::Fee => self.consume_fee_in_kind(&wallet(r), r.base.as_str(), asset, amount)?,
            Kind::Withdrawal => self.withdraw(tx)?,
            // D-TAX-LOST.
            // D-TAX-LOST-POOLED: no disposal, and the pool keeps the coins.
            Kind::Lost if self.o.lost_kept => {}
            Kind::Lost => { let k = self.key(&wallet(r), asset); self.dequeue_cost(&k, amount)?; }
            // withholding_tax and unsupported_activity change no holding.
            _ => {}
        }
        Ok(())
    }

    /// `Options::defer_group_fees`: each group's in-leg assets and its last in-leg, in walk order.
    fn group_ins(&mut self, txs: &[Tx]) {
        if !self.o.defer_group_fees { return; }
        for t in txs.iter().filter(|t| t.row.kind.in_leg()) {
            let Some(k) = group_key(&t.row) else { continue };
            let g = self.group_in.entry(k).or_insert_with(|| (Default::default(), t.row.uid));
            g.0.insert(t.asset.clone());
            g.1 = t.row.uid;
        }
    }

    /// The group a fee of `r` in `asset` waits for: the asset is one the group receives and its last in-leg is not walked.
    fn waits(&self, r: &Row, asset: &str) -> Option<Group> {
        let k = group_key(r)?;
        (!self.flushed.contains(&k) && self.group_in.get(&k).is_some_and(|g| g.0.contains(asset))).then_some(k)
    }

    /// The fees waiting for group `k`, in their order.
    fn flush(&mut self, txs: &[Tx], k: &Group) -> Result<(), FiguresError> {
        self.flushed.insert(k.clone());
        let (now, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.deferred).into_iter().partition(|(g, _)| g == k);
        self.deferred = rest;
        let index = self.index;
        for (_, d) in now {
            match d {
                Deferred::Row(i) => self.walk_row(&txs[i], i)?,
                Deferred::Fee(i, fee) => { self.index = i; self.spend_fee_coin(&txs[i], &fee)?; }
                Deferred::Own(i) => { self.index = i; self.own_fee(&txs[i])?; }
            }
        }
        self.index = index;
        Ok(())
    }

    /// D-TAX-COIN-FEE, acquisitions: the units of an own-coin fee, received with the row, disposed of at their value.
    fn own_fee(&mut self, tx: &Tx) -> Result<(), FiguresError> {
        let r = &tx.row;
        if !self.o.own_fee_disposed || r.fee_currency.as_ref().map(Label::as_str) != Some(r.base.as_str()) { return Ok(()); }
        let Some(fee) = r.fee_amount.clone().filter(Dec::is_positive) else { return Ok(()) };
        if let Some(k) = self.waits(r, &tx.asset) { self.deferred.push((k, Deferred::Own(self.index))); return Ok(()); }
        let sale = Sale { asset: &tx.asset, symbol: r.base.as_str(), amount: fee, proceeds: own_fee_value(r)?, fee: Dec::zero(), price_missing: r.fee_missing };
        self.dispose(tx, sale, false)
    }

    /// D-TAX-DK-STABLECOIN: the units of each coin held now, across every store, by symbol.
    fn take_snapshot(&mut self) -> Result<(), FiguresError> {
        let mut held: Vec<(String, Dec)> = vec![];
        for ((_, asset), lots) in &self.lots {
            let symbol = self.symbols.get(asset).cloned().unwrap_or_else(|| asset.clone());
            let units = sum(lots.iter().map(|l| &l.amount))?;
            match held.iter_mut().find(|(s, _)| *s == symbol) { Some((_, u)) => *u = (&*u + &units)?, None => held.push((symbol, units)) }
        }
        held.sort_by(|a, b| a.0.cmp(&b.0));
        self.snapshot = Some(held);
        Ok(())
    }

    /// D-TAX-US-SWAP-COST: per group of coin legs only (a swap, or a coin-for-stablecoin trade booked as buy and sell)
    /// from the instant, the in-legs' fees come off the out-legs' proceeds, shared by the out-legs' worth (evenly where
    /// one is unpriced), the last taking what is left. A fee in the received coin is valued at what those units were
    /// worth, and the net units keep only the rest of the value as their basis.
    fn move_swap_costs(&mut self, txs: &[Tx]) -> Result<(), FiguresError> {
        let Some(from) = self.o.swap_cost_to_disposed_from.filter(|_| self.o.swaps_taxable) else { return Ok(()) };
        // The share of a fee the coin given bears: all of it (US, SE), half (GB, CRYPTO22150).
        let half = Dec::strict("0.5").map_err(|_| FiguresError::Data("0.5".into()))?;
        let given = if self.o.swap_fee_split { half } else { Dec::one() };
        let kept = (&Dec::one() - &given)?;
        let mut groups: HashMap<Group, SwapLegs> = HashMap::new();
        for t in txs.iter().filter(|t| t.row.at.0 >= from.0) {
            let r = &t.row;
            let Some(k) = group_key(r) else { continue };
            let g = groups.entry(k).or_default();
            // A fiat fee row of the group (SE, GB keep them) is the swap's fee, not a cash leg.
            if t.cash_group || (r.base.is_fiat() && r.kind != Kind::Fee) { g.2 = true; }
            if r.kind.in_leg() { g.0.push(r); } else if r.kind.out_leg() { g.1.push(r); }
            // A fee row of the group is the swap's fee (SE, GB).
            else if r.kind == Kind::Fee && self.o.defer_group_fees && r.fiat_value.is_positive() { g.3.push(r); }
        }
        for (ins, outs, cash, fee_rows) in groups.values() {
            if outs.is_empty() || *cash { continue; }
            let mut moving: Vec<(usize, Dec)> = vec![];
            for r in ins {
                let in_base = r.fee_currency.as_ref().map(Label::as_str) == Some(r.base.as_str());
                let value = match (&r.fee_amount, in_base) {
                    (Some(fee), true) if fee.is_positive() && self.o.own_fee_disposed => own_fee_value(r)?,
                    (Some(fee), true) if fee.is_positive() && r.amount.is_positive() => (&r.fiat_value * fee)?.div(&r.amount)?,
                    (_, false) => r.fee_fiat_value.clone(),
                    _ => Dec::zero(),
                };
                if value.is_positive() { moving.push((r.uid, (&value * &given)?)); }
            }
            // The coin given's share of the fee rows; the coin received's share of them and of the out-legs' own fees.
            let mut to_out = Dec::zero();
            let mut to_in = Dec::zero();
            for r in fee_rows { to_out = (&to_out + &(&r.fiat_value * &given)?)?; to_in = (&to_in + &(&r.fiat_value * &kept)?)?; }
            let mut off_out: Vec<(usize, Dec)> = vec![];
            if self.o.swap_fee_split {
                for r in outs.iter().filter(|r| r.fee_fiat_value.is_positive()) {
                    let part = (&r.fee_fiat_value * &kept)?;
                    to_in = (&to_in + &part)?;
                    off_out.push((r.uid, part));
                }
            }
            let total = (&sum(moving.iter().map(|(_, v)| v))? + &to_out)?;
            if total.is_positive() {
                let values: Vec<Dec> = outs.iter().map(|r| r.fiat_value.clone()).collect();
                let shares = allocate_shares(&if values.iter().any(Dec::is_zero) { vec![Dec::one(); outs.len()] } else { values })?;
                for (r, share) in outs.iter().zip(shares) { self.moved_out.insert(r.uid, (&total * &share)?); }
            }
            for (uid, part) in off_out {
                let m = self.moved_out.get(&uid).cloned().unwrap_or_else(Dec::zero);
                self.moved_out.insert(uid, (&m - &part)?);
            }
            if to_in.is_positive() && !ins.is_empty() {
                let values: Vec<Dec> = ins.iter().map(|r| r.fiat_value.clone()).collect();
                let shares = allocate_shares(&if values.iter().any(Dec::is_zero) { vec![Dec::one(); ins.len()] } else { values })?;
                for (r, share) in ins.iter().zip(shares) { self.added_in.insert(r.uid, (&to_in * &share)?); }
            }
            self.moved_in.extend(moving);
        }
        Ok(())
    }

    /// `enter_row`, D-TAX-US-WALLET: before the boundary, what each venue holds; at it, the pool placed on the venues.
    fn enter_row(&mut self, tx: &Tx) -> Result<(), FiguresError> {
        let Some(from) = self.o.per_venue_from else { return Ok(()) };
        if self.per_venue { return Ok(()); }
        if tx.row.at.0 < from.0 {
            for (venue, symbol, delta) in crate::tracker::walk::located_moves(&by_wallet(&tx.row))? {
                let Some(venue) = venue else { continue };
                let asset = if symbol == tx.row.base { tx.asset.clone() } else if tx.row.fee_currency.as_ref().map(Label::as_str) == Some(symbol.as_str()) {
                    tx.fee_asset.clone().unwrap_or_else(|| symbol.to_string()) } else { symbol.to_string() };
                let k = (venue, asset);
                match self.held.iter_mut().find(|(h, _)| *h == k) {
                    Some((_, q)) => *q = (&*q + &delta)?,
                    None => self.held.push((k, delta)),
                }
            }
            return Ok(());
        }
        self.place()
    }

    /// D-TAX-US-WALLET: the pool placed on the venues holding the units (at the first row from the boundary, or at the
    /// end of a history that stops before it).
    fn place(&mut self) -> Result<(), FiguresError> {
        self.per_venue = true;
        let mut pooled: Vec<(Key, VecDeque<Lot>)> = self.lots.drain().filter(|(_, l)| !l.is_empty()).collect();
        pooled.sort_by(|a, b| a.0.1.cmp(&b.0.1));
        for ((_, asset), mut lots) in pooled {
            let symbol = self.symbols.get(&asset).cloned().unwrap_or_else(|| asset.clone());
            let holders: Vec<(String, Dec)> = self.held.iter().filter(|((_, a), q)| *a == asset && q.is_positive()).map(|((v, _), q)| (v.clone(), q.clone())).collect();
            if holders.len() > 1 { self.allocation_chosen = true; }
            for (venue, quantity) in holders {
                let (taken, _) = take(&mut lots, &quantity, Order::Fifo)?;
                for l in &taken {
                    self.allocation.push(Placed { venue: Some(self.wallets.get(&venue).cloned().unwrap_or_else(|| venue.clone())), symbol: symbol.clone(), amount: l.amount.clone(), cost: (&l.amount * &l.cost_per_unit)?, acquired: l.date });
                }
                self.lots.entry((Some(venue), asset.clone())).or_default().extend(taken);
            }
            // What is left is held off every synced venue (an unlinked withdrawal's coins): out of the synced lots, listed.
            for l in &lots {
                self.allocation_chosen = true;
                let cost = (&l.amount * &l.cost_per_unit)?;
                self.consumed = (&self.consumed + &cost)?;
                self.allocation.push(Placed { venue: None, symbol: symbol.clone(), amount: l.amount.clone(), cost, acquired: l.date });
            }
        }
        Ok(())
    }

    /// `:withdrawal`: a linked one sheds its network fee (D-TAX-COIN-FEE: as a disposal where spending a coin is one); per
    /// venue (D-TAX-US-WALLET), a linked one to another venue carries what arrived there, an unlinked one takes its coins
    /// off the venue.
    fn withdraw(&mut self, tx: &Tx) -> Result<(), FiguresError> {
        let r = &tx.row;
        if r.linked {
            let fee = r.transfer_fee.clone().filter(Dec::is_positive);
            if let Some(fee) = &fee {
                if self.coin_fees_disposed(r.at) {
                    // The withdrawal's value is read without warnings (a transfer needs no price): an unpriced one is flagged here.
                    let proceeds = if r.amount.is_positive() { (&r.fiat_value * fee)?.div(&r.amount)? } else { Dec::zero() };
                    let sale = Sale { asset: &tx.asset, symbol: r.base.as_str(), amount: fee.clone(), proceeds, fee: Dec::zero(), price_missing: r.fiat_value.is_zero() };
                    self.dispose(tx, sale, false)?;
                } else {
                    let k = self.key(&wallet(r), &tx.asset);
                    self.dequeue_cost(&k, fee)?;
                }
            }
            let to = r.to_account.filter(|t| *t != r.account).map(|t| t.to_string());
            // Delisted coins (Codex r2): a valid link into another label (unidentified units at two accounts) moves its lots
            // under the arrival identity, per wallet or pooled, keeping their dates and basis.
            let arrive = tx.to_asset.clone().filter(|a| *a != tx.asset);
            let to = to.filter(|_| self.per_venue);
            if to.is_some() || arrive.is_some() {
                let moved = match &fee { Some(f) => (&r.amount - f)?, None => r.amount.clone() };
                let k = self.key(&wallet(r), &tx.asset);
                let order = self.order();
                let (taken, _) = take(self.lots.entry(k).or_default(), &moved, order)?;
                let asset = arrive.unwrap_or_else(|| tx.asset.clone());
                let dest = match to { Some(to) => (Some(to), asset), None => self.key(&wallet(r), &asset) };
                for l in taken { self.receive(dest.clone(), l)?; }
                self.lots.entry(dest).or_default().make_contiguous().sort_by_key(|l| l.date.0);
            }
        } else {
            // D-TAX-COIN-FEE: an unlinked withdrawal's fee in its own coin is inside its amount (`walk::quantity_moves`) and
            // was spent, not moved: it leaves the lots as the fee it is, the rest as the withdrawal. 2.x kept it.
            let mut amount = r.amount.clone();
            if let Some(fee) = r.fee_amount.as_ref().filter(|f| f.is_positive() && r.fee_currency.as_ref().map(Label::as_str) == Some(r.base.as_str())) {
                self.spend_fee_coin(tx, fee)?;
                amount = max0((&amount - fee)?);
            }
            if self.per_venue {
                let k = self.key(&wallet(r), &tx.asset);
                self.dequeue_cost(&k, &amount)?;
            }
        }
        // D-TAX-COIN-FEE: a fee in another coin on any withdrawal leaves that coin's lots (2.x never took it).
        if let Some(fee) = r.fee_amount.as_ref().filter(|f| f.is_positive()).filter(|_| crypto_fee_asset(r) && r.fee_currency.as_ref().map(Label::as_str) != Some(r.base.as_str())) {
            self.spend_fee_coin(tx, fee)?;
        }
        Ok(())
    }

    // --- AcquisitionFee ---------------------------------------------------------------------------------------------

    /// `apply_acquisition_fee`: the quantity acquired and its cost, after the fee (D-TAX-US-SWAP-COST: a moved fee adds
    /// nothing to the cost).
    fn apply_acquisition_fee(&mut self, tx: &Tx, amount: &Dec, fiat_value: &Dec) -> Result<(Dec, Dec), FiguresError> {
        let r = &tx.row;
        let moved = self.moved_in.get(&r.uid);
        // D-TAX-GB-SWAP-FEE: the part of the swap's other fees this leg's cost bears.
        let added = self.added_in.get(&r.uid).cloned().unwrap_or_else(Dec::zero);
        let fiat_value = &(fiat_value + &added)?;
        if present(r.fee_currency.as_ref().map(Label::as_str)) && r.fee_currency.as_ref().map(Label::as_str) == Some(r.base.as_str()) {
            let Some(fee) = &r.fee_amount else { return Ok((amount.clone(), fiat_value.clone())) };
            // D-TAX-COIN-FEE, acquisitions: the gross units at the value plus the fee's (less what the swap moved off);
            // `own_fee` then disposes of the fee's units.
            if self.o.own_fee_disposed && fee.is_positive() {
                // A deposit's fee is no cost of an acquisition (the deposit is coins brought in): the gross units at their value.
                if r.kind == Kind::Deposit { return Ok((amount.clone(), fiat_value.clone())); }
                let cost = (&(fiat_value + &own_fee_value(r)?)? - &moved.cloned().unwrap_or_else(Dec::zero))?;
                return Ok((amount.clone(), max0(cost)));
            }
            let cost = match moved { Some(value) => max0((fiat_value - value)?), None => fiat_value.clone() };
            let net = max0((amount - fee)?);
            if self.fees_ignored(r.at) && amount.is_positive() {
                // D-TAX-IT-FEES: the fee's units leave at their share of the cost; the rest stays the units' cost.
                let kept = (&cost * &net)?.div(amount)?;
                self.consumed = (&self.consumed + &(&cost - &kept)?)?;
                return Ok((net, kept));
            }
            return Ok((net, cost));
        }
        // A moved fee (D-TAX-US-SWAP-COST, D-TAX-SE-SWAP-FEE: all of it; D-TAX-GB-SWAP-FEE: half) adds only its rest.
        let fee_cost = if self.fees_ignored(r.at) { Dec::zero() } else { match moved { Some(m) => max0((&r.fee_fiat_value - m)?), None => r.fee_fiat_value.clone() } };
        if let Some(fee) = r.fee_amount.as_ref().filter(|f| f.is_positive()) {
            if crypto_fee_asset(r) { self.spend_fee_coin(tx, fee)?; }
        }
        Ok((amount.clone(), (fiat_value + &fee_cost)?))
    }

    /// `consume_disposal_fee`. D-TAX-COIN-FEE: a fee in the coin sold leaves on top of the amount sold (the ledger's
    /// convention, `walk::quantity_moves`); 2.x left those units in the lots.
    fn consume_disposal_fee(&mut self, tx: &Tx) -> Result<(), FiguresError> {
        let r = &tx.row;
        let Some(fee) = r.fee_amount.as_ref().filter(|f| f.is_positive()) else { return Ok(()) };
        if r.fee_currency.as_ref().map(Label::as_str) == Some(r.base.as_str()) {
            // A stablecoin that reached the engine is a coin here (a stablecoin that is cash never does).
            if r.kind.out_leg() && !r.base.is_fiat() { return self.spend_fee_coin(tx, fee); }
            return Ok(());
        }
        if !crypto_fee_asset(r) { return Ok(()); }
        self.spend_fee_coin(tx, fee)
    }

    /// `consume_fee_asset`: a fee paid in a third coin leaves that coin's lots; D-TAX-COIN-FEE: as a disposal at the fee's
    /// value where spending a coin is one (its value missing when the row's only missing price is its fee's).
    fn spend_fee_coin(&mut self, tx: &Tx, fee: &Dec) -> Result<(), FiguresError> {
        let r = &tx.row;
        let (symbol, asset) = (r.fee_currency.as_ref().map(Label::as_str).unwrap_or_default().to_string(), tx.fee_asset.clone().unwrap_or_else(|| r.fee_currency.as_ref().map(Label::as_str).unwrap_or_default().to_string()));
        if let Some(k) = self.waits(r, &asset) { self.deferred.push((k, Deferred::Fee(self.index, fee.clone()))); return Ok(()); }
        let swap_leg = matches!(r.kind, Kind::SwapIn | Kind::SwapOut) && !self.swaps_taxable_at(r.at);
        if !swap_leg && self.coin_fees_disposed(r.at) {
            let sale = Sale { asset: &asset, symbol: &symbol, amount: fee.clone(), proceeds: r.fee_fiat_value.clone(), fee: Dec::zero(),
                              price_missing: r.fee_missing };
            return self.dispose(tx, sale, false);
        }
        let k = self.key(&wallet(r), &asset);
        // D-TAX-AT-FEES: a swap's fee in a coin is no realisation and its cost stays (§ 27b Abs. 3, Rz 6178ad).
        if let Some(a) = self.o.austria.filter(|_| swap_leg && self.austrian(r.at)) { return self.shed(&k, fee, a.new_stock_from); }
        self.dequeue_cost(&k, fee)
    }

    // --- Fifo -------------------------------------------------------------------------------------------------------

    /// `consume_fee_in_kind`.
    fn consume_fee_in_kind(&mut self, venue: &str, symbol: &str, asset: &str, amount: &Dec) -> Result<(), FiguresError> {
        if fiat(symbol) || !amount.is_positive() { return Ok(()); }
        let k = self.key(venue, asset);
        if self.lots.get(&k).is_none_or(VecDeque::is_empty) { return Ok(()); }
        self.dequeue_cost(&k, amount)
    }

    /// `record_disposal` of the row's own coin; its fee as 2.x takes it, plus any swap cost moved onto it.
    fn sell(&mut self, tx: &Tx) -> Result<(), FiguresError> {
        let r = &tx.row;
        if self.o.pvct_from.is_some_and(|f| r.at.0 >= f.0) { self.pvct_point(r.uid)?; }
        let fee = match self.moved_out.get(&r.uid) { Some(m) => (&r.fee_fiat_value + m)?, None => r.fee_fiat_value.clone() };
        let sale = Sale { asset: &tx.asset, symbol: r.base.as_str(), amount: r.amount.clone(), proceeds: r.fiat_value.clone(), fee, price_missing: r.price_missing };
        self.dispose(tx, sale, true)
    }

    /// `record_disposal`: the lots taken, then (for the row's own sale) its fee coin spent, then the rows.
    fn dispose(&mut self, tx: &Tx, sale: Sale, own: bool) -> Result<(), FiguresError> {
        if let Some(uk) = self.o.uk {
            let day = (uk.day)(tx.row.at);
            self.uk.record(false, tx.row.uid, sale.asset, day, &sale.amount);
            if self.uk.ident.is_some() { return self.dispose_uk(tx, sale, own, day); }
        }
        let k = self.key(&wallet(&tx.row), sale.asset);
        // D-TAX-IE-4WEEK: the acquisitions of the 4 weeks before first, newest first. A row walked out of time order (a CFEE
        // after its day's fills) takes effect when walked: the fills it pays for come before it.
        let effective = self.clock;
        let order = match self.o.ireland { Some(ie) => Order::Recent((ie.from)(effective), effective), None => self.order() };
        let lots = self.lots.entry(k.clone()).or_default();
        let has_lots = !lots.is_empty();
        let (tranches, _) = dequeue_tranches(lots, &sale.amount, order)?;
        if own { self.consume_disposal_fee(tx)?; }
        if self.o.holding.is_some() { return self.dispose_by_term(tx, &sale, tranches, has_lots); }
        if self.o.row_per_lot { return self.dispose_per_lot(tx, &sale, tranches, has_lots); }
        let uncovered = max0((&sale.amount - &sum(tranches.iter().map(|t| &t.amount))?)?);
        let mut row = self.disposal_row(tx, &sale, &sale.amount, &sale.proceeds, &sale.fee, &tranches, has_lots, uncovered)?;
        if let Some(ie) = self.o.ireland {
            // D-TAX-IE-RING-FENCE: each part's restricted loss is used up to that part's own gain.
            for t in tranches.iter().filter(|t| t.fenced.is_positive()) {
                let part = |v: &Dec| -> Result<Dec, FiguresError> { if sale.amount.is_positive() { Ok((v * &t.amount)?.div(&sale.amount)?) } else { Ok(Dec::zero()) } };
                let gain = max0((&(&part(&sale.proceeds)? - &t.cost)? - &part(&sale.fee)?)?);
                let used = if gain < t.fenced { gain } else { t.fenced.clone() };
                row.unusable = (&row.unusable + &(&t.fenced - &used)?)?;
                row.released = (&row.released + &used)?;
            }
            self.disposals.push(row);
            let row = self.disposals.len() - 1;
            let d = &self.disposals[row];
            // s. 581(3): the disposal's own loss waits for a reacquisition within 4 weeks after it.
            // A residue below a cent (a USD conversion's last digits) is no loss.
            if d.gain_loss.round(CENTS)?.is_negative() && d.amount.is_positive() {
                let loss = (&Dec::zero() - &d.gain_loss)?;
                let fence = Fence { key: k, after: effective, until: (ie.until)(effective), units: d.amount.clone(), per_unit: loss.div(&d.amount)?, loss_left: loss, row };
                self.fences.push(fence);
            }
            return Ok(());
        }
        self.disposals.push(row);
        Ok(())
    }

    /// D-TAX-IE-RING-FENCE: a reacquisition of `k` covers the open losses, the oldest first.
    fn fence_fill(&mut self, k: &Key, lot: &mut Lot) -> Result<(), FiguresError> {
        if self.o.ireland.is_none() { return Ok(()); }
        for n in 0..self.fences.len() { if self.fences[n].key == *k { self.fill_one(n, lot)?; } }
        Ok(())
    }

    fn fill_one(&mut self, n: usize, lot: &mut Lot) -> Result<(), FiguresError> {
        let f = &mut self.fences[n];
        // Walked after the loss, so a purchase at the same instant is after it too.
        if !f.units.is_positive() || lot.date.0 < f.after.0 || lot.date.0 >= f.until.0 { return Ok(()); }
        let free = max0((&lot.amount - &lot.fenced_units)?);
        let q = if f.units < free { f.units.clone() } else { free };
        if !q.is_positive() { return Ok(()); }
        // The last units take the loss that is left, so a whole restriction is the whole loss to the cent.
        let loss = if q == f.units { f.loss_left.clone() } else { (&q * &f.per_unit)? };
        f.loss_left = (&f.loss_left - &loss)?;
        f.units = (&f.units - &q)?;
        lot.fenced = (&lot.fenced + &loss)?;
        lot.fenced_units = (&lot.fenced_units + &q)?;
        let d = &mut self.disposals[f.row];
        d.restricted = (&d.restricted + &loss)?;
        Ok(())
    }

    /// `record_disposal_by_term`: one row per term, first met first; uncovered units go with the short side.
    fn dispose_by_term(&mut self, tx: &Tx, sale: &Sale, tranches: Vec<Tranche>, has_lots: bool) -> Result<(), FiguresError> {
        let rule = self.o.holding.expect("a holding rule");
        let at = tx.row.at;
        let mut groups: Vec<(bool, Vec<Tranche>)> = vec![];
        for t in tranches {
            let long = rule(self.holding_ref(&t, tx), at);
            match groups.iter_mut().find(|(g, _)| *g == long) { Some((_, g)) => g.push(t), None => groups.push((long, vec![t])) }
        }
        let mut taken = Dec::zero();
        for (_, g) in &groups { taken = (&taken + &sum(g.iter().map(|t| &t.amount))?)?; }
        let uncovered = (&sale.amount - &taken)?;
        if (uncovered.is_positive() || groups.is_empty()) && !groups.iter().any(|(l, _)| !l) { groups.push((false, vec![])); }
        let mut rows = vec![];
        for (long, group) in &groups {
            let mut group_amount = sum(group.iter().map(|t| &t.amount))?;
            if !long { group_amount = (&group_amount + &uncovered)?; }
            let proceeds = (&sale.proceeds * &group_amount)?.div(&sale.amount)?;
            let group_fee = (&sale.fee * &group_amount)?.div(&sale.amount)?;
            let short_uncovered = if *long { Dec::zero() } else { max0(uncovered.clone()) };
            let mut row = self.disposal_row(tx, sale, &group_amount, &proceeds, &group_fee, group, has_lots, short_uncovered)?;
            row.long_held = Some(*long);
            rows.push(row);
        }
        if rows.len() > 1 { settle_in_cents(&mut rows, &sale.proceeds, &sale.fee, self.fee_deducted(at))?; }
        self.disposals.extend(rows);
        Ok(())
    }

    /// D-TAX-DK-PER-PART: one row per FIFO part, then the uncovered part (no acquisition date); proceeds and fee by
    /// quantity share; every row reconciles in cents (proceeds, cost and fee each to the cent, the last part taking the
    /// rounded rest of each, the last covered part the cost's; the gain from the three).
    fn dispose_per_lot(&mut self, tx: &Tx, sale: &Sale, tranches: Vec<Tranche>, has_lots: bool) -> Result<(), FiguresError> {
        let taken = sum(tranches.iter().map(|t| &t.amount))?;
        let uncovered = max0((&sale.amount - &taken)?);
        let mut parts: Vec<(Dec, Vec<Tranche>)> = tranches.into_iter().map(|t| (t.amount.clone(), vec![t])).collect();
        if uncovered.is_positive() || parts.is_empty() { parts.push((uncovered.clone(), vec![])); }
        let share = |v: &Dec, amount: &Dec| -> Result<Dec, FiguresError> {
            if sale.amount.is_positive() { Ok((v * amount)?.div(&sale.amount)?) } else { Ok(v.clone()) }
        };
        let mut rows = vec![];
        for (amount, part) in &parts {
            let row = self.disposal_row(tx, sale, amount, &share(&sale.proceeds, amount)?, &share(&sale.fee, amount)?, part, has_lots,
                                            if part.is_empty() { uncovered.clone() } else { Dec::zero() })?;
            rows.push(row);
        }
        settle_per_part(&mut rows, self.fee_deducted(tx.row.at))?;
        self.disposals.extend(rows);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn disposal_row(&self, tx: &Tx, sale: &Sale, amount: &Dec, proceeds: &Dec, fee: &Dec, tranches: &[Tranche], has_lots: bool, uncovered: Dec) -> Result<Disposal, FiguresError> {
        let r = &tx.row;
        // 2.x's Lifo dates a disposal at its newest part (`latest_date`).
        let acquired = if self.o.lifo { tranches.last() } else { tranches.first() }.map(|t| self.holding_ref(t, tx));
        let cost_basis = sum(tranches.iter().map(|t| &t.cost))?;
        let basis_assumed = tranches.iter().any(|t| t.basis_assumed);
        // ((transacted_at - holding_ref_date) / 1.day).to_i: a Float of seconds, truncated.
        let holding_days = acquired.map_or(0, |a| (r.at.minus(a) / 86_400.0) as i64);
        Ok(Disposal {
            at: r.at, acquired, asset: sale.symbol.to_string(), amount: amount.clone(), proceeds: proceeds.clone(), cost_basis: cost_basis.clone(),
            fee: fee.clone(), gain_loss: if self.fee_deducted(r.at) { (&(proceeds - &cost_basis)? - fee)? } else { (proceeds - &cost_basis)? }, holding_days,
            // D-TAX-UNCOVERED: complete only when every unit had a lot.
            complete: has_lots && !uncovered.is_positive(),
            // `data_incomplete?`, and D-TAX-UNCOVERED.
            incomplete: sale.price_missing || basis_assumed || !has_lots || uncovered.is_positive(),
            tx_id: tx.tx_id.clone(), exchange: r.exchange.clone(), long_held: None, uncovered, averaged: tranches.iter().any(|t| t.averaged), source: r.uid,
            mined: tranches.iter().any(|t| t.mined), recent: tranches.iter().any(|t| t.recent),
            restricted: Dec::zero(), released: Dec::zero(), unusable: Dec::zero(), effective: if self.clock.0 > r.at.0 { self.clock } else { r.at }, rule: None,
            asset_id: sale.asset.to_string(),
        })
    }

    /// `holding_ref`.
    fn holding_ref(&self, t: &Tranche, tx: &Tx) -> At {
        if self.immediate_fiat_exit(t, tx) { if let Some(s) = t.technical_start { return s; } }
        t.holding_start.unwrap_or(t.date)
    }

    /// `immediate_fiat_exit?`: within 24 hours of the swap, by the clock, for fiat.
    fn immediate_fiat_exit(&self, t: &Tranche, tx: &Tx) -> bool {
        let (Some(_), Some(start)) = (t.technical_start, t.holding_start) else { return false };
        tx.fiat_exit && tx.row.at.minus(start) <= IMMEDIATE_EXIT
    }

    fn add_swap_in_lot(&mut self, tx: &Tx) -> Result<(), FiguresError> {
        let r = &tx.row;
        if self.swaps_taxable_at(r.at) {
            // D-TAX-AT-SWAP-1-MARCH-2022: an Austrian Tausch before § 27b acquires at the value of what was given (§ 6 Z 14),
            // the out-legs' worth by this leg's share; elsewhere, and with no out-leg priced, its own value.
            let given = self.o.austria.and_then(|_| group_key(r)).map(|k| self.swap_out_value(Some(&k))).filter(Dec::is_positive);
            // A fiat top-up in the group is part of what was given.
            let value = match given { Some(v) => (&(&v * &self.swap_in_share(r).0)? + &self.swap_cash_cost(r)?.1)?, None => r.fiat_value.clone() };
            let (lot_amount, lot_cost) = self.apply_acquisition_fee(tx, &r.amount, &value)?;
            let mut lot = Lot { cost_per_unit: unit(&lot_cost, &lot_amount)?, date: r.at, basis_assumed: r.price_missing,
                            unpriced: if value_missing(r) { lot_amount.clone() } else { Dec::zero() }, amount: lot_amount,
                            holding_start: None, technical_start: None, averaged: false, mined: false, fenced: Dec::zero(), fenced_units: Dec::zero() };
            let k = self.key(&wallet(r), &tx.asset);
            self.fence_fill(&k, &mut lot)?;
            self.acquire(tx, k, lot)?;
            return self.own_fee(tx);
        }
        self.add_non_taxable_swap_in_lots(tx)
    }

    /// `add_non_taxable_swap_in_lots`: the chain across a group of any shape.
    fn add_non_taxable_swap_in_lots(&mut self, tx: &Tx) -> Result<(), FiguresError> {
        let r = &tx.row;
        let key = group_key(r);
        let tranches: Vec<Tranche> = key.as_ref().and_then(|k| self.transferred.get(k)).cloned().unwrap_or_default();
        let (cash_present, cash) = self.swap_cash_cost(r)?;
        let (lot_amount, paid) = self.apply_acquisition_fee(tx, &r.amount, &cash)?;
        // D-TAX-AT-FEES: a crypto↔crypto swap's costs are ignored (§ 27b Abs. 3), a fee in fiat too; a group that spent fiat
        // is a purchase, whose fee is part of the cost (Rz 6178y). A stablecoin's leg (cash to the enrichment, cost 0) is not.
        let fee_cost = if self.austrian(r.at) && !cash.is_positive() { Dec::zero() } else { (&paid - &cash)? };
        let (share, share_assumed) = self.swap_in_share(r);
        let assumed = r.price_missing || share_assumed;
        if tranches.is_empty() && !cash_present {
            // D-TAX-IT-DEPOSIT-ZERO: with no documented cost the cost is zero (art. 68 c. 9-bis), as an unlinked deposit's.
            if self.o.deposit_cost_zero { return self.open_swap_lot(tx, lot_amount, Dec::zero(), r.at, false, None, Dec::zero()); }
            // D-TAX-ORPHAN-SWAP: nothing to carry; market value is an assumption, and says so.
            let unpriced = if value_missing(r) { lot_amount.clone() } else { Dec::zero() };
            let cpu = unit(&(&r.fiat_value + &fee_cost)?, &lot_amount)?;
            return self.open_swap_lot(tx, lot_amount, cpu, r.at, true, None, unpriced);
        }
        let mut transferred_cost = (&sum(tranches.iter().map(|t| &t.cost))? * &share)?;
        // D-TAX-IT-FEES: units paid as this leg's own-coin fee leave at their share of the carried basis.
        let kept = if self.fees_ignored(r.at) && r.amount.is_positive() && lot_amount < r.amount && lot_amount.is_positive() {
            Some(lot_amount.div(&r.amount)?) } else { None };
        if let Some(f) = &kept {
            let after = (&transferred_cost * f)?;
            self.consumed = (&self.consumed + &(&transferred_cost - &after)?)?;
            transferred_cost = after;
        }
        if !lot_amount.is_positive() {
            let assumed = assumed || tranches.iter().any(|t| t.basis_assumed);
            return self.exhaust(tx, (&(&transferred_cost + &cash)? + &fee_cost)?, assumed);
        }
        let coin_value = (&self.swap_out_value(key.as_ref()) * &share)?;
        let cash_amount = cash_lot_amount(&lot_amount, &cash, &coin_value, &transferred_cost, &tranches)?;
        let rest = (&lot_amount - &cash_amount)?;
        let total_weight = sum(tranches.iter().map(|t| &t.weight))?;
        let mut allocated = Dec::zero();
        for (i, t) in tranches.iter().enumerate() {
            let tranche_amount = if i == tranches.len() - 1 { (&rest - &allocated)? } else { (&rest * &t.weight)?.div(&total_weight)? };
            allocated = (&allocated + &tranche_amount)?;
            if !tranche_amount.is_positive() { continue; }
            let mut carried = (&(&t.cost * &share)? * &total_weight)?.div(&t.weight)?;
            if let Some(f) = &kept { carried = (&carried * f)?; }
            // D-TAX-SWAP-FEE: the lot gets weight/total of `cost`, so the fee joins whole here (2.x weighted it again).
            let cost = (&carried + &fee_cost)?;
            let unpriced = if t.amount.is_positive() { (&tranche_amount * &t.unpriced)?.div(&t.amount)? } else { Dec::zero() };
            let cpu = cost.div(&rest)?;
            // Under LIFO the coin received is the newest acquisition of it, dated at the swap (its cost carried).
            let date = if self.o.lifo { r.at } else { t.date };
            self.open_swap_lot(tx, tranche_amount, cpu, date, t.basis_assumed || assumed, t.holding_start.filter(|_| !self.o.lifo), unpriced)?;
        }
        if cash_amount.is_positive() {
            let mut scale = if tranches.is_empty() { fee_cost.clone() } else if coin_value.is_positive() { coin_value.clone() } else { transferred_cost.clone() };
            // D-TAX-SWAP-FEE: when no tranche took any units, the fee joins the cash lot (2.x dropped it).
            if !tranches.is_empty() && !rest.is_positive() { scale = (&scale + &fee_cost)?; }
            let cpu = unit(&(&cash + &scale)?, &lot_amount)?;
            let lot_assumed = assumed || (rest.is_zero() && tranches.iter().any(|t| t.basis_assumed));
            self.open_swap_lot(tx, cash_amount, cpu, r.at, lot_assumed, None, Dec::zero())?;
        }
        // A tranche can predate everything already held, and the lots are read in order.
        self.store(&wallet(r), &tx.asset).make_contiguous().sort_by_key(|l| l.date.0);
        // D-TAX-SWAP-FEE-EXHAUSTED, Austria: a same-coin leg of this swap that came first and was all fee joins this pool.
        for (_, basis, assumed) in key.and_then(|k| self.held_back.remove(&(k, tx.asset.clone()))).unwrap_or_default() { self.retain(tx, &basis, assumed)?; }
        Ok(())
    }

    /// D-TAX-SWAP-FEE-EXHAUSTED: the fee took every unit received, so no lot carries `basis`. Austria: the fee's units left
    /// the pool and their cost stays in it (Rz 6178ad), on the wallet's first new-stock lot of the coin, as `shed`; with
    /// none, and elsewhere, it is listed (no authority makes it a loss) and accounted for as consumed.
    /// In Austria a same-coin leg of the same swap still to come keeps it (`held_back`, either order gives one pool).
    fn exhaust(&mut self, tx: &Tx, basis: Dec, assumed: bool) -> Result<(), FiguresError> {
        let r = &tx.row;
        if self.austrian(r.at) {
            if self.retain(tx, &basis, assumed)? { return Ok(()); }
            if let Some(k) = group_key(r) {
                self.held_back.entry((k, tx.asset.clone())).or_default().push((r.uid, basis, assumed));
                return Ok(());
            }
        }
        self.list_exhausted(r.uid, basis)
    }

    /// Austria: `basis` onto the wallet's first new-stock lot of the coin, keeping its assumption; false with none.
    fn retain(&mut self, tx: &Tx, basis: &Dec, assumed: bool) -> Result<bool, FiguresError> {
        let Some(from) = self.o.austria.map(|a| a.new_stock_from) else { return Ok(false) };
        let k = self.key(&wallet(&tx.row), &tx.asset);
        let Some(l) = self.lots.entry(k).or_default().iter_mut().find(|l| l.date.0 >= from.0 && l.amount.is_positive()) else { return Ok(false) };
        l.cost_per_unit = (&(&l.amount * &l.cost_per_unit)? + basis)?.div(&l.amount)?;
        l.basis_assumed |= assumed;
        Ok(true)
    }

    fn list_exhausted(&mut self, uid: usize, basis: Dec) -> Result<(), FiguresError> {
        self.consumed = (&self.consumed + &basis)?;
        self.exhausted.push((uid, basis));
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn open_swap_lot(&mut self, tx: &Tx, amount: Dec, cost_per_unit: Dec, date: At, basis_assumed: bool, holding_start: Option<At>, unpriced: Dec) -> Result<(), FiguresError> {
        let r = &tx.row;
        let mut lot = Lot { amount, cost_per_unit, date, basis_assumed, unpriced, holding_start: None, technical_start: None, averaged: false, mined: false,
                            fenced: Dec::zero(), fenced_units: Dec::zero() };
        if self.o.swap_resets_holding_period {
            lot.holding_start = Some(r.at);
            let held_since = holding_start.unwrap_or(date);
            if self.technical_stablecoin_swap(r, held_since) { lot.technical_start = Some(held_since); }
        } else if holding_start.is_some() {
            lot.holding_start = holding_start;
        }
        let k = self.key(&wallet(r), &tx.asset);
        self.receive(k, lot)
    }

    /// `technical_stablecoin_swap?`.
    fn technical_stablecoin_swap(&self, r: &Row, held_since: At) -> bool {
        r.base.is_stable() && self.o.holding.is_some_and(|rule| rule(held_since, r.at))
    }

    /// `transfer_swap_out`: the lots an out-leg took handed to its group as tranches, weighted by the leg's worth.
    fn transfer_swap_out(&mut self, tx: &Tx) -> Result<(), FiguresError> {
        let r = &tx.row;
        let k = self.key(&wallet(r), &tx.asset);
        let order = self.order();
        let (mut tranches, held) = dequeue_tranches(self.lots.entry(k).or_default(), &r.amount, order)?;
        // D-TAX-COIN-FEE: the leg's fee in a coin leaves its lots too (2.x left those units to be sold again).
        self.consume_disposal_fee(tx)?;
        let Some(key) = group_key(r) else {
            // An out-leg with no group: its basis goes nowhere (listed by the report as an unmatched swap).
            self.consumed = (&self.consumed + &sum(tranches.iter().map(|t| &t.cost))?)?;
            return Ok(());
        };
        if !self.in_groups.contains_key(&key) {
            // A group with no leg coming in: the basis goes nowhere (listed by the report as an unmatched swap).
            self.consumed = (&self.consumed + &sum(tranches.iter().map(|t| &t.cost))?)?;
            return Ok(());
        }
        // D-TAX-AT-OLD-SWAP: old stock enters the swap at the value of the units given, dated at the swap (Rz 6103k Bsp. 2).
        if let Some(a) = self.o.austria.filter(|_| self.austrian(r.at)) {
            for t in tranches.iter_mut().filter(|t| t.date.0 < a.new_stock_from.0) {
                self.consumed = (&self.consumed + &t.cost)?;
                t.cost = if r.amount.is_positive() { (&r.fiat_value * &t.amount)?.div(&r.amount)? } else { Dec::zero() };
                (t.date, t.basis_assumed, t.holding_start) = (r.at, r.price_missing, None);
                t.unpriced = if value_missing(r) { t.amount.clone() } else { Dec::zero() };
            }
        }
        let covered = if held < r.amount { held } else { r.amount.clone() };
        let uncovered = (&r.amount - &covered)?;
        if uncovered.is_positive() {
            tranches.push(Tranche { amount: uncovered.clone(), cost: Dec::zero(), date: r.at, basis_assumed: true, unpriced: uncovered,
                                    holding_start: None, technical_start: None, weight: Dec::zero(), averaged: false, mined: false,
                                    fenced: Dec::zero(), recent: false });
        }
        let weight = self.out_groups.get(&key).and_then(|g| g.weights.get(&r.uid)).cloned()
            .ok_or_else(|| FiguresError::Data("a swap out-leg outside its group".into()))?;
        let handed = sum(tranches.iter().map(|t| &t.amount))?;
        for t in &mut tranches { t.weight = (&weight * &t.amount)?.div(&handed)?; }
        self.transferred.entry(key).or_default().extend(tranches);
        Ok(())
    }
    /// `build_swap_in_groups`.
    fn build_in_groups(&self, txs: &[Tx]) -> Result<HashMap<Group, InGroup>, FiguresError> {
        let mut out = HashMap::new();
        for (key, rows) in self.group_legs(txs, Kind::SwapIn) {
            let first = &rows[0].base;
            let one_asset = rows.iter().all(|r| r.base == *first);
            let weights: Vec<Dec> = rows.iter().map(|r| if one_asset { r.amount.clone() } else { r.fiat_value.clone() }).collect();
            let equal = weights.iter().any(Dec::is_zero);
            let shares = allocate_shares(&if equal { vec![Dec::one(); rows.len()] } else { weights })?;
            out.insert(key, InGroup { shares: rows.iter().map(|r| r.uid).zip(shares).collect(), basis_assumed: equal });
        }
        Ok(out)
    }

    /// `build_swap_out_groups`.
    fn build_out_groups(&self, txs: &[Tx]) -> Result<HashMap<Group, OutGroup>, FiguresError> {
        let mut out = HashMap::new();
        for (key, rows) in self.group_legs(txs, Kind::SwapOut) {
            let values: Vec<Dec> = rows.iter().map(|r| r.fiat_value.clone()).collect();
            let value = sum(values.iter())?;
            let weights = if values.iter().any(Dec::is_zero) { vec![Dec::one(); rows.len()] } else { values };
            out.insert(key, OutGroup { weights: rows.iter().map(|r| r.uid).zip(weights).collect(), value });
        }
        Ok(out)
    }

    /// `group_legs`.
    fn group_legs<'t>(&self, txs: &'t [Tx], kind: Kind) -> Vec<(Group, Vec<&'t Row>)> {
        let mut groups: Vec<(Group, Vec<&Row>)> = vec![];
        let mut index: HashMap<Group, usize> = HashMap::new();
        for r in txs.iter().map(|t| &t.row) {
            if r.kind != kind || self.non_taxable_stablecoin_swap(r.base.as_str()) { continue; }
            if kind == Kind::SwapOut && self.fiat_disposal(r) { continue; }
            let Some(key) = group_key(r) else { continue };
            match index.get(&key) {
                Some(&i) => groups[i].1.push(r),
                None => { index.insert(key.clone(), groups.len()); groups.push((key, vec![r])); }
            }
        }
        groups
    }

    fn swap_in_share(&self, r: &Row) -> (Dec, bool) {
        match group_key(r).and_then(|k| self.in_groups.get(&k)) {
            Some(g) => (g.shares.get(&r.uid).cloned().unwrap_or_else(Dec::one), g.basis_assumed),
            None => (Dec::one(), false),
        }
    }

    fn swap_out_value(&self, key: Option<&Group>) -> Dec { key.and_then(|k| self.out_groups.get(k)).map_or_else(Dec::zero, |g| g.value.clone()) }

    /// `swap_cash_cost`: whether the group spent cash beside the coins, and how much (stablecoins only under the flag).
    fn swap_cash_cost(&self, r: &Row) -> Result<(bool, Dec), FiguresError> {
        let mut present = r.swap_fiat_cost.is_some();
        let mut cost = r.swap_fiat_cost.clone().unwrap_or_else(Dec::zero);
        if self.o.stablecoin_as_fiat {
            if let Some(s) = &r.swap_stable_cost { present = true; cost = (&cost + s)?; }
        }
        Ok((present, cost))
    }

    fn non_taxable_stablecoin_swap(&self, asset: &str) -> bool { !self.o.swaps_taxable && self.o.stablecoin_as_fiat && stable(asset) }

    /// `fiat_disposal?`.
    fn fiat_disposal(&self, r: &Row) -> bool {
        let Some(quote) = r.quote.as_ref().map(Label::as_str).filter(|q| !q.trim().is_empty()) else { return false };
        fiat(quote) || (self.o.stablecoin_as_fiat && stable(quote))
    }

    /// `dequeue_cost`: the lots taken at zero, their basis gone.
    fn dequeue_cost(&mut self, k: &Key, amount: &Dec) -> Result<(), FiguresError> {
        let order = self.order();
        let (tranches, _) = dequeue_tranches(self.lots.entry(k.clone()).or_default(), amount, order)?;
        self.consumed = (&self.consumed + &sum(tranches.iter().map(|t| &t.cost))?)?;
        Ok(())
    }
}

fn value_missing(r: &Row) -> bool { r.value_missing.unwrap_or(r.price_missing) }

/// The worth of an own-coin fee: its own value where the enrichment gave one, else its share of the row's value.
fn own_fee_value(r: &Row) -> Result<Dec, FiguresError> {
    let fee = r.fee_amount.clone().unwrap_or_else(Dec::zero);
    if r.fee_fiat_value.is_positive() { return Ok(r.fee_fiat_value.clone()); }
    Ok(if r.amount.is_positive() { (&r.fiat_value * &fee)?.div(&r.amount)? } else { Dec::zero() })
}

/// D-TAX-AT-AVERAGE: two lots as one, units and cost summed, dated at the earlier.
fn merge(a: &Lot, b: Lot) -> Result<Lot, FiguresError> {
    let amount = (&a.amount + &b.amount)?;
    let cost = (&(&a.amount * &a.cost_per_unit)? + &(&b.amount * &b.cost_per_unit)?)?;
    Ok(Lot { cost_per_unit: unit(&cost, &amount)?, date: if b.date.0 < a.date.0 { b.date } else { a.date }, basis_assumed: a.basis_assumed || b.basis_assumed,
             unpriced: (&a.unpriced + &b.unpriced)?, amount, holding_start: None, technical_start: None, averaged: true, mined: a.mined || b.mined,
             fenced: (&a.fenced + &b.fenced)?, fenced_units: (&a.fenced_units + &b.fenced_units)? })
}

fn group_key(r: &Row) -> Option<Group> { r.group.as_ref().map(|g| (wallet(r), g.clone())) }
/// #710: the wallet a row's lots are kept in (D-TAX-US-WALLET): its account, whatever venue it is on.
fn wallet(r: &Row) -> String { r.account.to_string() }
/// `r` located by wallet: its account and its linked deposit's in place of the venues (`walk::located_moves`).
fn by_wallet(r: &Row) -> Row { Row { exchange: wallet(r), to_exchange: r.to_account.map(|a| a.to_string()), ..r.clone() } }

/// `crypto_fee_asset?`: a fee in neither fiat nor the row's own quote.
fn crypto_fee_asset(r: &Row) -> bool {
    let fc = r.fee_currency.as_ref().map(Label::as_str);
    present(fc) && fc != r.quote.as_ref().map(Label::as_str) && !fc.is_some_and(fiat)
}

/// `cash_lot_amount`.
fn cash_lot_amount(lot_amount: &Dec, cash: &Dec, coin_value: &Dec, transferred_cost: &Dec, tranches: &[Tranche]) -> Result<Dec, FiguresError> {
    if tranches.is_empty() { return Ok(lot_amount.clone()); }
    if !cash.is_positive() { return Ok(Dec::zero()); }
    let scale = if coin_value.is_positive() { coin_value } else { transferred_cost };
    let whole = (cash + scale)?;
    Ok(if whole.is_positive() { (lot_amount * cash)?.div(&whole)? } else { lot_amount.clone() })
}

/// `allocate_shares`: the last share is what is left.
fn allocate_shares(weights: &[Dec]) -> Result<Vec<Dec>, FiguresError> {
    let total = sum(weights.iter())?;
    let mut allocated = Dec::zero();
    let mut out = vec![];
    for (i, w) in weights.iter().enumerate() {
        let share = if i == weights.len() - 1 { (&Dec::one() - &allocated)? } else { w.div(&total)? };
        allocated = (&allocated + &share)?;
        out.push(share);
    }
    Ok(out)
}

/// `apply_split`: every lot keeps its total cost and its date.
fn apply_split(lots: &mut VecDeque<Lot>, amount: &Dec, at: At) -> Result<(), FiguresError> {
    let pool = sum(lots.iter().map(|l| &l.amount))?;
    let factor = if pool.is_positive() { (&pool + amount)?.div(&pool)? } else { Dec::zero() };
    if !amount.is_zero() && pool.is_positive() && factor.is_positive() {
        for l in lots.iter_mut() {
            l.cost_per_unit = l.cost_per_unit.div(&factor)?;
            l.amount = (&l.amount * &factor)?;
            l.unpriced = (&l.unpriced * &factor)?;
            l.fenced_units = (&l.fenced_units * &factor)?;
        }
    } else if amount.is_negative() && !factor.is_positive() {
        lots.clear();
    } else if amount.is_positive() && pool.is_zero() {
        lots.push_back(Lot { amount: amount.clone(), cost_per_unit: Dec::zero(), date: at, basis_assumed: true, unpriced: amount.clone(),
                             holding_start: None, technical_start: None, averaged: false, mined: false, fenced: Dec::zero(), fenced_units: Dec::zero() });
    }
    Ok(())
}

/// ReturnOfCapital#reduce_lot_basis: per share when the row says, else FIFO by money; returns the excess.
fn reduce_lot_basis(lots: &mut VecDeque<Lot>, r: &Row) -> Result<Dec, FiguresError> {
    if let (Some(per_unit), false) = (roc_per_unit(r)?, lots.is_empty()) {
        let mut excess = Dec::zero();
        for l in lots.iter_mut() {
            excess = (&excess + &(&l.amount * &max0((&per_unit - &l.cost_per_unit)?))?)?;
            l.cost_per_unit = max0((&l.cost_per_unit - &per_unit)?);
        }
        return Ok(excess);
    }
    let mut remaining = r.fiat_value.clone();
    for l in lots.iter_mut() {
        if !remaining.is_positive() { break; }
        let lot_cost = (&l.amount * &l.cost_per_unit)?;
        let take = if remaining < lot_cost { remaining.clone() } else { lot_cost.clone() };
        l.cost_per_unit = if l.amount.is_positive() { (&lot_cost - &take)?.div(&l.amount)? } else { Dec::zero() };
        remaining = (&remaining - &take)?;
    }
    Ok(remaining)
}

/// `roc_per_unit`: Alpaca's per-share rate times the row's own FX multiplier.
fn roc_per_unit(r: &Row) -> Result<Option<Dec>, FiguresError> {
    let Some(per_share) = r.per_share.as_ref().filter(|p| p.is_positive()) else { return Ok(None) };
    let multiplier = match r.quote_amount.as_ref().filter(|q| !q.is_zero()) { Some(q) => r.fiat_value.div(q)?, None => Dec::one() };
    Ok(Some((per_share * &multiplier)?))
}

/// D-TAX-DK-PER-PART's cents, a disposal's rows: proceeds, cost and fee each to the cent, the last row taking the rounded
/// rest of each, the last row a lot covered (in part) the cost's (a wholly uncovered part has none); the gain from the three.
fn settle_per_part(rows: &mut [Disposal], deducted: bool) -> Result<(), FiguresError> {
    let total = |f: fn(&Disposal) -> &Dec| -> Result<Dec, FiguresError> { Ok(sum(rows.iter().map(f))?.round(CENTS)?) };
    let mut left = [total(|r| &r.proceeds)?, total(|r| &r.cost_basis)?, total(|r| &r.fee)?];
    let count = rows.len();
    let cost_last = rows.iter().rposition(|r| !(r.uncovered.is_positive() && r.uncovered >= r.amount)).unwrap_or(count.saturating_sub(1));
    for (n, row) in rows.iter_mut().enumerate() {
        let lasts = [n == count - 1, n == cost_last, n == count - 1];
        let mut three = [row.proceeds.clone(), row.cost_basis.clone(), row.fee.clone()];
        for ((t, l), last) in three.iter_mut().zip(left.iter_mut()).zip(lasts) {
            *t = if last { l.clone() } else { t.round(CENTS)? };
            *l = (&*l - &*t)?;
        }
        [row.proceeds, row.cost_basis, row.fee] = three;
        row.gain_loss = if deducted { (&(&row.proceeds - &row.cost_basis)? - &row.fee)? } else { (&row.proceeds - &row.cost_basis)? };
    }
    Ok(())
}

/// `settle_in_cents`: every row but the last cut to the cent, the last taking what is left; the fee off the gain only
/// where `deducted` (D-TAX-AT-SALE-FEE).
fn settle_in_cents(rows: &mut [Disposal], proceeds: &Dec, fee: &Dec, deducted: bool) -> Result<(), FiguresError> {
    let basis = sum(rows.iter().map(|r| &r.cost_basis))?;
    let off = |f: &Dec| if deducted { f.clone() } else { Dec::zero() };
    let mut left = [proceeds.clone(), fee.clone(), basis.clone(), (&(proceeds - &basis)? - &off(fee))?.round(CENTS)?];
    let count = rows.len();
    for (n, row) in rows.iter_mut().enumerate() {
        if n == count - 1 {
            [row.proceeds, row.fee, row.cost_basis, row.gain_loss] = left.clone();
        } else {
            row.proceeds = row.proceeds.round(CENTS)?; row.fee = row.fee.round(CENTS)?; row.cost_basis = row.cost_basis.round(CENTS)?;
            row.gain_loss = (&(&row.proceeds - &row.cost_basis)? - &off(&row.fee))?;
        }
        let taken = [&row.proceeds, &row.fee, &row.cost_basis, &row.gain_loss];
        for (l, t) in left.iter_mut().zip(taken) { *l = (&*l - t)?; }
    }
    Ok(())
}

/// The lots that make up `amount` in `order`, split where a lot is only partly taken (its unpriced units and its fence in
/// proportion), and what was held before. `Lifo` hands the parts back oldest first; `Recent` the recent ones first.
fn take(lots: &mut VecDeque<Lot>, amount: &Dec, order: Order) -> Result<(Vec<Lot>, Dec), FiguresError> {
    let (parts, held) = take_parts(lots, amount, order)?;
    Ok((parts.into_iter().map(|(_, l)| l).collect(), held))
}

/// `take`, each part with whether it was recent.
fn take_parts(lots: &mut VecDeque<Lot>, amount: &Dec, order: Order) -> Result<(Vec<(bool, Lot)>, Dec), FiguresError> {
    let held = sum(lots.iter().map(|l| &l.amount))?;
    let mut remaining = amount.clone();
    let mut out = vec![];
    // The positions to take from, in turn; a position taken whole is removed after the walk.
    let picks: Vec<usize> = match order {
        Order::Fifo => (0..lots.len()).collect(),
        Order::Lifo => (0..lots.len()).rev().collect(),
        Order::Recent(from, to) => {
            let mut recent: Vec<usize> = (0..lots.len()).filter(|&i| lots[i].date.0 >= from.0 && lots[i].date.0 <= to.0).collect();
            recent.sort_by_key(|&i| std::cmp::Reverse((lots[i].date.0, i)));
            let rest = (0..lots.len()).filter(|i| !recent.contains(i));
            recent.iter().copied().chain(rest).collect()
        }
    };
    let recent_count = match order { Order::Recent(from, to) => lots.iter().filter(|l| l.date.0 >= from.0 && l.date.0 <= to.0).count(), _ => 0 };
    let mut emptied = vec![];
    for (n, i) in picks.into_iter().enumerate() {
        budget::check()?;
        if !remaining.is_positive() { break; }
        let lot = &mut lots[i];
        let part = if remaining < lot.amount { remaining.clone() } else { lot.amount.clone() };
        let share = |v: &Dec| -> Result<Dec, FiguresError> { if lot.amount.is_positive() { Ok((v * &part)?.div(&lot.amount)?) } else { Ok(Dec::zero()) } };
        let (unpriced, fenced, fenced_units) = (share(&lot.unpriced)?, share(&lot.fenced)?, share(&lot.fenced_units)?);
        out.push((n < recent_count, Lot { amount: part.clone(), unpriced: unpriced.clone(), fenced: fenced.clone(), fenced_units: fenced_units.clone(), ..lot.clone() }));
        if lot.amount <= remaining {
            remaining = (&remaining - &lot.amount)?;
            emptied.push(i);
        } else {
            lot.amount = (&lot.amount - &remaining)?;
            lot.unpriced = (&lot.unpriced - &unpriced)?;
            lot.fenced = (&lot.fenced - &fenced)?;
            lot.fenced_units = (&lot.fenced_units - &fenced_units)?;
            remaining = Dec::zero();
        }
    }
    emptied.sort_unstable();
    for i in emptied.into_iter().rev() { lots.remove(i); }
    if order == Order::Lifo { out.reverse(); }
    Ok((out, held))
}

/// `dequeue_tranches`.
fn dequeue_tranches(lots: &mut VecDeque<Lot>, amount: &Dec, order: Order) -> Result<(Vec<Tranche>, Dec), FiguresError> {
    let (taken, held) = take_parts(lots, amount, order)?;
    let tranches = taken.into_iter().map(|(recent, l)| Ok(Tranche { cost: (&l.amount * &l.cost_per_unit)?, amount: l.amount, date: l.date,
                                                         basis_assumed: l.basis_assumed, unpriced: l.unpriced, holding_start: l.holding_start,
                                                         technical_start: l.technical_start, weight: Dec::zero(), averaged: l.averaged, mined: l.mined,
                                                         fenced: l.fenced, recent }))
        .collect::<Result<_, FiguresError>>()?;
    Ok((tranches, held))
}

// --- The United Kingdom's identification (TCGA 1992 ss. 104, 105, 106A; `Options::uk`) --------------------------------
//
// Walk 1 records the engine's own acquisitions and disposals (`Event`), in walk order; `identify` matches them per coin:
// the day's acquisitions with its disposals (s. 105(1)(a): each day one acquisition and one disposal), then each disposal
// day's rest, earlier days first (s. 106A(4)), with the acquisitions of the 30 days after it, earliest first (s. 106A(5));
// the rest comes from the s. 104 pool as it stands. Walk 2, on the same rows, moves each matched share of an acquisition
// out of the pool into its day's bucket (s. 105(3), 106A(5ZA)), and a disposal takes its share of its day's matches and
// the rest from the pool; the matched rows' costs are read from the buckets after the walk. The identification moves cost,
// never units or control flow, so both walks record the same events: asserted. Stock events (`Adjustment`,
// `ReturnOfCapital`) restate the pool only; a bucket is not rescaled (one within a matched pair refuses the report).

/// One acquisition (an acquired lot: a buy, a taxable swap-in, income) or disposal (every `dispose`), as recorded: the row
/// (`Row::uid`), its ordinal within the row, the coin's identity, the taxpayer's day, and the units asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event { pub acq: bool, pub uid: usize, pub ordinal: usize, pub asset: String, pub day: NaiveDate, pub units: Dec }

/// A coin's identity and a local day.
type CoinDay = (String, NaiveDate);

/// One coin's day: units acquired and how many of them are matched, units disposed of, and the events of each.
#[derive(Clone, Debug)]
struct Day { acquired: Dec, matched: Dec, acqs: usize, disposed: Dec, disps: usize }
impl Default for Day { fn default() -> Day { Day { acquired: Dec::zero(), matched: Dec::zero(), acqs: 0, disposed: Dec::zero(), disps: 0 } } }

/// What `identify` decides: per (coin, disposal day) its matches, (acquisition day, units), the same day first, then the
/// 30 days ascending; per (coin, day) its totals.
#[derive(Debug, Default)]
pub struct Identification { events: Vec<Event>, matches: HashMap<(String, NaiveDate), Vec<(NaiveDate, Dec)>>, days: HashMap<(String, NaiveDate), Day> }

/// The identification of `events` (s. 105(1), s. 106A(4)–(5)): same day first on every day, then disposal days ascending
/// against acquisition days d+1 … d+30 ascending (day 30 inside, CG51560 Ex. 1).
pub fn identify(events: Vec<Event>) -> Result<Identification, FiguresError> {
    let mut days: HashMap<(String, NaiveDate), Day> = HashMap::new();
    for e in &events {
        let d = days.entry((e.asset.clone(), e.day)).or_default();
        if e.acq { d.acquired = (&d.acquired + &e.units)?; d.acqs += 1; } else { d.disposed = (&d.disposed + &e.units)?; d.disps += 1; }
    }
    let mut matches: HashMap<(String, NaiveDate), Vec<(NaiveDate, Dec)>> = HashMap::new();
    let mut free: HashMap<CoinDay, Dec> = HashMap::new();
    let mut open: Vec<(CoinDay, Dec)> = vec![];
    for (k, d) in &mut days {
        let m = if d.acquired < d.disposed { d.acquired.clone() } else { d.disposed.clone() };
        if m.is_positive() { matches.entry(k.clone()).or_default().push((k.1, m.clone())); }
        d.matched = m.clone();
        free.insert(k.clone(), (&d.acquired - &m)?);
        let rest = (&d.disposed - &m)?;
        if rest.is_positive() { open.push((k.clone(), rest)); }
    }
    open.sort_by(|a, b| a.0.cmp(&b.0));
    for ((asset, day), mut rest) in open {
        for n in 1..=30 {
            let Some(x) = day.checked_add_days(chrono::Days::new(n)) else { break };
            let Some(a) = free.get_mut(&(asset.clone(), x)).filter(|a| a.is_positive()) else { continue };
            let t = if rest < *a { rest.clone() } else { a.clone() };
            *a = (&*a - &t)?;
            rest = (&rest - &t)?;
            let d = days.get_mut(&(asset.clone(), x)).expect("an acquisition day");
            d.matched = (&d.matched + &t)?;
            matches.entry((asset.clone(), day)).or_default().push((x, t));
            if !rest.is_positive() { break; }
        }
    }
    Ok(Identification { events, matches, days })
}

/// The matched shares of one day's acquisitions: units, cost, whether any was assumed, the unpriced units, the first.
#[derive(Clone, Debug)]
struct Bucket { units: Dec, cost: Dec, assumed: bool, unpriced: Dec, first: At }

/// What walk 2 has placed of a (coin, day): acquisitions walked and units moved to the bucket; disposals walked and the
/// matched units each acquisition day gave them.
#[derive(Default)]
struct Placing { acqs: usize, units: Option<Dec>, disps: usize, used: HashMap<NaiveDate, Dec> }

/// A disposal's rows from `start`: per row its matches (None: the pool's row).
struct UkRows { start: usize, parts: Vec<Option<Vec<(NaiveDate, Dec)>>> }

#[derive(Default)]
struct UkWalk { events: Vec<Event>, ordinals: HashMap<usize, usize>, ident: Option<Identification>, buckets: HashMap<(String, NaiveDate), Bucket>,
                placed: HashMap<(String, NaiveDate), Placing>, rows: Vec<UkRows> }

impl UkWalk {
    fn record(&mut self, acq: bool, uid: usize, asset: &str, day: NaiveDate, units: &Dec) {
        let ordinal = self.ordinals.entry(uid).or_insert(0);
        self.events.push(Event { acq, uid, ordinal: *ordinal, asset: asset.to_string(), day, units: units.clone() });
        *ordinal += 1;
    }
}

impl<'a> Fifo<'a> {
    /// An acquired lot: GB records it, and in walk 2 its share of the day's matched units leaves for the day's bucket.
    fn acquire(&mut self, tx: &Tx, k: Key, mut lot: Lot) -> Result<(), FiguresError> {
        let Some(uk) = self.o.uk else { return self.receive(k, lot) };
        let day = (uk.day)(lot.date);
        self.uk.record(true, tx.row.uid, &k.1, day, &lot.amount);
        let UkWalk { ident, placed, buckets, .. } = &mut self.uk;
        let Some(ident) = ident else { return self.receive(k, lot) };
        let id = (k.1.clone(), day);
        let d = ident.days.get(&id).cloned().unwrap_or_default();
        if d.matched.is_positive() && lot.amount.is_positive() {
            let p = placed.entry(id.clone()).or_default();
            p.acqs += 1;
            let so_far = p.units.clone().unwrap_or_else(Dec::zero);
            // The day's last acquisition takes the rest, so the bucket holds exactly the matched units.
            let share = if p.acqs == d.acqs { (&d.matched - &so_far)? } else { (&lot.amount * &d.matched)?.div(&d.acquired)? };
            let units = if share > lot.amount { lot.amount.clone() } else { max0(share) };
            p.units = Some((&so_far + &units)?);
            let unpriced = (&lot.unpriced * &units)?.div(&lot.amount)?;
            let b = buckets.entry(id).or_insert_with(|| Bucket { units: Dec::zero(), cost: Dec::zero(), assumed: false, unpriced: Dec::zero(), first: lot.date });
            b.units = (&b.units + &units)?;
            b.cost = (&b.cost + &(&units * &lot.cost_per_unit)?)?;
            b.assumed |= lot.basis_assumed && units.is_positive();
            b.unpriced = (&b.unpriced + &unpriced)?;
            if lot.date.0 < b.first.0 { b.first = lot.date; }
            lot.amount = (&lot.amount - &units)?;
            lot.unpriced = (&lot.unpriced - &unpriced)?;
            if !lot.amount.is_positive() { return Ok(()); }
        }
        self.receive(k, lot)
    }

    /// A disposal in walk 2: its share of the day's same-day and 30-day matches (`units / D_d`, the day's last disposal
    /// taking the rest), the rest from the pool; rows `same_day`, `bed_and_breakfast`, `section104`, in 2.x's order.
    fn dispose_uk(&mut self, tx: &Tx, sale: Sale, own: bool, day: NaiveDate) -> Result<(), FiguresError> {
        let id = (sale.asset.to_string(), day);
        let ident = self.uk.ident.as_ref().expect("walk 2");
        let d = ident.days.get(&id).cloned().unwrap_or_default();
        let matches = ident.matches.get(&id).cloned().unwrap_or_default();
        let p = self.uk.placed.entry(id).or_default();
        p.disps += 1;
        let last = p.disps == d.disps;
        let (mut same, mut later) = (vec![], vec![]);
        for (x, m) in matches {
            let used = p.used.entry(x).or_insert_with(Dec::zero);
            let units = if last { (&m - &*used)? } else if d.disposed.is_positive() { (&m * &sale.amount)?.div(&d.disposed)? } else { Dec::zero() };
            *used = (&*used + &units)?;
            if units.is_positive() { if x == day { same.push((x, units)); } else { later.push((x, units)); } }
        }
        let matched = sum(same.iter().chain(&later).map(|(_, u)| u))?;
        let rest = max0((&sale.amount - &matched)?);
        let k = self.key(&wallet(&tx.row), sale.asset);
        let lots = self.lots.entry(k).or_default();
        let has_lots = !lots.is_empty();
        let (tranches, _) = dequeue_tranches(lots, &rest, Order::Fifo)?;
        if own { self.consume_disposal_fee(tx)?; }
        let share = |v: &Dec, u: &Dec| -> Result<Dec, FiguresError> { if sale.amount.is_positive() { Ok((v * u)?.div(&sale.amount)?) } else { Ok(v.clone()) } };
        let (mut rows, mut parts) = (vec![], vec![]);
        for (rule, group) in [("same_day", same), ("bed_and_breakfast", later)] {
            if group.is_empty() { continue; }
            let units = sum(group.iter().map(|(_, u)| u))?;
            let mut row = self.disposal_row(tx, &sale, &units, &share(&sale.proceeds, &units)?, &share(&sale.fee, &units)?, &[], true, Dec::zero())?;
            row.rule = Some(rule);
            rows.push(row);
            parts.push(Some(group));
        }
        if rest.is_positive() || rows.is_empty() {
            let uncovered = max0((&rest - &sum(tranches.iter().map(|t| &t.amount))?)?);
            let mut row = self.disposal_row(tx, &sale, &rest, &share(&sale.proceeds, &rest)?, &share(&sale.fee, &rest)?, &tranches, has_lots, uncovered)?;
            (row.rule, row.acquired, row.holding_days) = (Some("section104"), None, 0);
            rows.push(row);
            parts.push(None);
        }
        self.uk.rows.push(UkRows { start: self.disposals.len(), parts });
        self.disposals.extend(rows);
        Ok(())
    }

    /// D-TAX-GB-UNSUPPORTED-ACTION: a stock event of a coin dated within a matched pair's days (the disposal's day to its
    /// last matched acquisition's day) is noted with the pair's disposal day.
    fn stock_event(&mut self, tx: &Tx, index: usize) {
        let (Some(uk), Some(ident)) = (self.o.uk, self.uk.ident.as_ref()) else { return };
        let day = (uk.day)(tx.row.at);
        // Every pair it falls within (pairs of two tax years can overlap it): each year's report refuses.
        let mut days: Vec<_> = ident.matches.iter().filter(|((asset, d), m)| *asset == tx.asset && *d <= day && m.iter().any(|(x, _)| *x >= day))
            .map(|((_, d), _)| *d).collect();
        days.sort();
        days.dedup();
        for d in days { self.unsupported.push((index, d)); }
    }

    /// After walk 2: the events asserted the same as walk 1's, then each matched row's cost from its buckets (`bucket cost ×
    /// units / bucket units`), its data marked incomplete where an acquisition it took was assumed or unpriced, its
    /// acquisition date and holding days as 2.x gives them; each disposal's rows settled in cents.
    fn resolve(&mut self) -> Result<(), FiguresError> {
        let Some(ident) = self.uk.ident.take() else { return Ok(()) };
        if self.uk.events != ident.events { return Err(FiguresError::Data("the two walks of the identification differ".into())); }
        for g in std::mem::take(&mut self.uk.rows) {
            for (n, parts) in g.parts.iter().enumerate() {
                let Some(parts) = parts else { continue };
                let row = &mut self.disposals[g.start + n];
                let mut cost = Dec::zero();
                let mut first = None;
                for (x, units) in parts {
                    let b = self.uk.buckets.get(&(row.asset_id.clone(), *x)).filter(|b| b.units.is_positive())
                        .ok_or_else(|| FiguresError::Data("a match with no acquisition".into()))?;
                    cost = (&cost + &(&b.cost * units)?.div(&b.units)?)?;
                    row.incomplete |= b.assumed || b.unpriced.is_positive();
                    first = first.or(Some(b.first));
                }
                row.cost_basis = cost;
                // 2.x's `match_and_record`: the disposal's own date on the same day, the first acquisition's on the 30 days.
                if let Some(f) = first {
                    row.acquired = Some(if row.rule == Some("same_day") { row.at } else { f });
                    row.holding_days = ((row.at.minus(f) / 86_400.0) as i64).abs();
                }
            }
            let deducted = self.fee_deducted(self.disposals[g.start].at);
            settle_per_part(&mut self.disposals[g.start..g.start + g.parts.len()], deducted)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> Dec { Dec::parse(s).unwrap() }
    fn at(day: i64) -> At { At(1_700_000_000_000_000_000 + day * 86_400_000_000_000) }

    fn row(uid: usize, kind: Kind, base: &str, amount: &str, value: &str, day: i64, venue: &str) -> Tx {
        Tx { row: Row { uid, kind, base: base.into(), amount: d(amount), quote: Some("USD".into()), quote_amount: None, fiat_value: d(value),
                        fee_fiat_value: Dec::zero(), fee_currency: None, fee_amount: None, at: at(day), group: None, price_missing: false,
                        value_missing: Some(false), exchange: venue.into(), linked: false, transfer_fee: None, swap_fiat_cost: None,
                        swap_stable_cost: None, per_share: None, to_exchange: None, account: venue.bytes().fold(0, |a, b| a * 31 + i64::from(b)), to_account: None, to_base: None,
                        orphan: false, opening: false, stated_value: false, fee_missing: false, class: None },
             tx_id: None, fiat_exit: true, asset: base.into(), fee_asset: None, to_asset: None, cash_group: false }
    }

    fn remaining(f: &Fifo) -> Dec {
        let mut t = Dec::zero();
        for (_, lots) in f.lots() { for l in lots { t = (&t + &(&l.amount * &l.cost_per_unit).unwrap()).unwrap(); } }
        t
    }

    /// Σ basis used + basis left = Σ cost acquired, through sales (whole, partial, oversold), fees in kind and in a third
    /// coin, a lost coin, transfers, and the per-venue boundary.
    #[test]
    fn basis_is_conserved() {
        // D-TAX-BG-AVERAGE: averaging conserves units and cost across partial sales, later buys, fees and transfers.
        let cases: [(bool, Option<At>, bool); 4] = [(true, None, false), (false, None, false), (true, Some(at(5)), false), (true, None, true)];
        for (taxable, per_venue_from, average_all) in cases {
            let mut rows = vec![
                row(0, Kind::Buy, "BTC", "1", "300", 0, "a"), row(1, Kind::Buy, "BTC", "3", "1000", 1, "b"), row(2, Kind::Buy, "ETH", "7", "70", 2, "a"),
                row(3, Kind::Sell, "BTC", "0.7", "900", 3, "a"), row(4, Kind::Fee, "BTC", "0.01", "5", 4, "b"), row(5, Kind::Lost, "ETH", "1", "0", 6, "a"),
                row(6, Kind::Buy, "BTC", "2", "2500", 7, "a"), row(7, Kind::Sell, "BTC", "4", "9000", 8, "b"), row(8, Kind::Sell, "BTC", "3", "9000", 9, "a"),
                row(9, Kind::Withdrawal, "ETH", "2", "0", 10, "a"),
            ];
            rows[6].row.fee_currency = Some("ETH".into());
            rows[6].row.fee_amount = Some(d("0.5"));
            rows[6].row.fee_fiat_value = d("7");
            rows[6].fee_asset = Some("ETH".into());
            let acquired = sum([d("300"), d("1000"), d("70"), d("2507")].iter()).unwrap();
            let holding = |_: At, _: At| false;
            let mut f = Fifo::new(Options { swaps_taxable: taxable, stablecoin_as_fiat: false, holding: Some(&holding), swap_resets_holding_period: false, per_venue_from, swap_cost_to_disposed_from: None, austria: None, average_all, row_per_lot: false, deposit_cost_zero: false, tag_mining: false, snapshot_at: None, lifo: false, fees_ignored_from: None, swaps_taxable_before: None, ireland: None, ..Default::default() });
            f.calculate(&rows).unwrap();
            let used = sum(f.disposals.iter().map(|x| &x.cost_basis)).unwrap();
            let total = (&(&used + &f.consumed).unwrap() + &remaining(&f)).unwrap();
            let gap = (&total - &acquired).unwrap();
            assert!(gap.round(9).unwrap().is_zero(), "taxable {taxable}, per venue {per_venue_from:?}, average {average_all}: {} off", gap.to_s_f());
        }
    }

    fn swap_leg(uid: usize, kind: Kind, base: &str, amount: &str, value: &str, day: i64) -> Tx {
        let mut t = row(uid, kind, base, amount, value, day, "a");
        t.row.group = Some("g".into());
        t.row.quote = None;
        t
    }
    fn fee_in_own_coin(t: &mut Tx, amount: &str, value: &str) {
        t.row.fee_currency = Some(t.row.base.clone());
        t.row.fee_amount = Some(d(amount));
        t.row.fee_fiat_value = d(value);
        t.fee_asset = Some(t.asset.clone());
    }
    fn not_taxable() -> Options<'static> {
        Options { swaps_taxable: false, stablecoin_as_fiat: false, holding: None, swap_resets_holding_period: false, per_venue_from: None, swap_cost_to_disposed_from: None, austria: None, average_all: false, row_per_lot: false, deposit_cost_zero: false, tag_mining: false, snapshot_at: None, lifo: false, fees_ignored_from: None, swaps_taxable_before: None, ireland: None, ..Default::default() }
    }

    /// D-TAX-SWAP-FEE-EXHAUSTED: a swap-in whose own-coin fee takes every unit received opens no lot; the basis it would
    /// have carried (two unequal lots here) is listed, never a loss, and stays accounted for.
    #[test]
    fn a_swap_fee_taking_everything_lists_the_basis_it_could_not_carry() {
        let mut rows = vec![row(0, Kind::Buy, "BTC", "1", "100", 0, "a"), row(1, Kind::Buy, "BTC", "1", "300", 1, "a"),
                            swap_leg(2, Kind::SwapOut, "BTC", "2", "400", 2), swap_leg(3, Kind::SwapIn, "ETH", "0.05", "400", 2)];
        fee_in_own_coin(&mut rows[3], "0.05", "400");
        let mut f = Fifo::new(not_taxable());
        f.calculate(&rows).unwrap();
        assert!(f.disposals.is_empty());
        assert_eq!(f.exhausted.iter().map(|(u, c)| (*u, c.to_s_f())).collect::<Vec<_>>(), vec![(3, "400.0".to_string())]);
        assert_eq!(remaining(&f).to_s_f(), "0.0");
        assert_eq!(f.consumed.to_s_f(), "400.0");
    }

    /// Plan chart-wait §2, recorded, not decided (tax rules are the owner's): Binance's LUNA rename day books old LUNA out
    /// and LUNC in at one instant, both the same coin (terra-luna). What FIFO does with that pair before a later LUNC sale.
    #[test]
    fn binance_luna_rename_pair_as_fifo_reads_it() {
        let mut seen = vec![];
        for (taxable, grouped) in [(true, false), (true, true), (false, false), (false, true)] {
            // The same unquoted legs either way: only the group differs.
            let leg = |uid, kind, value: &str| { let mut t = swap_leg(uid, kind, "LUNC", "100", value, 1); if !grouped { t.row.group = None; } t.asset = "terra-luna".into(); t };
            let mut buy = row(0, Kind::Buy, "LUNC", "100", "1000", 0, "a");
            buy.asset = "terra-luna".into();
            let mut sale = row(3, Kind::Sell, "LUNC", "100", "5", 2, "a");
            sale.asset = "terra-luna".into();
            let rows = vec![buy, leg(1, Kind::SwapOut, "2"), leg(2, Kind::SwapIn, "2"), sale];
            let mut f = Fifo::new(Options { swaps_taxable: taxable, ..not_taxable() });
            f.calculate(&rows).unwrap();
            seen.push((taxable, grouped, f.disposals.iter().map(|x| (x.source, x.cost_basis.to_s_f(), x.gain_loss.to_s_f())).collect::<Vec<_>>()));
        }
        // The engine alone (a report drops a rename before any engine: tax_parity `a_ticker_rename_is_no_swap_in_any_report`).
        // Recorded 2026-12-04, unquoted legs: with swaps taxable (grouped or not) the swap-out disposes the bought lot (its
        // whole basis, a loss) and the swap-in is a new lot at the day's value. Swaps not taxable: grouped, the basis carries
        // to the sale; ungrouped, nothing is disposed at the swap, but the bought basis does not reach the sale either.
        let disposed = vec![(1, "1000.0".to_string(), "-998.0".to_string()), (3, "2.0".to_string(), "3.0".to_string())];
        assert_eq!(seen, [(true, false, disposed.clone()), (true, true, disposed),
                          (false, false, vec![(3, "2.0".to_string(), "3.0".to_string())]),
                          (false, true, vec![(3, "1000.0".to_string(), "-995.0".to_string())])]);
    }

    /// One exhausted leg among two in-coins (shares 25% / 75% by value): its share is listed, the other keeps its own.
    #[test]
    fn only_the_exhausted_legs_share_is_listed() {
        let mut rows = vec![row(0, Kind::Buy, "BTC", "1", "400", 0, "a"), swap_leg(1, Kind::SwapOut, "BTC", "1", "400", 2),
                            swap_leg(2, Kind::SwapIn, "ETH", "1", "100", 2), swap_leg(3, Kind::SwapIn, "SOL", "3", "300", 2)];
        fee_in_own_coin(&mut rows[2], "1", "100");
        let mut f = Fifo::new(not_taxable());
        f.calculate(&rows).unwrap();
        assert_eq!(f.exhausted.iter().map(|(u, c)| (*u, c.to_s_f())).collect::<Vec<_>>(), vec![(2, "100.0".to_string())]);
        assert_eq!(remaining(&f).to_s_f(), "300.0");
    }

    /// D-TAX-IT-DEPOSIT-ZERO: under `deposit_cost_zero` a swap-in with nothing to carry opens at cost 0, not assumed.
    #[test]
    fn an_orphan_swap_in_costs_zero_under_deposit_cost_zero() {
        let rows = vec![swap_leg(0, Kind::SwapIn, "ETH", "1", "2000", 0), row(1, Kind::Sell, "ETH", "1", "2500", 1, "a")];
        let mut f = Fifo::new(Options { deposit_cost_zero: true, lifo: true, ..not_taxable() });
        f.calculate(&rows).unwrap();
        let d = &f.disposals[0];
        assert_eq!((d.cost_basis.to_s_f(), d.gain_loss.to_s_f(), d.complete, d.incomplete), ("0.0".into(), "2500.0".into(), true, false));
        let mut f = Fifo::new(not_taxable());
        f.calculate(&rows).unwrap();
        assert_eq!(f.disposals[0].cost_basis.to_s_f(), "2000.0", "elsewhere at market value, assumed");
    }

    fn austria() -> Options<'static> {
        let a = Austria { new_stock_from: at(-1000), regime_from: at(-500), average_from: at(-100) };
        Options { austria: Some(a), ..not_taxable() }
    }

    /// Austria: an exhausted leg's basis stays with the coin's pool (Rz 6178ad), whichever same-coin leg of the swap comes
    /// first: €400 into 1 ETH (all fee) and 3 ETH keeps €400 on the 3 ETH, in both orders, and nothing is listed.
    #[test]
    fn an_austrian_exhausted_leg_joins_its_sibling_in_either_order() {
        for exhausted_first in [true, false] {
            let mut a = swap_leg(2, Kind::SwapIn, "ETH", "1", "100", 2);
            fee_in_own_coin(&mut a, "1", "100");
            let mut b = swap_leg(3, Kind::SwapIn, "ETH", "3", "300", 2);
            if !exhausted_first { b.row.uid = 2; a.row.uid = 3; }
            let (first, second) = if exhausted_first { (a, b) } else { (b, a) };
            let rows = vec![row(0, Kind::Buy, "BTC", "1", "400", 0, "a"), swap_leg(1, Kind::SwapOut, "BTC", "1", "400", 2), first, second];
            let mut f = Fifo::new(austria());
            f.calculate(&rows).unwrap();
            assert!(f.exhausted.is_empty(), "exhausted first {exhausted_first}");
            assert_eq!(remaining(&f).round(9).unwrap().to_s_f(), "400.0", "exhausted first {exhausted_first}");
        }
    }

    /// Austria: two same-coin legs both all fee, and no pool: each is listed with its own basis.
    #[test]
    fn two_exhausted_austrian_legs_are_listed_apart() {
        let mut a = swap_leg(2, Kind::SwapIn, "ETH", "1", "100", 2);
        fee_in_own_coin(&mut a, "1", "100");
        let mut b = swap_leg(3, Kind::SwapIn, "ETH", "3", "300", 2);
        fee_in_own_coin(&mut b, "3", "300");
        let rows = vec![row(0, Kind::Buy, "BTC", "1", "400", 0, "a"), swap_leg(1, Kind::SwapOut, "BTC", "1", "400", 2), a, b];
        let mut f = Fifo::new(austria());
        f.calculate(&rows).unwrap();
        assert_eq!(f.exhausted.iter().map(|(u, c)| (*u, c.round(9).unwrap().to_s_f())).collect::<Vec<_>>(),
                   vec![(2, "100.0".to_string()), (3, "300.0".to_string())]);
    }

    /// Austria: a basis that was assumed stays marked so when it joins a complete pool.
    #[test]
    fn an_austrian_retained_basis_keeps_its_assumption() {
        let mut btc = row(1, Kind::Buy, "BTC", "1", "400", 1, "a");
        btc.row.price_missing = true;
        let mut leg = swap_leg(3, Kind::SwapIn, "ETH", "0.05", "400", 2);
        fee_in_own_coin(&mut leg, "0.05", "400");
        let rows = vec![row(0, Kind::Buy, "ETH", "1", "200", 0, "a"), btc, swap_leg(2, Kind::SwapOut, "BTC", "1", "400", 2), leg];
        let mut f = Fifo::new(austria());
        f.calculate(&rows).unwrap();
        assert!(f.exhausted.is_empty());
        let eth: Vec<&Lot> = f.lots().filter(|(k, _)| k.1 == "ETH").flat_map(|(_, l)| l.iter()).collect();
        assert_eq!(eth.len(), 1);
        assert_eq!((&eth[0].amount * &eth[0].cost_per_unit).unwrap().to_s_f(), "600.0");
        assert!(eth[0].basis_assumed);
    }

    /// A fee short of the whole receipt changes nothing: the net units carry the basis.
    #[test]
    fn a_fee_short_of_the_receipt_lists_nothing() {
        let mut rows = vec![row(0, Kind::Buy, "BTC", "1", "400", 0, "a"), swap_leg(1, Kind::SwapOut, "BTC", "1", "400", 2),
                            swap_leg(2, Kind::SwapIn, "ETH", "1", "400", 2)];
        fee_in_own_coin(&mut rows[2], "0.5", "200");
        let mut f = Fifo::new(not_taxable());
        f.calculate(&rows).unwrap();
        assert!(f.exhausted.is_empty());
        assert_eq!(remaining(&f).to_s_f(), "400.0");
    }

    #[test]
    fn a_lost_coin_takes_its_lots_with_no_row_and_an_oversold_sale_is_incomplete() {
        let rows = [row(0, Kind::Buy, "BTC", "1", "100", 0, "a"), row(1, Kind::Buy, "BTC", "1", "500", 1, "a"), row(2, Kind::Lost, "BTC", "1", "0", 2, "a"),
                    row(3, Kind::Sell, "BTC", "1.5", "900", 3, "a")];
        let mut f = Fifo::new(Options { swaps_taxable: true, stablecoin_as_fiat: false, holding: None, swap_resets_holding_period: false, per_venue_from: None, swap_cost_to_disposed_from: None, austria: None, average_all: false, row_per_lot: false, deposit_cost_zero: false, tag_mining: false, snapshot_at: None, lifo: false, fees_ignored_from: None, swaps_taxable_before: None, ireland: None, ..Default::default() });
        f.calculate(&rows).unwrap();
        assert_eq!(f.disposals.len(), 1);
        let x = &f.disposals[0];
        assert_eq!((x.cost_basis.to_s_f(), x.uncovered.to_s_f(), x.complete, x.incomplete), ("500.0".into(), "0.5".into(), false, true));
        assert_eq!(f.consumed.to_s_f(), "100.0");
    }

    /// D-TAX-BG-AVERAGE: a sale takes the average of every unit held, and a later buy joins it; D-TAX-BG-DEPOSIT-ZERO: an
    /// unlinked deposit adds units at no cost, neither assumed nor unpriced.
    #[test]
    fn the_bulgarian_average_and_the_deposit_at_zero() {
        let mut rows = vec![row(0, Kind::Buy, "BTC", "1", "30000", 0, "a"), row(1, Kind::Buy, "BTC", "1", "40000", 1, "b"),
                            row(2, Kind::Sell, "BTC", "1", "50000", 2, "a"), row(3, Kind::Buy, "BTC", "1", "50000", 3, "a"),
                            row(4, Kind::Deposit, "BTC", "1", "0", 4, "a"), row(5, Kind::Sell, "BTC", "3", "90000", 5, "b")];
        rows[4].row.price_missing = true;
        rows[4].row.value_missing = Some(true);
        let mut f = Fifo::new(Options { swaps_taxable: true, stablecoin_as_fiat: false, holding: None, swap_resets_holding_period: false, per_venue_from: None,
                                        swap_cost_to_disposed_from: None, austria: None, average_all: true, row_per_lot: false, deposit_cost_zero: true, tag_mining: false, snapshot_at: None, lifo: false, fees_ignored_from: None, swaps_taxable_before: None, ireland: None, ..Default::default() });
        f.calculate(&rows).unwrap();
        let got: Vec<(String, bool)> = f.disposals.iter().map(|x| (x.cost_basis.round(2).unwrap().to_s_f(), x.incomplete)).collect();
        // 35,000; then 1 @ 35,000 + 1 @ 50,000 + 1 @ 0 = 85,000 for 3.
        assert_eq!(got, [("35000.0".to_string(), false), ("85000.0".to_string(), false)]);
    }

    /// D-TAX-DK-PER-PART: one row per FIFO part with sub-cent residues, opposite signs and an uncovered part; every row
    /// reconciles in cents, and the parts add up to the sale's rounded totals.
    #[test]
    fn a_sale_per_lot_reconciles_every_row_in_cents() {
        let mut rows = vec![row(0, Kind::Buy, "BTC", "1", "100.003", 0, "a"), row(1, Kind::Buy, "BTC", "1", "300.004", 1, "a"),
                            row(2, Kind::Mining, "BTC", "0.5", "25.0005", 2, "a"), row(3, Kind::Sell, "BTC", "2.7", "540.0054", 3, "a")];
        rows[3].row.fee_fiat_value = d("1.001");
        let mut f = Fifo::new(Options { swaps_taxable: true, stablecoin_as_fiat: false, holding: None, swap_resets_holding_period: false, per_venue_from: None,
                                        swap_cost_to_disposed_from: None, austria: None, average_all: false, row_per_lot: true, deposit_cost_zero: false, tag_mining: true, snapshot_at: None, lifo: false, fees_ignored_from: None, swaps_taxable_before: None, ireland: None, ..Default::default() });
        f.calculate(&rows).unwrap();
        let x = &f.disposals;
        assert_eq!(x.len(), 4);
        for r in x {
            for v in [&r.proceeds, &r.cost_basis, &r.fee, &r.gain_loss] { assert_eq!(v.round(2).unwrap(), *v); }
            assert_eq!(r.gain_loss, (&(&r.proceeds - &r.cost_basis).unwrap() - &r.fee).unwrap());
        }
        let total = |g: fn(&Disposal) -> &Dec| sum(x.iter().map(g)).unwrap().to_s_f();
        assert_eq!((total(|r| &r.proceeds), total(|r| &r.cost_basis), total(|r| &r.fee)), ("540.01".into(), "425.01".into(), "1.0".into()));
        assert!(x[0].gain_loss.is_positive() && x[1].gain_loss.is_negative());
        assert_eq!((x[2].mined, x[0].mined, x[3].acquired, x[3].uncovered.to_s_f(), x[3].complete, x[0].complete), (true, false, None, "0.2".into(), false, true));
    }

    /// D-TAX-DK-DEPOSIT-ZERO: an unlinked deposit opens at cost 0, its sale complete; the year-start units are recorded.
    #[test]
    fn an_unlinked_deposit_at_zero_and_the_snapshot() {
        let mut rows = vec![row(0, Kind::Deposit, "ETH", "1", "2000", 0, "a"), row(1, Kind::Buy, "USDT", "10", "10", 1, "a"), row(2, Kind::Sell, "ETH", "1", "2500", 5, "a")];
        rows[0].row.value_missing = Some(true);
        let mut f = Fifo::new(Options { swaps_taxable: true, stablecoin_as_fiat: false, holding: None, swap_resets_holding_period: false, per_venue_from: None,
                                        swap_cost_to_disposed_from: None, austria: None, average_all: false, row_per_lot: true, deposit_cost_zero: true, tag_mining: false, snapshot_at: Some(at(3)), lifo: false, fees_ignored_from: None, swaps_taxable_before: None, ireland: None, ..Default::default() });
        f.calculate(&rows).unwrap();
        let x = &f.disposals[0];
        assert_eq!((x.cost_basis.to_s_f(), x.gain_loss.to_s_f(), x.complete, x.incomplete), ("0.0".into(), "2500.0".into(), true, false));
        let snap = f.snapshot.unwrap();
        assert_eq!(snap.iter().map(|(s, u)| format!("{s} {}", u.to_s_f())).collect::<Vec<_>>(), ["ETH 1.0", "USDT 10.0"]);
    }
    fn plain() -> Options<'static> {
        Options { swaps_taxable: true, stablecoin_as_fiat: false, holding: None, swap_resets_holding_period: false, per_venue_from: None,
                  swap_cost_to_disposed_from: None, austria: None, average_all: false, row_per_lot: false, deposit_cost_zero: false, tag_mining: false,
                  snapshot_at: None, lifo: false, fees_ignored_from: None, swaps_taxable_before: None, ireland: None, ..Default::default() }
    }
    fn cents(v: &Dec) -> String { v.round(2).unwrap().to_s_f() }
    fn ie_from(a: At) -> At { At(a.0 - 28 * 86_400_000_000_000) }
    fn ie_until(a: At) -> At { At(a.0 + 29 * 86_400_000_000_000) }
    fn ireland() -> Options<'static> { Options { ireland: Some(Ireland { from: &ie_from, until: &ie_until }), ..plain() } }

    /// Italy: the newest lot leaves first, the parts come back oldest first, and the row is dated at its newest part.
    #[test]
    fn lifo_takes_the_newest_lot_first() {
        let rows = vec![row(0, Kind::Buy, "BTC", "1", "10000", 0, "a"), row(1, Kind::Buy, "BTC", "1", "30000", 1, "a"),
                        row(2, Kind::Sell, "BTC", "1.5", "30000", 2, "a")];
        let mut f = Fifo::new(Options { lifo: true, ..plain() });
        f.calculate(&rows).unwrap();
        assert_eq!((cents(&f.disposals[0].cost_basis), f.disposals[0].acquired), ("35000.0".to_string(), Some(at(1))));
        assert_eq!(cents(&remaining(&f)), "5000.0");
    }

    /// D-TAX-IE-4WEEK: every acquisition of the 4 weeks before, newest first, then FIFO; none dated after the disposal.
    #[test]
    fn the_four_weeks_before_go_first_newest_first() {
        let rows = vec![row(0, Kind::Buy, "BTC", "1", "10000", 0, "a"), row(1, Kind::Buy, "BTC", "0.5", "15000", 50, "a"),
                        row(2, Kind::Buy, "BTC", "0.5", "20000", 59, "a"), row(3, Kind::Sell, "BTC", "1.2", "43200", 69, "a")];
        let mut f = Fifo::new(ireland());
        f.calculate(&rows).unwrap();
        let d = &f.disposals[0];
        assert_eq!((cents(&d.cost_basis), d.recent, d.acquired), ("37000.0".to_string(), true, Some(at(59))));
        assert_eq!(cents(&remaining(&f)), "8000.0");
    }

    /// D-TAX-IE-RING-FENCE: a loss followed by a purchase within 4 weeks is restricted; a later sale uses it only up to the
    /// gain of the part bought again; the rest is not usable. Basis is untouched by the fence.
    #[test]
    fn a_restricted_loss_is_used_by_its_own_part_only() {
        let sale = |price: &str| vec![row(0, Kind::Buy, "ETH", "1", "1000", 0, "a"), row(1, Kind::Buy, "ETH", "1", "5000", 100, "a"),
                                      row(2, Kind::Sell, "ETH", "1", "3000", 100, "a"), row(3, Kind::Buy, "ETH", "1", "3000", 108, "a"),
                                      row(4, Kind::Sell, "ETH", "2", price, 191, "a")];
        let mut f = Fifo::new(ireland());
        f.calculate(&sale("6000")).unwrap();
        let (loss, later) = (&f.disposals[0], &f.disposals[1]);
        assert_eq!((cents(&loss.gain_loss), cents(&loss.restricted)), ("-2000.0".to_string(), "2000.0".to_string()));
        assert_eq!((cents(&later.gain_loss), cents(&later.released), cents(&later.unusable)), ("2000.0".to_string(), "0.0".to_string(), "2000.0".to_string()));
        let mut f = Fifo::new(ireland());
        f.calculate(&sale("10000")).unwrap();
        assert_eq!((cents(&f.disposals[1].released), cents(&f.disposals[1].unusable)), ("2000.0".to_string(), "0.0".to_string()));
        // Outside the window (day 29 after): nothing restricted.
        let mut rows = sale("6000");
        rows[3].row.at = at(129);
        let mut f = Fifo::new(ireland());
        f.calculate(&rows).unwrap();
        assert!(f.disposals[0].restricted.is_zero());
    }

    /// D-TAX-IE-4WEEK: a CFEE walked after its day's fills takes effect then: it is matched with the purchase it follows
    /// (no loss, nothing restricted), even though its own time is earlier.
    #[test]
    fn a_fee_walked_after_its_fills_takes_effect_after_them() {
        let mut rows = vec![row(0, Kind::Buy, "ETH", "1", "4000", 0, "a"), row(1, Kind::Buy, "ETH", "0.1", "200", 400, "a"),
                            row(2, Kind::Fee, "ETH", "0.1", "200", 399, "a")];
        rows[2].row.at = At(at(400).0 - 3_600_000_000_000);
        let mut f = Fifo::new(ireland());
        f.calculate(&rows).unwrap();
        let fee = &f.disposals[0];
        assert_eq!((cents(&fee.cost_basis), cents(&fee.gain_loss), fee.recent, fee.restricted.is_zero()), ("200.0".to_string(), "0.0".to_string(), true, true));
    }

    /// D-TAX-IE-RING-FENCE: a purchase at the very instant of the loss, walked after it, buys again.
    #[test]
    fn a_purchase_at_the_same_instant_after_the_loss_restricts_it() {
        let rows = vec![row(0, Kind::Buy, "ETH", "1", "4000", 0, "a"), row(1, Kind::Sell, "ETH", "1", "2000", 100, "a"), row(2, Kind::Buy, "ETH", "1", "2100", 100, "a")];
        let mut f = Fifo::new(ireland());
        f.calculate(&rows).unwrap();
        assert_eq!(cents(&f.disposals[0].restricted), "2000.0");
    }

    /// D-TAX-IE-RING-FENCE: a whole restriction is the whole loss, to the cent (6 units, a loss of 2.015).
    #[test]
    fn a_whole_restriction_keeps_the_last_cent() {
        let rows = vec![row(0, Kind::Buy, "XRP", "6", "6", 0, "a"), row(1, Kind::Sell, "XRP", "6", "3.985", 100, "a"), row(2, Kind::Buy, "XRP", "6", "3.9", 101, "a")];
        let mut f = Fifo::new(ireland());
        f.calculate(&rows).unwrap();
        assert_eq!(f.disposals[0].restricted.to_s_f(), (&Dec::zero() - &f.disposals[0].gain_loss).unwrap().to_s_f());
    }

    /// D-TAX-IT-FEES: an own-coin fee's units leave at their share of the purchase's cost; a fiat fee joins no cost.
    #[test]
    fn ignored_fees_leave_at_their_share() {
        let mut rows = vec![row(0, Kind::Buy, "BTC", "1", "10000", 0, "a"), row(1, Kind::Buy, "ETH", "1", "2000", 1, "a")];
        (rows[0].row.fee_currency, rows[0].row.fee_amount) = (Some("BTC".into()), Some(d("0.01")));
        (rows[1].row.fee_currency, rows[1].row.fee_amount, rows[1].row.fee_fiat_value) = (Some("EUR".into()), Some(d("20")), d("20"));
        let mut f = Fifo::new(Options { fees_ignored_from: Some(at(0)), ..plain() });
        f.calculate(&rows).unwrap();
        assert_eq!((cents(&remaining(&f)), cents(&f.consumed)), ("11900.0".to_string(), "100.0".to_string()));
    }

    /// Sweden's options (mod.rs passes them for SE): one average per coin, swaps taxable, a swap's fee to the coin given.
    fn sweden() -> Options<'static> {
        Options { average_all: true, lost_kept: true, own_fee_disposed: true, defer_group_fees: true, swap_cost_to_disposed_from: Some(At(i64::MIN)), ..plain() }
    }
    /// (asset, amount, proceeds, cost, fee, gain) of each disposal, in cents.
    fn rows_of(f: &Fifo) -> Vec<(String, String, String, String, String, String)> {
        f.disposals.iter().map(|x| (x.asset.clone(), x.amount.to_s_f(), cents(&x.proceeds), cents(&x.cost_basis), cents(&x.fee), cents(&x.gain_loss))).collect()
    }
    fn held(f: &Fifo, asset: &str) -> (String, String) {
        let (mut units, mut cost) = (Dec::zero(), Dec::zero());
        for l in f.lots().filter(|(k, _)| k.1 == asset).flat_map(|(_, l)| l) { units = (&units + &l.amount).unwrap(); cost = (&cost + &(&l.amount * &l.cost_per_unit).unwrap()).unwrap(); }
        (units.to_s_f(), cents(&cost))
    }
    fn r6(a: &str, b: &str, c: &str, d: &str, e: &str, g: &str) -> (String, String, String, String, String, String) {
        (a.into(), b.into(), c.into(), d.into(), e.into(), g.into())
    }

    /// D-TAX-LOST-POOLED (`se_lost_kept`): a lost coin stays in the pool (2 @ 44,000 + 1 @ 33,000 = 3 @ 77,000); without the
    /// option it leaves at the average (2 @ 55,000).
    #[test]
    fn a_lost_coin_stays_in_the_pool() {
        let rows = vec![row(0, Kind::Buy, "ETH", "2", "44000", 0, "a"), row(1, Kind::Lost, "ETH", "1", "0", 1, "a"),
                        row(2, Kind::Buy, "ETH", "1", "33000", 2, "a"), row(3, Kind::Sell, "ETH", "1", "27500", 3, "a")];
        let mut f = Fifo::new(sweden());
        f.calculate(&rows).unwrap();
        assert_eq!(rows_of(&f), [r6("ETH", "1.0", "27500.0", "25666.67", "0.0", "1833.33")]);
        assert_eq!(held(&f, "ETH"), ("2.0".into(), "51333.33".into()));
        let mut f = Fifo::new(Options { lost_kept: false, ..sweden() });
        f.calculate(&rows).unwrap();
        assert_eq!(cents(&f.disposals[0].cost_basis), "27500.0");
    }

    /// D-TAX-COIN-FEE, acquisitions (`se_buy_fee_in_coin`): the gross unit at its value plus the fee's (333,300), then the
    /// fee's 0.01 disposed of at its value (3,300 / 3,333 / −33); 0.99 left at 329,967.
    #[test]
    fn an_own_coin_purchase_fee_is_a_cost_and_a_disposal() {
        let mut rows = vec![row(0, Kind::Buy, "BTC", "1", "330000", 0, "a"), row(1, Kind::Sell, "BTC", "0.99", "435600", 1, "a")];
        fee_in_own_coin(&mut rows[0], "0.01", "3300");
        let mut f = Fifo::new(sweden());
        f.calculate(&rows).unwrap();
        assert_eq!(rows_of(&f), [r6("BTC", "0.01", "3300.0", "3333.0", "0.0", "-33.0"), r6("BTC", "0.99", "435600.0", "329967.0", "0.0", "105633.0")]);
        assert!(f.disposals.iter().all(|x| x.uncovered.is_zero()));
    }

    /// `defer_group_fees` (`se_grouped_fee_first_id`): a fee row of the swap in the coin received, walked before the swap-in,
    /// waits for it: the swap bears its value (330,000 / 220,000 / 3,300 / 106,700) and it is a disposal of the ETH received
    /// (3,300 / 3,300 / 0), nothing uncovered.
    #[test]
    fn a_grouped_fee_row_before_its_swap_in_waits_for_it() {
        let mut fee = swap_leg(2, Kind::Fee, "ETH", "0.1", "3300", 1);
        fee.row.quote = None;
        let rows = vec![row(0, Kind::Buy, "BTC", "1", "220000", 0, "a"), swap_leg(1, Kind::SwapOut, "BTC", "1", "330000", 1), fee,
                        swap_leg(3, Kind::SwapIn, "ETH", "10", "330000", 1)];
        let mut f = Fifo::new(sweden());
        f.calculate(&rows).unwrap();
        assert_eq!(rows_of(&f), [r6("BTC", "1.0", "330000.0", "220000.0", "3300.0", "106700.0"), r6("ETH", "0.1", "3300.0", "3300.0", "0.0", "0.0")]);
        assert!(f.disposals.iter().all(|x| x.uncovered.is_zero()));
        assert_eq!(held(&f, "ETH"), ("9.9".into(), "326700.0".into()));
    }

    /// `defer_group_fees` (`se_fee_in_other_incoming_coin`, `_reversed`): an in-leg's fee in another coin the swap receives
    /// is spent after the last in-leg, either leg order: BTC 30,000 / 20,000 / 1,000 / 9,000; the SOL fee 1,000 / 1,000 / 0;
    /// SOL 9 at 9,000, ETH 1 at 20,000.
    #[test]
    fn an_in_leg_fee_in_another_incoming_coin_waits_for_it() {
        for eth_first in [true, false] {
            let mut eth = swap_leg(if eth_first { 2 } else { 3 }, Kind::SwapIn, "ETH", "1", "20000", 1);
            (eth.row.fee_currency, eth.row.fee_amount, eth.row.fee_fiat_value, eth.fee_asset) = (Some("SOL".into()), Some(d("1")), d("1000"), Some("SOL".into()));
            let sol = swap_leg(if eth_first { 3 } else { 2 }, Kind::SwapIn, "SOL", "10", "10000", 1);
            let mut rows = vec![row(0, Kind::Buy, "BTC", "1", "200000", 0, "a"), swap_leg(1, Kind::SwapOut, "BTC", "0.1", "30000", 1)];
            if eth_first { rows.extend([eth, sol]); } else { rows.extend([sol, eth]); }
            let mut f = Fifo::new(sweden());
            f.calculate(&rows).unwrap();
            assert_eq!(rows_of(&f), [r6("BTC", "0.1", "30000.0", "20000.0", "1000.0", "9000.0"), r6("SOL", "1.0", "1000.0", "1000.0", "0.0", "0.0")], "ETH first: {eth_first}");
            assert_eq!((held(&f, "SOL"), held(&f, "ETH")), (("9.0".into(), "9000.0".into()), ("1.0".into(), "20000.0".into())), "ETH first: {eth_first}");
        }
    }

    // --- A12-5: the swap fee's shares and the United Kingdom's identification -------------------------------------------

    fn pooled() -> Options<'static> {
        Options { average_all: true, lost_kept: true, own_fee_disposed: true, defer_group_fees: true, swap_fee_split: true,
                  swap_cost_to_disposed_from: Some(at(-10_000)), ..plain() }
    }
    fn utc_day(a: At) -> NaiveDate { a.utc().date_naive() }
    fn uk() -> Options<'static> { Options { uk: Some(Uk { day: &utc_day }), ..pooled() } }
    fn eth_cost(f: &Fifo) -> String { cents(&f.lots().filter(|(k, _)| k.1 == "ETH").map(|(_, l)| sum(l.iter().map(|x| &x.amount)).map(|_| l.iter().map(|x| (&x.amount * &x.cost_per_unit).unwrap()).fold(Dec::zero(), |a, b| (&a + &b).unwrap()))).next().unwrap().unwrap()) }

    /// D-TAX-GB-SWAP-FEE (CRYPTO22150): half a swap's fee to each side: an in-leg's own-coin fee (0.3 ETH, 300), an
    /// out-leg's fiat fee (100), and a fee row of the group (0.3 ETH, 300).
    #[test]
    fn a_swap_fee_is_split_both_ways() {
        let base = || vec![row(0, Kind::Buy, "BTC", "1", "20000", 0, "a"), swap_leg(1, Kind::SwapOut, "BTC", "1", "30000", 5), swap_leg(2, Kind::SwapIn, "ETH", "30", "30000", 5)];
        // In-leg fee: BTC fee 150; ETH acquired at 30,150, the fee's 0.3 disposed of at 301.50.
        let mut rows = base();
        fee_in_own_coin(&mut rows[2], "0.3", "300");
        let mut f = Fifo::new(pooled());
        f.calculate(&rows).unwrap();
        assert_eq!((cents(&f.disposals[0].fee), cents(&f.disposals[0].gain_loss)), ("150.0".into(), "9850.0".into()));
        assert_eq!((cents(&f.disposals[1].cost_basis), eth_cost(&f)), ("301.5".into(), "29848.5".into()));
        // Out-leg fee in cash: half (50) off the BTC disposal's fee onto the ETH's cost.
        let mut rows = base();
        (rows[1].row.fee_currency, rows[1].row.fee_amount, rows[1].row.fee_fiat_value) = (Some("GBP".into()), Some(d("100")), d("100"));
        let mut f = Fifo::new(pooled());
        f.calculate(&rows).unwrap();
        assert_eq!((cents(&f.disposals[0].fee), eth_cost(&f)), ("50.0".into(), "30050.0".into()));
        // A fee row of the group: as the in-leg's fee.
        let mut rows = base();
        let mut fee = swap_leg(3, Kind::Fee, "ETH", "0.3", "300", 5);
        fee.row.quote = None;
        rows.push(fee);
        let mut f = Fifo::new(pooled());
        f.calculate(&rows).unwrap();
        assert_eq!((cents(&f.disposals[0].fee), cents(&f.disposals[1].cost_basis), eth_cost(&f)), ("150.0".into(), "301.5".into(), "29848.5".into()));
    }

    fn ev(acq: bool, day: i64, units: &str) -> Event { Event { acq, uid: 0, ordinal: 0, asset: "ETH".into(), day: utc_day(at(day)), units: d(units) } }
    fn matched(i: &Identification, day: i64) -> Vec<(i64, String)> {
        i.matches.get(&("ETH".to_string(), utc_day(at(day)))).into_iter().flatten()
            .map(|(x, u)| ((*x - utc_day(at(0))).num_days(), u.to_s_f())).collect()
    }

    /// s. 105(1), s. 106A(4)–(5): the same day first, day 30 inside and 31 out, the earliest acquisition first, the earlier
    /// disposal first, and a same-day surplus left to an earlier disposal.
    #[test]
    fn identify_follows_the_statute() {
        let i = identify(vec![ev(false, 10, "1"), ev(true, 10, "0.4"), ev(true, 40, "1"), ev(true, 41, "1")]).unwrap();
        assert_eq!(matched(&i, 10), [(10, "0.4".into()), (40, "0.6".into())]);
        let i = identify(vec![ev(false, 10, "1"), ev(true, 41, "1")]).unwrap();
        assert!(matched(&i, 10).is_empty(), "day 31");
        let i = identify(vec![ev(false, 10, "2"), ev(true, 12, "1"), ev(true, 11, "0.5"), ev(true, 15, "1")]).unwrap();
        assert_eq!(matched(&i, 10), [(11, "0.5".into()), (12, "1.0".into()), (15, "0.5".into())]);
        let i = identify(vec![ev(false, 10, "1"), ev(false, 12, "1"), ev(true, 14, "1.5")]).unwrap();
        assert_eq!((matched(&i, 10), matched(&i, 12)), (vec![(14, "1.0".into())], vec![(14, "0.5".into())]));
        // gb_future_same_day_priority: the 14th's own disposal takes its purchase before the 10th's 30 days.
        let i = identify(vec![ev(false, 10, "1"), ev(true, 14, "1.5"), ev(false, 14, "1")]).unwrap();
        assert_eq!((matched(&i, 10), matched(&i, 14)), (vec![(14, "0.5".into())], vec![(14, "1.0".into())]));
    }

    /// D-TAX-GB-SAME-DAY: the day's acquisitions one acquisition, every disposal of the day at its average; the pool keeps
    /// 1 @ 10,000. D-TAX-GB-POOL: matched units never enter the pool.
    #[test]
    fn the_same_day_is_one_acquisition_and_one_disposal() {
        let rows = vec![row(0, Kind::Buy, "BTC", "1", "10000", 0, "a"), row(1, Kind::Buy, "BTC", "1", "20000", 10, "a"), row(2, Kind::Sell, "BTC", "1.5", "36000", 10, "a"),
                        row(3, Kind::Buy, "BTC", "1", "30000", 10, "a"), row(4, Kind::Sell, "BTC", "0.5", "13000", 10, "a")];
        let mut f = Fifo::new(uk());
        f.calculate(&rows).unwrap();
        let got: Vec<(&str, String, String)> = f.disposals.iter().map(|x| (x.rule.unwrap(), cents(&x.cost_basis), cents(&x.gain_loss))).collect();
        assert_eq!(got, [("same_day", "37500.0".into(), "-1500.0".into()), ("same_day", "12500.0".into(), "500.0".into())]);
        assert_eq!(cents(&remaining(&f)), "10000.0");
    }

    /// A disposal matched in full with nothing in the pool is covered and complete; one partly matched has only its rest
    /// uncovered, at zero.
    #[test]
    fn a_match_covers_what_the_pool_lacks() {
        let mut f = Fifo::new(uk());
        f.calculate(&[row(0, Kind::Sell, "ETH", "1", "3000", 5, "a"), row(1, Kind::Buy, "ETH", "1", "2800", 6, "a")]).unwrap();
        let x = &f.disposals[0];
        assert_eq!((f.disposals.len(), x.rule, cents(&x.cost_basis), x.complete, x.incomplete), (1, Some("bed_and_breakfast"), "2800.0".into(), true, false));
        let mut f = Fifo::new(uk());
        f.calculate(&[row(0, Kind::Sell, "ETH", "2", "6000", 5, "a"), row(1, Kind::Buy, "ETH", "1", "2800", 6, "a")]).unwrap();
        let (a, b) = (&f.disposals[0], &f.disposals[1]);
        assert_eq!((a.rule, cents(&a.cost_basis), a.complete, a.incomplete), (Some("bed_and_breakfast"), "2800.0".into(), true, false));
        assert_eq!((b.rule, cents(&b.cost_basis), b.uncovered.to_s_f(), b.complete, b.incomplete), (Some("section104"), "0.0".into(), "1.0".into(), false, true));
    }

    /// An assumed acquisition (an unpriced reward) marks the rows it is matched with incomplete; the pool's own row not.
    #[test]
    fn an_assumed_match_is_incomplete() {
        let mut reward = row(2, Kind::StakingReward, "ETH", "0.1", "0", 8, "a");
        (reward.row.price_missing, reward.row.value_missing) = (true, Some(true));
        let mut f = Fifo::new(uk());
        f.calculate(&[row(0, Kind::Buy, "ETH", "1", "1000", 0, "a"), row(1, Kind::Sell, "ETH", "1", "3000", 5, "a"), reward]).unwrap();
        let got: Vec<(&str, String, bool)> = f.disposals.iter().map(|x| (x.rule.unwrap(), cents(&x.cost_basis), x.incomplete)).collect();
        assert_eq!(got, [("bed_and_breakfast", "0.0".into(), true), ("section104", "900.0".into(), false)]);
    }

    /// Σ basis used + basis left = Σ cost acquired, through same-day and 30-day matches, the pool, a coin fee, a lost coin,
    /// an own-coin purchase fee and an oversold sale.
    #[test]
    fn the_identification_conserves_basis() {
        let mut rows = vec![row(0, Kind::Buy, "BTC", "2", "300", 0, "a"), row(1, Kind::Sell, "BTC", "1.5", "900", 3, "a"), row(2, Kind::Buy, "BTC", "0.7", "400", 3, "b"),
                            row(3, Kind::Fee, "BTC", "0.01", "5", 4, "b"), row(4, Kind::Buy, "BTC", "1", "700", 9, "a"), row(5, Kind::Lost, "BTC", "0.2", "0", 10, "a"),
                            row(6, Kind::Buy, "BTC", "3", "2100", 11, "a"), row(7, Kind::Sell, "BTC", "9", "9000", 12, "a"), row(8, Kind::Buy, "BTC", "0.3", "333", 20, "b")];
        fee_in_own_coin(&mut rows[6], "0.03", "21");
        let acquired = sum([d("300"), d("400"), d("700"), d("2121"), d("333")].iter()).unwrap();
        let mut f = Fifo::new(uk());
        f.calculate(&rows).unwrap();
        let used = sum(f.disposals.iter().map(|x| &x.cost_basis)).unwrap();
        let gap = (&(&(&used + &f.consumed).unwrap() + &remaining(&f)).unwrap() - &acquired).unwrap();
        assert!(gap.round(2).unwrap().is_zero(), "{} off", gap.to_s_f());
        assert!(f.disposals.iter().any(|x| x.rule == Some("same_day")) && f.disposals.iter().any(|x| x.rule == Some("bed_and_breakfast")));
    }

    /// r1 item 6: proceeds 1.005 and basis 0.004 over a same-day row and a pool row: each row to the cent, the last taking
    /// the rounded rest, every row reconciled.
    #[test]
    fn a_disposals_rows_settle_in_cents() {
        let rows = vec![row(0, Kind::Buy, "BTC", "0.5", "0.002", 0, "a"), row(1, Kind::Buy, "BTC", "0.5", "0.002", 1, "a"), row(2, Kind::Sell, "BTC", "1", "1.005", 1, "a")];
        let mut f = Fifo::new(uk());
        f.calculate(&rows).unwrap();
        let x = &f.disposals;
        assert_eq!(x.iter().map(|r| r.rule.unwrap()).collect::<Vec<_>>(), ["same_day", "section104"]);
        for r in x {
            for v in [&r.proceeds, &r.cost_basis, &r.fee, &r.gain_loss] { assert_eq!(v.round(2).unwrap(), *v); }
            assert_eq!(r.gain_loss, (&(&r.proceeds - &r.cost_basis).unwrap() - &r.fee).unwrap());
        }
        assert_eq!(sum(x.iter().map(|r| &r.proceeds)).unwrap(), d("1.005").round(2).unwrap());
        assert_eq!(sum(x.iter().map(|r| &r.cost_basis)).unwrap(), d("0.004").round(2).unwrap());
    }

    /// The second walk refuses when its events are not the first walk's.
    #[test]
    fn walks_with_different_events_are_refused() {
        let rows = vec![row(0, Kind::Buy, "BTC", "1", "100", 0, "a"), row(1, Kind::Sell, "BTC", "1", "200", 1, "a")];
        let mut f = Fifo::new(uk());
        f.uk.ident = Some(identify(vec![ev(true, 0, "1")]).unwrap());
        assert!(matches!(f.calculate(&rows), Err(FiguresError::Data(_))));
    }

    /// D-TAX-GB-UNSUPPORTED-ACTION: a split between a disposal and its 30-day purchase is noted; one after the pair not.
    #[test]
    fn a_split_within_a_matched_pair_is_noted() {
        let walk = |split_day: i64| {
            let rows = vec![row(0, Kind::Buy, "ETH", "1", "1000", 0, "a"), row(1, Kind::Sell, "ETH", "1", "3000", 5, "a"),
                            row(2, Kind::Adjustment, "ETH", "1", "0", split_day, "a"), row(3, Kind::Buy, "ETH", "1", "2800", 9, "a")];
            let mut rows = rows;
            rows.sort_by_key(|t| t.row.at.0);
            let mut f = Fifo::new(uk());
            f.calculate(&rows).unwrap();
            f.unsupported.len()
        };
        assert_eq!((walk(7), walk(20)), (1, 0));
    }


    /// `Options::pvct_from` (A12-6 r1 item 2, r2 item 4): l. 220 opens at the lots held (the €1,000 lot sold before), a swap
    /// moves units and adds nothing, a lost coin leaves the units and the sum, a third coin's fee is no spending, an
    /// acquisition whose own-coin fee takes every unit still spent its €10, and a fiat-funded swap-in spent its cash.
    #[test]
    fn pvct_records_the_acquisition_price_and_the_units_before_each_cession() {
        let grouped = |mut t: Tx, g: &str| { t.row.group = Some(g.into()); t.row.quote = None; t.fiat_exit = false; t };
        let mut third = row(7, Kind::Buy, "SOL", "10", "500", 8, "a");
        (third.row.fee_currency, third.row.fee_amount, third.row.fee_fiat_value, third.fee_asset) = (Some("ETH".into()), Some(d("0.1")), d("30"), Some("ETH".into()));
        let mut eaten = row(8, Kind::Buy, "ETH", "0.004", "10", 9, "a");
        (eaten.row.fee_currency, eaten.row.fee_amount, eaten.row.fee_fiat_value) = (Some("ETH".into()), Some(d("0.004")), d("10"));
        let mut cash_in = grouped(row(9, Kind::SwapIn, "SOL", "5", "200", 10, "a"), "k");
        cash_in.row.swap_fiat_cost = Some(d("200"));
        let rows = vec![row(0, Kind::Buy, "BTC", "1", "1000", 0, "a"), row(1, Kind::Buy, "BTC", "1", "3000", 1, "a"), row(2, Kind::Sell, "BTC", "1", "2000", 2, "a"),
                        grouped(row(3, Kind::SwapOut, "BTC", "0.5", "2000", 6, "a"), "g"), grouped(row(4, Kind::SwapIn, "ETH", "10", "2000", 6, "a"), "g"),
                        row(5, Kind::Lost, "ETH", "1", "0", 7, "a"), third, eaten, cash_in, row(10, Kind::Sell, "SOL", "15", "900", 11, "a")];
        let mut f = Fifo::new(Options { swaps_taxable: false, pvct_from: Some(at(5)), ..plain() });
        f.calculate(&rows).unwrap();
        assert_eq!(f.pvct.opening.as_ref().map(Dec::to_s_f).as_deref(), Some("3000.0"));
        assert_eq!(f.pvct.points.len(), 1, "a point before the 2019-on cession only");
        let p = &f.pvct.points[0];
        assert_eq!((p.uid, p.gross.to_s_f(), p.uncertain), (10, "3710.0".to_string(), false));
        let held: Vec<(String, String)> = p.held.iter().map(|(a, _, _, u)| (a.clone(), u.to_s_f())).collect();
        assert_eq!(held, [("BTC".to_string(), "0.5".to_string()), ("ETH".into(), "8.9".into()), ("SOL".into(), "15.0".into())]);
        // An unpriced acquisition after the instant makes every later cession uncertain.
        let mut unpriced = row(1, Kind::Airdrop, "SOL", "10", "0", 6, "a");
        (unpriced.row.price_missing, unpriced.row.value_missing) = (true, Some(true));
        let mut f = Fifo::new(Options { swaps_taxable: false, pvct_from: Some(at(5)), ..plain() });
        f.calculate(&[row(0, Kind::Buy, "BTC", "1", "1000", 0, "a"), unpriced, row(2, Kind::Sell, "BTC", "1", "2000", 7, "a")]).unwrap();
        assert!(f.pvct.points[0].uncertain);
    }


    /// Delisted coins (Codex r2): a valid link from unidentified units on one account into another account's label moves
    /// their lots under the arrival identity, pooled and per wallet: the sale there is covered at the bought cost.
    #[test]
    fn a_link_into_another_label_carries_its_basis() {
        for per_venue_from in [None, Some(at(0))] {
            let mut buy = row(0, Kind::Buy, "ZZZ", "1", "100", 0, "a");
            buy.asset = "unknown:-1:ZZZ".into();
            let mut out = row(1, Kind::Withdrawal, "ZZZ", "1", "0", 1, "a");
            out.asset = "unknown:-1:ZZZ".into();
            (out.row.linked, out.row.to_exchange, out.row.to_account) = (true, Some("b".into()), Some("b".bytes().fold(0, |a, b| a * 31 + i64::from(b))));
            out.to_asset = Some("unknown:-2:ZZZ".into());
            let mut inn = row(2, Kind::Deposit, "ZZZ (unidentified on b)", "1", "0", 1, "b");
            inn.asset = "unknown:-2:ZZZ".into();
            inn.row.linked = true;
            let mut sold = row(3, Kind::Sell, "ZZZ (unidentified on b)", "1", "200", 2, "b");
            sold.asset = "unknown:-2:ZZZ".into();
            let mut f = Fifo::new(Options { per_venue_from, ..not_taxable() });
            f.calculate(&[buy, out, inn, sold]).unwrap();
            let d = &f.disposals[0];
            assert_eq!((d.cost_basis.to_s_f(), d.uncovered.to_s_f()), ("100.0".to_string(), "0.0".to_string()), "per venue from {per_venue_from:?}");
        }
    }

    /// r4 item 2, r5 item 3: under `pvct_from` a linked deposit's attached fee (own coin, third coin) leaves the units the next
    /// cession sees, beside the transfer's inferred network fee; nothing is spent. A swap leg of a fiat group with no cash
    /// value makes the state uncertain (r5 item 2).
    #[test]
    fn pvct_linked_deposit_fees_leave_the_units() {
        let mut out = row(2, Kind::Withdrawal, "BTC", "1", "0", 2, "a");
        (out.row.linked, out.row.transfer_fee, out.row.to_exchange, out.row.to_account) = (true, Some(d("0.0005")), Some("b".into()), Some("b".bytes().fold(0, |a, b| a * 31 + i64::from(b))));
        let mut inn = row(3, Kind::Deposit, "BTC", "0.9995", "0", 2, "b");
        inn.row.linked = true;
        (inn.row.fee_currency, inn.row.fee_amount) = (Some("BTC".into()), Some(d("0.001")));
        let mut eth_in = row(5, Kind::Deposit, "ETH", "1", "0", 4, "b");
        eth_in.row.linked = true;
        (eth_in.row.fee_currency, eth_in.row.fee_amount, eth_in.fee_asset) = (Some("SOL".into()), Some(d("0.5")), Some("SOL".into()));
        let rows = vec![row(0, Kind::Buy, "BTC", "1", "1000", 0, "a"), row(1, Kind::Buy, "SOL", "10", "100", 0, "a"), out, inn,
                        row(4, Kind::Buy, "ETH", "1", "50", 3, "a"), eth_in, row(6, Kind::Sell, "BTC", "0.1", "200", 5, "b")];
        let mut f = Fifo::new(Options { swaps_taxable: false, pvct_from: Some(at(0)), ..plain() });
        f.calculate(&rows).unwrap();
        let p = &f.pvct.points[0];
        let held: Vec<(String, String)> = p.held.iter().map(|(a, _, _, u)| (a.clone(), u.to_s_f())).collect();
        // BTC 1 − 0.0005 network − 0.001 attached = 0.9985; SOL 10 − 0.5; ETH 1 (the transfer moved it, nothing spent).
        assert_eq!(held, [("BTC".to_string(), "0.9985".to_string()), ("ETH".into(), "1.0".into()), ("SOL".into(), "9.5".into())]);
        assert_eq!((p.gross.to_s_f(), p.uncertain), ("1150.0".to_string(), false));
        let mut lost = row(1, Kind::SwapIn, "ETH", "1", "0", 1, "a");
        (lost.row.group, lost.cash_group) = (Some("g".into()), true);
        let mut f = Fifo::new(Options { swaps_taxable: false, pvct_from: Some(at(0)), ..plain() });
        f.calculate(&[row(0, Kind::Buy, "BTC", "1", "1000", 0, "a"), lost, row(2, Kind::Sell, "BTC", "1", "2000", 2, "a")]).unwrap();
        assert!(f.pvct.points[0].uncertain, "a fiat group's leg with no cash value");
    }

}
