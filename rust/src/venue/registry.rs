//! One static row per venue this build knows (plan VB §1.1): the metadata 2.x's Exchange subclasses answer
//! (`name`, `name_id`, `requires_passphrase?`, the rules table) and, field by field, what Rust has ported for it. An
//! `Option` that is `None` is not ported: the venue's keys get no job, no check and no wizard step. A row implies
//! nothing beyond its fields. Every list that used to name the venues (the sync lists, the wizard's, the engine's
//! admission, the key check's) is read from here; the per-venue code stays where it is, picked by the typed fields.
use crate::engine::venue_rules::{self, VenueRules};

/// How a key's balances are synced (`sync::balances`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BalanceSync { Alpaca, Kraken, Binance, Kucoin, Bitvavo, Gemini, Bitget, Mexc, Hyperliquid, Bybit, Bitrue, Coinbase, Bingx, Okx }

/// How a key's ledger is synced (`sync::ledger`, `sync::binance_ledger` (Binance and Binance.US, each its own sources),
/// `sync::kraken_ledger`, `sync::kucoin_ledger`, `sync::bitvavo_ledger`, `sync::gemini_ledger`, `sync::bitget_ledger`, `sync::mexc_ledger`, `sync::hyperliquid_ledger`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LedgerSync { Alpaca, Kraken, Binance, Kucoin, Bitvavo, Gemini, Bitget, Mexc, Hyperliquid, Bybit, Bitrue, Coinbase, Bingx, Okx }

/// How a key is checked (ApiKey#get_validity): Alpaca's account read (`settings::validator::check`), or the venue's own
/// request sequence (`settings::key_check`) through its proxy. Binance.US's is its own (an account read,
/// then a cancel probe), on Binance's wire. Bitvavo's reads the balance, then probes a cancel, for a reading key too. Bitget's
/// probes a cancel (a withdrawal key reads its assets; a reading key its balances). MEXC's reads the account's canTrade,
/// and for a reading key the deposit history too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyCheck { Alpaca, Kraken, Binance, BinanceUs, Kucoin, Bitvavo, Gemini, Bitget, Mexc, Hyperliquid, Bybit, Bitrue, Coinbase, Bingx, Okx }

/// Which market data the figures read for the venue's bots (figures::page_market).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Figures {
    /// Prices and candles.
    Alpaca,
    /// allTickers prices and market candles.
    Kucoin,
    /// ticker/price prices and klines candles (Binance and Binance.US alike, each at its own host and proxy).
    Binance,
    /// Ticker prices (bulk, then per pair) and OHLC candles.
    Kraken,
    /// ticker/price prices and klines candles walked in 500-kline windows.
    Mexc,
    /// ticker/24hr prices and market/kline candles read back from now (fromIdx).
    Bitrue,
    /// market/ticker prices and the most recent 1000 klines.
    Bingx,
    /// ticker/price prices and candles read back from now (`end`), 1440 a page.
    Bitvavo,
    /// market/tickers prices and market/candles walked forward from the start, 1000 a page.
    Bitget,
    /// market/tickers prices and market/kline candles walked forward from the start, 1000 a page.
    Bybit,
    /// pricefeed prices and the one fixed recent window /v2/candles serves, kept from the start on.
    Gemini,
    /// allMids prices (POST /info, kept to the available listings) and one candleSnapshot from the start to now.
    Hyperliquid,
    /// market/products prices and candles in windows of 350 periods walked forward from the start.
    Coinbase,
    /// market/tickers prices and history-candles read back from now (`after`), 300 a page.
    Okx,
}

impl Figures {
    pub fn candles(self) -> bool { matches!(self, Self::Alpaca | Self::Kucoin | Self::Binance | Self::Kraken | Self::Mexc | Self::Bitrue | Self::Bingx | Self::Bitvavo | Self::Bitget | Self::Bybit | Self::Gemini | Self::Hyperliquid | Self::Coinbase | Self::Okx) }
}

