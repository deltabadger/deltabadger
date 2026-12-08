//! What the tracker walk costs on the shapes that took real accounts past the walk's budget, and that the arithmetic
//! that made it cheaper changed no figure.
//! - A fiat pot spent from thousands of times (Kraken's EUR legs, a EUR-quoted DCA): every spend divides the pot's dollar
//!   basis pro rata, and 2.x's quotient keeps sixteen digits more than the basis had, so the basis grows with every
//!   spend. The figures keep every digit; what must not grow is the cost of each division (`Dec::div`).
//! - A coin with many lots leaving for nothing thousands of times (unlinked withdrawals): the basis each one releases.
//!
//! The pinned figures are what the walk stated before either change, to the digit.
#![cfg(unix)]
mod common;
use deltabadger::figures::budget::{self, Limits};
use deltabadger::figures::dec::Dec;
use deltabadger::tracker::jobs::{self, WALK};
use deltabadger::tracker::prices::{Fetch, Fetcher, PriceService};
use deltabadger::tracker::walk::{self, Walked};
use rusqlite::{params, Connection};

const BUY: i64 = 0;
const SWAP_IN: i64 = 2;
const SWAP_OUT: i64 = 3;
const DEPOSIT: i64 = 4;
const WITHDRAWAL: i64 = 5;

struct NoPrices;
impl Fetcher for NoPrices {
    fn range(&mut self, _: &Fetch, _: &std::collections::HashSet<chrono::NaiveDate>) -> Result<Vec<(chrono::NaiveDate, Dec)>, String> { Ok(vec![]) }
}

fn day(n: i64) -> chrono::NaiveDate { chrono::NaiveDate::from_ymd_opt(2024, 1, 1).unwrap() + chrono::Days::new(n as u64) }

/// One account on a Kraken key (`common::install_alpaca`'s, re-pointed), and its ledger rows.
struct Ledger { _dir: tempfile::TempDir, c: Connection, user: i64, exchange: i64, key: i64, rows: usize }
impl Ledger {
    fn new() -> Ledger {
        let (dir, o, s) = common::install_alpaca();
        drop(o);
        let c = Connection::open(dir.path().join("production.sqlite3")).unwrap();
        c.execute("INSERT INTO exchanges (type, name, created_at, updated_at) VALUES ('Exchanges::Kraken', 'Kraken', '2026-01-01', '2026-01-01')", []).unwrap();
        let exchange = c.last_insert_rowid();
        c.execute("UPDATE api_keys SET exchange_id = ?1 WHERE id = ?2", params![exchange, s.api_key_id]).unwrap();
        c.execute_batch("BEGIN").unwrap();
        Ledger { _dir: dir, c, user: s.user_id, exchange, key: s.api_key_id, rows: 0 }
    }
    fn row(&mut self, kind: i64, base: &str, amount: &str, group: Option<&str>, at: i64) { self.row_at(kind, base, amount, None, group, at, self.rows as i64 + 1) }
    /// A row at a second of its own day (legs of one swap share theirs).
    #[allow(clippy::too_many_arguments)] // one ledger row's columns
    fn row_at(&mut self, kind: i64, base: &str, amount: &str, quote: Option<(&str, &str)>, group: Option<&str>, at: i64, second: i64) {
        self.rows += 1;
        self.c.prepare_cached("INSERT INTO account_transactions (user_id, exchange_id, api_key_id, entry_type, base_currency, base_amount, quote_currency, quote_amount, \
            group_id, tx_id, transacted_at, raw_data, manual_values, created_at, updated_at) \
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, '{}', '{}', '2026-09-01 00:00:00', '2026-09-01 00:00:00')").unwrap()
            .execute(params![self.user, self.exchange, self.key, kind, base, amount, quote.map(|q| q.0), quote.map(|q| q.1), group, format!("t-{}", self.rows),
                             format!("{} {:02}:{:02}:{:02}", day(at), second / 3600 % 24, second / 60 % 60, second % 60)]).unwrap();
    }
    /// A coin bought with euros, fee-free.
    fn buy(&mut self, coin: &str, units: &str, euros: &str, at: i64) { self.row_at(BUY, coin, units, Some(("EUR", euros)), None, at, self.rows as i64 + 1) }
    fn rate(&self, at: i64, usd_per_eur: &str) {
        self.c.execute("INSERT INTO fx_rates (currency, date, rate) VALUES ('USD', ?1, ?2)", params![day(at).to_string(), usd_per_eur]).unwrap();
    }
    fn price(&self, coin: &str, at: i64, usd: &str) {
        self.c.execute("INSERT INTO historical_prices (asset, currency, date, price) VALUES (?1, 'USD', ?2, ?3)", params![coin, day(at).to_string(), usd]).unwrap();
    }
    /// The walk (`Ledger.scopes`) under `limits`, and the steps it took.
    fn walk(&self, limits: Limits) -> (Result<Walked, String>, u64) {
        if !self.c.is_autocommit() { self.c.execute_batch("COMMIT").unwrap(); }
        let free = Limits { steps: u64::MAX / 4, held: u64::MAX / 4 };
        let inputs = budget::scope(free, || jobs::load_inputs(&self.c, self.user)).0.unwrap();
        let now: chrono::DateTime<chrono::Utc> = "2026-09-20T03:00:00Z".parse().unwrap();
        let at = deltabadger::figures::at::At::from_utc(now).unwrap();
        let (out, used) = budget::scope(limits, || {
            let mut none = NoPrices;
            let mut ps = PriceService::new(&inputs.reference, &inputs.fx, now.date_naive(), &mut none);
            walk::scopes(&inputs.rows, &inputs.deposits, &mut ps, at).map_err(jobs::message)
        });
        (out, used.steps)
    }
}

