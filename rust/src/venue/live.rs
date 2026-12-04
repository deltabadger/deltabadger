//! The real venues behind the engine (spec E1): one enum dispatching the Venue trait by the bot's exchange type (2.x's
//! Exchange subclasses), and the per-venue proxy (ExchangeProxy.for). A ported venue trades as in 2.x: there is no
//! live gate.
use super::alpaca::AlpacaVenue;
use super::binance::BinanceVenue;
use super::bitvavo::BitvavoVenue;
use super::bitget::BitgetVenue;
use super::bybit::BybitVenue;
use super::http::{self, ReqwestTransport};
use super::kraken::KrakenVenue;
use super::kucoin::KucoinVenue;
use super::gemini::GeminiVenue;
use super::mexc::MexcVenue;
use super::hyperliquid::HyperliquidVenue;
use super::bitrue::BitrueVenue;
use super::coinbase::CoinbaseVenue;
use super::bingx::BingxVenue;
use super::okx::OkxVenue;
use super::ibkr_venue::IbkrVenue;
use super::{ClockAnswer, NewOrder, OrderState, PriceSide, Venue, VenueError};
use crate::crypto::Cipher;
use crate::engine::model::Ticker;
use crate::engine::venue_rules::VenueRules;
use crate::v2::BigDec;
use chrono::{DateTime, Utc};
use rusqlite::Connection;

/// The enum and its dispatching `each!` from one list (`$d` is a literal `$`, so the inner macro keeps its own variables).
macro_rules! live_venues {
    ($d:tt $($variant:ident($venue:ty)),* $(,)?) => {
        /// A bot's venue, picked by its exchange type (no trait objects: the engine stays generic over one concrete type).
        pub enum LiveVenue { $($variant($venue)),* }
        macro_rules! each { ($d s:expr, $d v:ident => $d e:expr) => { match $d s { $(LiveVenue::$variant($d v) => $d e),* } } }
    };
}

live_venues!($ Alpaca(AlpacaVenue<ReqwestTransport>), Kraken(KrakenVenue<ReqwestTransport>), Binance(BinanceVenue<ReqwestTransport>),
             Kucoin(KucoinVenue<ReqwestTransport>), Bitvavo(BitvavoVenue<ReqwestTransport>), Gemini(GeminiVenue<ReqwestTransport>),
             Bitget(BitgetVenue<ReqwestTransport>), Mexc(MexcVenue<ReqwestTransport>), Hyperliquid(HyperliquidVenue<ReqwestTransport>), Bybit(BybitVenue<ReqwestTransport>), Bitrue(BitrueVenue<ReqwestTransport>), Coinbase(CoinbaseVenue<ReqwestTransport>), Bingx(BingxVenue<ReqwestTransport>), Okx(OkxVenue<ReqwestTransport>),
             Ibkr(IbkrVenue<ReqwestTransport>));

impl Venue for LiveVenue {
    fn producer(&self) -> Option<crate::engine::model::CredentialVersion> { each!(self, v => v.producer()) }
    fn for_account(self, scope: crate::venue_ids::Scope) -> Self { match self { LiveVenue::Bybit(v) => LiveVenue::Bybit(v.with_order_scope(scope)), other => other } }
    async fn prepare(&self) -> Result<Option<crate::engine::model::CredentialVersion>, VenueError> { each!(self, v => v.prepare().await) }
    async fn validate_preparation(&self, identity: Option<&serde_json::Value>) -> Result<(), VenueError> { each!(self, v => v.validate_preparation(identity).await) }
    async fn withdraw(&self, r: &crate::engine::withdrawal::Request) -> crate::engine::withdrawal::SendResult { each!(self, v => v.withdraw(r).await) }
    async fn withdrawal_lookup(&self, r: &crate::engine::withdrawal::Request) -> crate::engine::withdrawal::LookupResult { each!(self, v => v.withdrawal_lookup(r).await) }