pub struct Row {
    /// Withdrawal read contract; sending is controlled by the per-venue L gate in `withdraws`.
    pub withdrawals: Option<super::withdrawal::Kind>,
    pub withdraws: bool,
    pub fee_on_top: Option<bool>,
    /// exchanges.type.
    pub exchange_type: &'static str,
    /// The venue as messages name it (VenueRules::name where it trades; the label of its transport's stderr lines).
    pub name: &'static str,
    /// Exchange#name_id, also ExchangeProxy's name (`proxy_<name_id>`, `PROXY_<NAME_ID>`).
    pub name_id: &'static str,
    /// The API host its clients send to (Alpaca's host is per key: `alpaca::Urls`).
    pub base: &'static str,
    /// The engine's rules where it trades.
    pub rules: Option<&'static VenueRules>,
    /// Exchange#requires_passphrase?.
    pub passphrase: bool,
    /// Its trading adapter reads the exchange's tickers (`binance::Pairs`) when the factory builds it.
    pub needs_pairs: bool,
    pub trades: bool,
    pub balances: Option<BalanceSync>,
    pub ledger: Option<LedgerSync>,
    pub key_check: Option<KeyCheck>,
    /// The wizard and settings take its keys (every other venue's key route is a named refusal).
    pub wizard: bool,
    pub figures: Option<Figures>,
    /// `Venue::candles` reproduces Exchange#get_indicator_candles here, recorded (tests/candles.rs): what the candle
    /// conditions (price drop, moving average, RSI) need before eligibility admits them on this venue.
    pub condition_candles: bool,
    /// A stock broker: its pairs are stocks and ETFs quoted in USD (Alpaca's crypto beside them), its rows in the tracker and
    /// tax are a stock venue's. What only Alpaca does (its API, cash lending, its German report) is not read from here.
    pub stocks: bool,
    /// Whether this build sells there. False: market buys of stocks for a USD amount and nothing else (`buy_only_refusal`,
    /// which `placement::dispatch` asks last), no withdrawals, no order without a bot.
    pub sells: bool,
    /// Its key's passphrase is the Paper/Live switch, not a word the user types.
    pub paper_live: bool,
    /// Its sandbox drops its history: a paper key there is fresh by its balances alone (`staleness::ledger_stale`).
    pub sandbox_resets: bool,
}