/// Eight decimals of no particular value, so the quotients run long as real ones do.
fn units(n: u64) -> String { format!("{}.{:08}", n / 100_000_000, n % 100_000_000) }

/// Two credits of euros at different rates, then `spends` coin buys paid from them.
fn euro_pot(spends: usize) -> Ledger {
    let mut l = Ledger::new();
    for d in 0..40 { l.rate(d, &units(99_512_345 + 7_919 * d as u64)); l.price("BTC", d, &units(4_000_012_345_678 + 104_729 * d as u64)); }
    l.row(DEPOSIT, "EUR", "1000.12345678", None, 0);
    l.row(DEPOSIT, "EUR", "5000.87654321", None, 1);
    for i in 0..spends {
        let euros = 10_000_001 + 7_919 * i as u64;
        l.buy("BTC", &units(euros / 40_000 + 1), &units(euros), 2 + (i % 38) as i64);
    }
    l
}

/// The fiat pot's basis keeps every digit 2.x gave it; its divisions cost what the quotient is long, not its square:
/// the walk's steps grow with the square of the spends, not their cube, and four thousand spends fit a third of a job.
#[test]
fn a_fiat_pot_spent_thousands_of_times_walks_in_quadratic_steps() {
    let third = Limits { steps: WALK.steps / 3, held: WALK.held };
    let mut steps = vec![];
    for spends in [1_000, 2_000, 4_000] {
        let (out, used) = euro_pot(spends).walk(third);
        let w = out.unwrap_or_else(|e| panic!("{spends} spends: {e}"));
        let basis = w.whole.cash_basis.iter().find(|(c, _)| c == "EUR").map(|(_, b)| b.to_s_f()).unwrap_or_default();
        println!("{spends} spends: {used} steps, the EUR basis {} digits", basis.len());
        steps.push(used);
    }
    assert!(steps[1] * 10 <= steps[0] * 45 && steps[2] * 10 <= steps[1] * 45, "{steps:?}");
}

/// Codex r1's history: €1 at $0.995, €100 at $1; 54 times a €1 buy and a €1 deposit at $1; then the €101 left spent.
/// Exactly half a cent is realised, shown as a cent, and nothing is left in the emptied pot. Pinned to the digit.
#[test]
fn an_emptied_pot_realises_what_it_did() {
    let mut l = Ledger::new();
    for d in 0..5 { l.rate(d, if d == 0 { "0.995" } else { "1" }); l.price("BTC", d, "40000"); }
    l.row(DEPOSIT, "EUR", "1", None, 0);
    l.row(DEPOSIT, "EUR", "100", None, 1);
    for _ in 0..54 {
        l.buy("BTC", "0.000025", "1", 2);
        l.row(DEPOSIT, "EUR", "1", None, 2);
    }
    l.buy("BTC", "0.002525", "101", 3);
    let w = l.walk(WALK).0.unwrap();
    assert_eq!(w.whole.realised.to_s_f(), PINNED_REALISED);
    assert_eq!(format!("{:?}", w.whole.cash_basis.iter().map(|(c, b)| (c.clone(), b.to_s_f())).collect::<Vec<_>>()), PINNED_CASH_BASIS);
}
const PINNED_REALISED: &str = "0.005";
const PINNED_CASH_BASIS: &str = "[]";