    fn rules(&self) -> &'static VenueRules { each!(self, v => v.rules()) }
    fn placement_identity(&self) -> Option<serde_json::Value> { each!(self, v => v.placement_identity()) }
    async fn placement_hold(&self, t: &Ticker, s: super::Side) -> Result<Option<super::PlacementHold>, VenueError> { each!(self, v => v.placement_hold(t, s).await) }
    async fn positions(&self) -> Result<std::collections::HashMap<String, BigDec>, VenueError> { each!(self, v => v.positions().await) }
    async fn clock(&self) -> Result<ClockAnswer, VenueError> { each!(self, v => v.clock().await) }
    async fn price(&self, t: &Ticker, s: PriceSide) -> Result<BigDec, VenueError> { each!(self, v => v.price(t, s).await) }
    async fn add_order(&self, o: &NewOrder) -> Result<String, VenueError> { each!(self, v => v.add_order(o).await) }
    async fn orders(&self, ids: &[String]) -> Result<Vec<OrderState>, VenueError> { each!(self, v => v.orders(ids).await) }
    async fn orders_identified<F>(&self, ids: &[String], identify: F) -> Result<(Vec<OrderState>, Vec<String>), VenueError>
    where F: FnMut(&str, Option<&str>, Option<&str>) -> Result<bool, VenueError> { each!(self, v => v.orders_identified(ids, identify).await) }
    async fn order_identified<F>(&self, id: &str, identify: F) -> Result<(Vec<OrderState>, Vec<String>), VenueError>
    where F: FnMut(&str, Option<&str>, Option<&str>) -> Result<bool, VenueError> { each!(self, v => v.order_identified(id, identify).await) }
    async fn order_by_client_id(&self, id: &str, symbol: &str, since: DateTime<Utc>) -> Result<Option<OrderState>, VenueError> { each!(self, v => v.order_by_client_id(id, symbol, since).await) }
    async fn recovery_with(&self, intent: &serde_json::Value, id: &str, symbol: &str, since: DateTime<Utc>) -> Result<Option<OrderState>, VenueError> { each!(self, v => v.recovery_with(intent, id, symbol, since).await) }
    async fn fills_from_trades(&self, ids: &[String], since: DateTime<Utc>) -> Result<Vec<OrderState>, VenueError> { each!(self, v => v.fills_from_trades(ids, since).await) }
    async fn balance(&self, s: &str, crypto: bool) -> Result<BigDec, VenueError> { each!(self, v => v.balance(s, crypto).await) }
    async fn free_base_balance(&self, t: &Ticker) -> Result<BigDec, VenueError> { each!(self, v => v.free_base_balance(t).await) }
    async fn free_base_identified<F>(&self, t: &Ticker, catalog: F) -> Result<BigDec, VenueError>
    where F: FnOnce() -> Result<crate::sync::balances::Catalog, VenueError> { each!(self, v => v.free_base_identified(t, catalog).await) }
    async fn settled_quote_balance<F>(&self, t: &Ticker, catalog: F) -> Result<BigDec, VenueError>
    where F: FnOnce() -> Result<crate::sync::balances::Catalog, VenueError> { each!(self, v => v.settled_quote_balance(t, catalog).await) }
    async fn tickers_prices(&self, symbols: &[String]) -> Result<Vec<(String, serde_json::Value)>, VenueError> { each!(self, v => v.tickers_prices(symbols).await) }
    async fn cancel(&self, txid: &str) -> Result<(), VenueError> { each!(self, v => v.cancel(txid).await) }
    async fn orders_with<F>(&self, refs: &[super::OrderRef], identify: F) -> Result<(Vec<OrderState>, Vec<String>), VenueError>
    where F: FnMut(&str, Option<&str>, Option<&str>) -> Result<bool, VenueError> { each!(self, v => v.orders_with(refs, identify).await) }
    async fn order_with<F>(&self, r: &super::OrderRef, identify: F) -> Result<(Vec<OrderState>, Vec<String>), VenueError>
    where F: FnMut(&str, Option<&str>, Option<&str>) -> Result<bool, VenueError> { each!(self, v => v.order_with(r, identify).await) }
    async fn cancel_with(&self, r: &super::OrderRef) -> Result<(), VenueError> { each!(self, v => v.cancel_with(r).await) }
    async fn origin_with(&self, r: &super::OrderRef) -> Result<super::Origin, VenueError> { each!(self, v => v.origin_with(r).await) }
    async fn kucoin_mode(&self) -> Option<Result<super::kucoin_account::AccountMode, VenueError>> { each!(self, v => v.kucoin_mode().await) }
    async fn candles(&self, t: &Ticker, start_at: chrono::DateTime<chrono::Utc>, tf: crate::engine::candles::Timeframe)
        -> Result<Vec<crate::engine::candles::Candle>, VenueError> { each!(self, v => v.candles(t, start_at, tf).await) }
    async fn withdrawal_balance(&self, coin: &str) -> Result<BigDec, VenueError> { each!(self, v => v.withdrawal_balance(coin).await) }
    async fn withdrawal_addresses(&self, coin: &str) -> Result<Vec<super::withdrawal::Entry>, VenueError> { each!(self, v => v.withdrawal_addresses(coin).await) }
    async fn withdrawal_networks(&self, coin: &str) -> Result<Option<super::withdrawal::Coin>, VenueError> { each!(self, v => v.withdrawal_networks(coin).await) }
    async fn withdrawal_fee(&self, d: &super::withdrawal::Destination, amount: &BigDec) -> Result<Option<BigDec>, VenueError> { each!(self, v => v.withdrawal_fee(d, amount).await) }
    async fn orders_created(&self, s: &[String], from: DateTime<Utc>, to: DateTime<Utc>, d: tokio::time::Instant) -> Result<super::Created, super::HistoryError> { each!(self, v => v.orders_created(s, from, to, d).await) }
    async fn order_created(&self, id: &str, symbol: &str, d: tokio::time::Instant) -> Result<Option<super::CreatedOrder>, super::HistoryError> { each!(self, v => v.order_created(id, symbol, d).await) }
}

/// A venue's egress: its client and its proxy URL (redacted from diagnostics: it may carry credentials), or why nothing
/// may be sent.
pub type Egress = Result<(reqwest::Client, Option<String>), String>;

/// `venue`'s egress from this install's settings now (`name` lowercase, as ExchangeProxy is called: "kraken"), as 2.x
/// builds each Honeymaker client with ExchangeProxy.for: through the proxy when one is configured, else `direct`.
pub fn egress(c: &Connection, cipher: &Cipher, env: &dyn Fn(&str) -> Option<String>, name: &str, direct: &reqwest::Client) -> Egress {
    let stored = crate::app_config::get(c, cipher, &format!("proxy_{name}")).map_err(|_| format!("the {name} proxy setting is unreadable"))?;
    match http::proxy_for(name, stored, env) {
        None => Ok((direct.clone(), None)),
        Some(proxy) => Ok((http::client_via(&proxy).map_err(|e| format!("{e} ({name})"))?, Some(proxy))),
    }
}