pub static ROWS: [Row; 15] = [
    Row { withdrawals: None, withdraws: false, fee_on_top: None, exchange_type: crate::sync::ALPACA, name: "Alpaca", name_id: "alpaca", base: "", rules: Some(&venue_rules::ALPACA), passphrase: true,
          needs_pairs: false, trades: true, balances: Some(BalanceSync::Alpaca), ledger: Some(LedgerSync::Alpaca), key_check: Some(KeyCheck::Alpaca),
          wizard: true, figures: Some(Figures::Alpaca), condition_candles: true, stocks: true, sells: true, paper_live: true, sandbox_resets: false },
    // D-RULE-KRAKEN-NO-LIVE-FIXTURE: the 2026-10-29 owner ruling waives G-LIVE using E2's offline G0 tests
    // and X0's recorded 2.x classifier cells. Fee semantics, the live WithdrawStatus shape and a live max_fee
    // refusal remain unproven; fee_on_top stays None so sizing reserves the fee conservatively.
    Row { withdrawals: Some(super::withdrawal::Kind::Kraken), withdraws: true, fee_on_top: None, exchange_type: "Exchanges::Kraken", name: "Kraken", name_id: "kraken", base: super::kraken::URL, rules: Some(&venue_rules::KRAKEN), passphrase: false,
          needs_pairs: false, trades: true, balances: Some(BalanceSync::Kraken), ledger: Some(LedgerSync::Kraken), key_check: Some(KeyCheck::Kraken), wizard: true, figures: Some(Figures::Kraken), condition_candles: true, stocks: false, sells: true, paper_live: false, sandbox_resets: false },
    // D-RULE-BINANCE-NO-LIVE-FIXTURE: the G-LIVE fixture is waived as for Kraken (owner rule: no live tests on user money),
    // from E1/E3's offline G0 tests through the real adapter and X0's recorded 2.x classifier cells. Unproven:
    // whether withdrawFee is charged on top of amount, and the live
    // withdraw/history shape for our withdrawOrderId. fee_on_top stays None so sizing reserves the fee conservatively.
    Row { withdrawals: Some(super::withdrawal::Kind::Binance), withdraws: true, fee_on_top: None, exchange_type: super::binance::BINANCE, name: "Binance", name_id: "binance", base: super::binance::URL, rules: Some(&venue_rules::BINANCE),
          passphrase: false, needs_pairs: true, trades: true, balances: Some(BalanceSync::Binance), ledger: Some(LedgerSync::Binance),
          key_check: Some(KeyCheck::Binance), wizard: true, figures: Some(Figures::Binance), condition_candles: true, stocks: false, sells: true, paper_live: false, sandbox_resets: false },
    // Binance configured (Exchanges::BinanceUs < Exchanges::Binance): BinanceVenue at US_URL with its own rules row, its own
    // key check, and its ledger's own source list (binance_ledger).
    Row { withdrawals: None, withdraws: false, fee_on_top: None, exchange_type: super::binance::BINANCE_US, name: "Binance.US", name_id: "binance_us", base: super::binance::US_URL, rules: Some(&venue_rules::BINANCE_US),
          passphrase: false, needs_pairs: true, trades: true, balances: Some(BalanceSync::Binance), ledger: Some(LedgerSync::Binance),
          key_check: Some(KeyCheck::BinanceUs), wizard: true, figures: Some(Figures::Binance), condition_candles: true, stocks: false, sells: true, paper_live: false, sandbox_resets: false },
    Row { withdrawals: None, withdraws: false, fee_on_top: None, exchange_type: super::kucoin::KUCOIN, name: "KuCoin", name_id: "kucoin", base: super::kucoin::URL, rules: Some(&venue_rules::KUCOIN),
          passphrase: true, needs_pairs: true, trades: true, balances: Some(BalanceSync::Kucoin), ledger: Some(LedgerSync::Kucoin),
          key_check: Some(KeyCheck::Kucoin), wizard: true, figures: Some(Figures::Kucoin), condition_candles: true, stocks: false, sells: true, paper_live: false, sandbox_resets: false },
    Row { withdrawals: None, withdraws: false, fee_on_top: None, exchange_type: super::bitvavo::BITVAVO, name: "Bitvavo", name_id: "bitvavo", base: super::bitvavo::URL, rules: Some(&venue_rules::BITVAVO),
          passphrase: false, needs_pairs: true, trades: true, balances: Some(BalanceSync::Bitvavo), ledger: Some(LedgerSync::Bitvavo),
          key_check: Some(KeyCheck::Bitvavo), wizard: true, figures: Some(Figures::Bitvavo), condition_candles: true, stocks: false, sells: true, paper_live: false, sandbox_resets: false },
    // D-RULE-GEMINI-NO-LIVE-FIXTURE: the G-LIVE fixture is waived as for Kraken (owner rule: no live tests on user money),
    // from E1/E3's offline G0 tests through the real adapter and X0's recorded 2.x classifier cells. Unproven:
    // the v2 withdraw's live semantics (2.x sends v1) and whether feeEstimate is the
    // fee charged; recovery stays operator-only (candidates never settle). fee_on_top stays None so sizing reserves the fee conservatively.
    Row { withdrawals: Some(super::withdrawal::Kind::Gemini), withdraws: true, fee_on_top: None, exchange_type: super::gemini::GEMINI, name: "Gemini", name_id: "gemini", base: super::gemini::URL, rules: Some(&venue_rules::GEMINI),
          passphrase: false, needs_pairs: true, trades: true, balances: Some(BalanceSync::Gemini), ledger: Some(LedgerSync::Gemini),
          key_check: Some(KeyCheck::Gemini), wizard: true, figures: Some(Figures::Gemini), condition_candles: true, stocks: false, sells: true, paper_live: false, sandbox_resets: false },
    // Plan VB slice A4, the classic v2 API as 2.x runs it.
    Row { withdrawals: None, withdraws: false, fee_on_top: None, exchange_type: super::bitget::BITGET, name: "Bitget", name_id: "bitget", base: super::bitget::URL, rules: Some(&venue_rules::BITGET),
          passphrase: true, needs_pairs: true, trades: true, balances: Some(BalanceSync::Bitget), ledger: Some(LedgerSync::Bitget),
          key_check: Some(KeyCheck::Bitget), wizard: true, figures: Some(Figures::Bitget), condition_candles: true, stocks: false, sells: true, paper_live: false, sandbox_resets: false },
    // D-RULE-MEXC-NO-LIVE-FIXTURE: the G-LIVE fixture is waived as for Kraken (owner rule: no live tests on user money),
    // from E1/E3's offline G0 tests through the real adapter and X0's recorded 2.x classifier cells. Unproven:
    // the live semantics of /api/v3/capital/withdraw (2.x sends the old /withdraw/apply),
    // the netWork mapping on a real coin list, and the fee semantics. fee_on_top stays None so sizing reserves the fee conservatively.
    Row { withdrawals: Some(super::withdrawal::Kind::Mexc), withdraws: true, fee_on_top: None, exchange_type: super::mexc::MEXC, name: "MEXC", name_id: "mexc", base: super::mexc::URL, rules: Some(&venue_rules::MEXC),
          passphrase: false, needs_pairs: true, trades: true, balances: Some(BalanceSync::Mexc), ledger: Some(LedgerSync::Mexc),
          key_check: Some(KeyCheck::Mexc), wizard: true, figures: Some(Figures::Mexc), condition_candles: true, stocks: false, sells: true, paper_live: false, sandbox_resets: false },
    // Plan VB slice B1. Its figures land with the F3 family (BF): until then its bots show no exchange note.
    Row { withdrawals: None, withdraws: false, fee_on_top: None, exchange_type: super::hyperliquid::HYPERLIQUID, name: "Hyperliquid", name_id: "hyperliquid", base: super::hyperliquid::URL, rules: Some(&venue_rules::HYPERLIQUID),
          passphrase: false, needs_pairs: true, trades: true, balances: Some(BalanceSync::Hyperliquid), ledger: Some(LedgerSync::Hyperliquid),
          key_check: Some(KeyCheck::Hyperliquid), wizard: true, figures: Some(Figures::Hyperliquid), condition_candles: true, stocks: false, sells: true, paper_live: false, sandbox_resets: false },
    Row { withdrawals: None, withdraws: false, fee_on_top: None, exchange_type: super::bybit::BYBIT, name: "Bybit", name_id: "bybit", base: super::bybit::URL, rules: Some(&venue_rules::BYBIT),
          passphrase: false, needs_pairs: true, trades: true, balances: Some(BalanceSync::Bybit), ledger: Some(LedgerSync::Bybit),
          key_check: Some(KeyCheck::Bybit), wizard: true, figures: Some(Figures::Bybit), condition_candles: true, stocks: false, sells: true, paper_live: false, sandbox_resets: false },
    Row { withdrawals: None, withdraws: false, fee_on_top: None, exchange_type: super::bitrue::BITRUE, name: "Bitrue", name_id: "bitrue", base: super::bitrue::URL, rules: Some(&venue_rules::BITRUE),
          passphrase: false, needs_pairs: true, trades: true, balances: Some(BalanceSync::Bitrue), ledger: Some(LedgerSync::Bitrue),
          key_check: Some(KeyCheck::Bitrue), wizard: true, figures: Some(Figures::Bitrue), condition_candles: true, stocks: false, sells: true, paper_live: false, sandbox_resets: false },
    Row { withdrawals: None, withdraws: false, fee_on_top: None, exchange_type: super::coinbase::COINBASE, name: "Coinbase", name_id: "coinbase", base: super::coinbase::URL, rules: Some(&venue_rules::COINBASE),
          passphrase: false, needs_pairs: true, trades: true, balances: Some(BalanceSync::Coinbase), ledger: Some(LedgerSync::Coinbase),
          key_check: Some(KeyCheck::Coinbase), wizard: true, figures: Some(Figures::Coinbase), condition_candles: true, stocks: false, sells: true, paper_live: false, sandbox_resets: false },
    Row { withdrawals: None, withdraws: false, fee_on_top: None, exchange_type: super::bingx::BINGX, name: "BingX", name_id: "bingx", base: super::bingx::URL, rules: Some(&venue_rules::BINGX),
          passphrase: false, needs_pairs: true, trades: true, balances: Some(BalanceSync::Bingx), ledger: Some(LedgerSync::Bingx),
          key_check: Some(KeyCheck::Bingx), wizard: true, figures: Some(Figures::Bingx), condition_candles: true, stocks: false, sells: true, paper_live: false, sandbox_resets: false },
    // PLAN-okx: a Rust-only venue (2.x never traded OKX), its global host; no withdrawals yet.
    Row { withdrawals: None, withdraws: false, fee_on_top: None, exchange_type: super::okx::OKX, name: "OKX", name_id: "okx", base: super::okx::URL, rules: Some(&venue_rules::OKX),
          passphrase: true, needs_pairs: true, trades: true, balances: Some(BalanceSync::Okx), ledger: Some(LedgerSync::Okx),
          key_check: Some(KeyCheck::Okx), wizard: true, figures: Some(Figures::Okx), condition_candles: true, stocks: false, sells: true, paper_live: false, sandbox_resets: false },
];