/// The same history with the buys turned into withdrawals out of the account, and a dollar deposit of half a hundred
/// millionth of a cent beside it: what went in, to the digit (the backfill's `invested_usd` rounds it to eight places).
#[test]
fn money_in_from_an_emptied_pot_is_what_it_was() {
    let mut l = Ledger::new();
    for d in 0..5 { l.rate(d, if d == 0 { "0.995" } else { "1" }); }
    l.row(DEPOSIT, "EUR", "1", None, 0);
    l.row(DEPOSIT, "EUR", "100", None, 1);
    for _ in 0..54 {
        l.row(WITHDRAWAL, "EUR", "1", None, 2);
        l.row(DEPOSIT, "EUR", "1", None, 2);
    }
    l.row(WITHDRAWAL, "EUR", "101", None, 3);
    l.row(DEPOSIT, "USD", "0.000000005", None, 3);
    let w = l.walk(WALK).0.unwrap();
    let terms: Vec<String> = w.terms.iter().map(|t| t.amount.to_s_f()).collect();
    assert_eq!(w.whole.total_invested.to_s_f(), PINNED_INVESTED);
    assert_eq!(w.whole.total_invested.round(8).unwrap().to_s_f(), PINNED_INVESTED_8);
    assert_eq!((terms.len(), fnv(&terms.join(","))), (112, 0x7d16_fee0_bb68_0c7c), "every term, to the digit");
    assert_eq!(terms[..4], ["0.995", "100.0", "-0.9999504950495049504950495049505", "1.0"]);
}
const PINNED_INVESTED: &str = "0.000000005";
const PINNED_INVESTED_8: &str = "0.00000001";

/// FNV-1a: a digest of a long text that is the same on every machine and toolchain.
fn fnv(text: &str) -> u64 { text.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)) }

/// Four hundred lots of long costs (each swapped whole forty times, each hop a quotient sixteen digits longer), then
/// `leaving` withdrawals out of the account, each released from the lots it leaves.
fn swap_chain(leaving: u64) -> (Walked, u64) {
    let mut l = Ledger::new();
    const HOPS: usize = 40;
    let coins: Vec<String> = (0..=HOPS).map(|n| format!("X{n:02}")).collect();
    for d in 0..60 { for (s, coin) in coins.iter().enumerate() { l.price(coin, d, &units(300_012_345_678 + 7_919 * d as u64 + 104_729 * s as u64)); } }
    for i in 0..400u64 { l.row_at(BUY, &coins[0], &units(1_000_003 + 31 * i), Some(("USD", &units(3_000_012_347 + 104_729 * i))), None, 0, i as i64 + 1); }
    let mut held = (0..400u64).map(|i| 1_000_003 + 31 * i).sum::<u64>();
    for n in 0..HOPS {
        let (group, second) = (format!("swap-{n}"), l.rows as i64 + 1);
        l.row_at(SWAP_OUT, &coins[n], &units(held), None, Some(&group), 1, second);
        held = held + 17 + n as u64;
        l.row_at(SWAP_IN, &coins[n + 1], &units(held), None, Some(&group), 1, second);
    }
    for i in 0..leaving { l.row(WITHDRAWAL, &coins[HOPS], &units(1_009 + i % 97), None, 3 + (i % 50) as i64); }
    let (out, used) = l.walk(Limits { steps: WALK.steps / 3, held: WALK.held });
    (out.unwrap(), used)
}

/// Coins that leave for nothing take the basis of the lots they leave from, and no more work than those lots: a coin
/// with hundreds of lots is not summed whole for each withdrawal (a Binance account's fee rows made that the walk).
#[test]
fn coins_leaving_for_nothing_cost_the_lots_they_leave() {
    let (_, few) = swap_chain(1_000);
    let (w, many) = swap_chain(3_000);
    let each = (many - few) / 2_000;
    println!("{few} and {many} steps: {each} a withdrawal");
    let terms: Vec<String> = w.terms.iter().map(|t| t.amount.to_s_f()).collect();
    assert_eq!(w.whole.realised.to_s_f(), PINNED_SWAP_REALISED);
    assert_eq!((terms.len(), fnv(&terms.join(","))), PINNED_SWAP_TERMS, "every term, to the digit");
    assert!(each <= 20_000, "{each} steps a withdrawal"); // summing every lot twice: 1,309,157
}
const PINNED_SWAP_REALISED: &str = "0.0";
const PINNED_SWAP_TERMS: (usize, u64) = (3_480, 14_264_280_849_821_351_332);