/// A stock broker that only buys, for the tests of what such a row decides: in debug builds alone, unreleased
/// (`store::RUST_ONLY_EXCHANGES`), without an adapter in `LiveFactory`.
#[cfg(debug_assertions)]
pub static TEST_BROKER: Row = Row {
    withdrawals: None, withdraws: false, fee_on_top: None, exchange_type: "Exchanges::TestBroker", name: "Test Broker", name_id: "test_broker", base: "", rules: Some(&venue_rules::TEST_BROKER), passphrase: true,
    needs_pairs: false, trades: true, balances: Some(BalanceSync::Alpaca), ledger: Some(LedgerSync::Alpaca), key_check: Some(KeyCheck::Alpaca), wizard: true, figures: None, condition_candles: false, stocks: true, sells: false, paper_live: true, sandbox_resets: true };

fn rows() -> impl Iterator<Item = &'static Row> {
    let rows = ROWS.iter();
    #[cfg(debug_assertions)]
    let rows = rows.chain([&TEST_BROKER]);
    rows
}

pub fn row(exchange_type: &str) -> Option<&'static Row> { rows().find(|r| r.exchange_type == exchange_type) }

/// The exchange types whose rows `pick` holds, in table order.
pub fn types(pick: impl Fn(&Row) -> bool) -> Vec<&'static str> { rows().filter(|r| pick(r)).map(|r| r.exchange_type).collect() }

/// Whether this build only buys there (`Row::sells` false).
pub fn buy_only(exchange_type: &str) -> bool { row(exchange_type).is_some_and(|r| !r.sells) }

/// Exchange::STOCK_TYPES: the stock brokers, and Interactive Brokers, whose history an old install keeps (`engine::retired`).
pub fn stock_types() -> Vec<&'static str> { types(|r| r.stocks).into_iter().chain([crate::engine::retired::IBKR]).collect() }

/// A stock broker this build serves (`Row::stocks`).
pub fn stock_broker(exchange_type: &str) -> bool { row(exchange_type).is_some_and(|r| r.stocks) }

/// The stock brokers that list their shares themselves (`jobs::broker_listings`): all but Alpaca, whose listings are data-api's.
pub fn own_listings() -> Vec<&'static str> { types(|r| r.stocks && r.exchange_type != crate::sync::ALPACA) }

/// Whether a venue's rows are a stock venue's (`stock_types`).
pub fn stock_type(exchange_type: &str) -> bool { exchange_type == crate::engine::retired::IBKR || stock_broker(exchange_type) }

/// Whether its key's passphrase is the Paper/Live switch (`Row::paper_live`).
pub fn paper_live(exchange_type: &str) -> bool { row(exchange_type).is_some_and(|r| r.paper_live) }

/// `stock_types` as a SQL list.
pub fn stock_types_sql() -> String { stock_types().iter().map(|t| format!("'{t}'")).collect::<Vec<_>>().join(", ") }

/// The rules of a venue the engine trades on (`venue_rules::for_exchange`).
pub fn trading_rules(exchange_type: &str) -> Option<&'static VenueRules> { row(exchange_type).filter(|r| r.trades).and_then(|r| r.rules) }

/// ExchangeProxy's name for a venue whose key check is the venue's own (not Alpaca's account read).
pub fn key_check_proxy(exchange_type: &str) -> Option<&'static str> {
    row(exchange_type).filter(|r| r.key_check.is_some_and(|k| k != KeyCheck::Alpaca)).map(|r| r.name_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST: &str = "Exchanges::TestBroker";
    /// `types` without the test broker.
    fn types(pick: impl Fn(&Row) -> bool) -> Vec<&'static str> { super::types(|r| pick(r) && r.exchange_type != TEST) }

    /// The flags on every existing row: Alpaca alone is a stock broker, every venue sells, and the lists that named the stock
    /// brokers before the flag still name the same two.
    #[test]
    fn the_stock_and_selling_flags_keep_every_existing_venue_as_it_was() {
        let shipped: Vec<_> = stock_types().into_iter().filter(|t| *t != TEST).collect();
        assert_eq!(shipped, ["Exchanges::Alpaca", "Exchanges::Ibkr"]);
        for r in &ROWS {
            let alpaca = r.exchange_type == "Exchanges::Alpaca";
            assert_eq!((r.stocks, r.sells, r.paper_live, r.sandbox_resets), (alpaca, true, alpaca, false), "{}", r.exchange_type);
            assert_eq!((stock_broker(r.exchange_type), stock_type(r.exchange_type)), (alpaca, alpaca), "{}", r.exchange_type);
        }
        assert!(!stock_broker("Exchanges::Ibkr"), "no bot runs there; its history is a stock venue's");
        assert!(stock_type("Exchanges::Ibkr") && !stock_type("Exchanges::Bitmart"));
        assert!(own_listings().iter().all(|t| *t == TEST), "no released venue");
        #[cfg(debug_assertions)]
        assert_eq!((TEST_BROKER.stocks, TEST_BROKER.sells), (true, false));
        for r in rows().filter(|r| !r.sells) { assert!(!r.withdraws && r.withdrawals.is_none() && r.stocks, "{}: a buy-only broker withdraws nothing", r.exchange_type); }
    }

    #[test]
    fn a_row_agrees_with_its_rules_and_its_name_id() {
        for r in &ROWS {
            assert_eq!(r.name_id, crate::tracker::rows::name_id(r.exchange_type), "{}", r.exchange_type);
            if let Some(rules) = r.rules { assert_eq!((rules.exchange_type, rules.name), (r.exchange_type, r.name)); }
            assert!(!r.trades || r.rules.is_some(), "{}: a venue trades by its rules", r.exchange_type);
        }
        assert_eq!(ROWS.iter().map(|r| r.exchange_type).collect::<std::collections::HashSet<_>>().len(), ROWS.len());
    }

    /// What each list the registry replaced named before it (plan VB §1.1): the derivations name the same venues.
    #[test]
    fn the_derived_lists_are_the_lists_they_replaced() {
        let coinbase = "Exchanges::Coinbase";
        let bitrue = "Exchanges::Bitrue";
        let bingx = "Exchanges::Bingx";
        let bybit = "Exchanges::Bybit";
        let hyperliquid = "Exchanges::Hyperliquid";
        let okx = "Exchanges::Okx";
        let (alpaca, kraken, binance, us, kucoin, bitvavo, gemini, bitget, mexc) = ("Exchanges::Alpaca", "Exchanges::Kraken", "Exchanges::Binance", "Exchanges::BinanceUs",
                                                                                 "Exchanges::Kucoin", "Exchanges::Bitvavo", "Exchanges::Gemini", "Exchanges::Bitget", "Exchanges::Mexc");
        assert_eq!(types(|r| r.balances.is_some()), [alpaca, kraken, binance, us, kucoin, bitvavo, gemini, bitget, mexc, hyperliquid, bybit, bitrue, coinbase, bingx, okx], "BALANCE_VENUES");
        assert_eq!(types(|r| r.ledger.is_some()), [alpaca, kraken, binance, us, kucoin, bitvavo, gemini, bitget, mexc, hyperliquid, bybit, bitrue, coinbase, bingx, okx], "LEDGER_VENUES");
        assert_eq!(types(|r| r.wizard), [alpaca, kraken, binance, us, kucoin, bitvavo, gemini, bitget, mexc, hyperliquid, bybit, bitrue, coinbase, bingx, okx], "wizard::keys::PORTED");
        assert_eq!(types(|r| r.trades), [alpaca, kraken, binance, us, kucoin, bitvavo, gemini, bitget, mexc, hyperliquid, bybit, bitrue, coinbase, bingx, okx], "venue_rules::for_exchange, eligibility::admission, LiveFactory");
        assert_eq!(types(|r| r.passphrase), [alpaca, kucoin, bitget, okx], "model::credentials_with_redaction's passphrase");
        assert_eq!(types(|r| r.figures.is_some()), [alpaca, kraken, binance, us, kucoin, bitvavo, gemini, bitget, mexc, hyperliquid, bybit, bitrue, coinbase, bingx, okx], "page_market::reads");
        assert_eq!(types(|r| r.figures.is_some_and(Figures::candles)), [alpaca, kraken, binance, us, kucoin, bitvavo, gemini, bitget, mexc, hyperliquid, bybit, bitrue, coinbase, bingx, okx], "page_market::reads_candles");
        assert_eq!(types(|r| r.needs_pairs && r.trades), [binance, us, kucoin, bitvavo, gemini, bitget, mexc, hyperliquid, bybit, bitrue, coinbase, bingx, okx], "LiveFactory's Pairs::load");
        let proxies: Vec<_> = ROWS.iter().filter_map(|r| key_check_proxy(r.exchange_type).map(|p| (r.exchange_type, p, r.base))).collect();
        assert_eq!(proxies, [(kraken, "kraken", crate::venue::kraken::URL), (binance, "binance", crate::venue::binance::URL), (us, "binance_us", crate::venue::binance::US_URL),
                             (kucoin, "kucoin", crate::venue::kucoin::URL), (bitvavo, "bitvavo", crate::venue::bitvavo::URL), (gemini, "gemini", crate::venue::gemini::URL),
                             (bitget, "bitget", crate::venue::bitget::URL), (mexc, "mexc", crate::venue::mexc::URL),
                             (hyperliquid, "hyperliquid", crate::venue::hyperliquid::URL), (bybit, "bybit", crate::venue::bybit::URL), (bitrue, "bitrue", crate::venue::bitrue::URL), (coinbase, "coinbase", crate::venue::coinbase::URL), (bingx, "bingx", crate::venue::bingx::URL), (okx, "okx", crate::venue::okx::URL)],
                   "validator::key_check_venue, venue_key_urls, Connect::key_check_egress");
        assert_eq!(crate::venue::binance::host(binance), Some((crate::venue::binance::URL, "binance")));
        assert_eq!(crate::venue::binance::host(us), Some((crate::venue::binance::US_URL, "binance_us")));
        assert_eq!(crate::venue::binance::host(kucoin), None);
        for (ty, tag) in [(alpaca, "Alpaca"), (binance, "Binance"), (us, "Binance.US"), (kucoin, "KuCoin"), (bitvavo, "Bitvavo"), (gemini, "Gemini"), (bitget, "Bitget"), (mexc, "MEXC"), (hyperliquid, "Hyperliquid"), (bybit, "Bybit"), (bitrue, "Bitrue"), (coinbase, "Coinbase"), (bingx, "BingX"), (okx, "OKX")] { assert_eq!(row(ty).unwrap().name, tag); }
    }
}
