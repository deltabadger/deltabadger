//! Current fiat rates. Fetch outside the database transaction; recheck configuration before saving.
use crate::{figures::{self,at::At,db::Ticker,dec::Dec,market::{Failure,Fetch,MarketData,Member,Quoted,Venue},num::{Num,NumError},page_market::{FxStore,HeldRate},totals::Denomination},jobs::{coingecko::CoinGecko,data_api::DataApi,market::Feed},market_data::{Provider,Settings},web::{App,WebError}};
use std::sync::Arc;
use rusqlite::Connection;
use serde_json::Value;
use std::collections::BTreeMap;

pub const SUCCESS_TTL:i64=12*60*60;
/// A failed conversion is held this long before it is asked again (Denomination::FAILURE_BACKOFF). 2.x's
/// Utilities::Currency holds no failure; the figures fill passes several times per load, and every cut.
///
/// D-CG-FX-FAILURE-HOLD: on a CoinGecko install too (a 429 included), a failed pair is held 5 minutes. 2.x caches only
/// successes and asks again on every read, which on a closed quota is a request per page view.
pub const FAILURE_TTL:i64=5*60;
/// Coingecko's own holds of a successful answer (`expires_in: 60.seconds`): one
/// `exchange_rates` answer serves every fiat pair, a (coin, currency) price serves its pairs. A failure is not held here.
pub const COINGECKO_TTL:i64=60;
/// The install's held conversions (`figures::page_market::FxStore`), shared by the tracker and the figures, and one
/// fetch at a time: concurrent requests share a fill, and none holds App::db while it waits on the network. `answers`:
/// CoinGecko's successful answers by provider and question, with the time they lapse (COINGECKO_TTL).
#[derive(Default)]
pub struct Cache { pub store:Arc<FxStore>, fetching:tokio::sync::Mutex<()>, answers:std::sync::Mutex<std::collections::HashMap<String,(Value,i64)>>,
    /// An offered display rate whose early renewal failed: (provider, currency) → when it is asked again. Kept apart from the
    /// held success, which still stands until it lapses (`keep_offered`).
    renew_after:std::sync::Mutex<std::collections::HashMap<(String,String),i64>> }
impl Cache {
    fn answer(&self,key:&str,now:i64)->Option<Value>{ self.answers.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(key).filter(|(_,until)|now<*until).map(|(v,_)|v.clone()) }
    fn keep(&self,key:String,value:Value,now:i64){ self.answers.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key,(value,now.saturating_add(COINGECKO_TTL))); }
}
#[derive(Clone)]
pub struct Prepared {identity:Option<String>,requested:String,rate:Option<String>,until:i64}
fn unavailable()->WebError {WebError::Config("Currency conversion unavailable".into())}
/// The provider's answers one fill fetched, as Utilities::Currency reads them: the exchange-rate table (MarketData.
/// get_exchange_rates), and coins' prices (MarketData.get_price). A request not answered is noted (`asked`).
#[derive(Default)]
struct Raw { rates:Option<Result<Value,()>>, prices:BTreeMap<(String,String),Result<Value,()>>, asked:std::cell::RefCell<(bool,std::collections::BTreeSet<(String,String)>)> }
impl MarketData for Raw {
    fn prices(&self,_:&Venue,_:&[String])->Fetch<Vec<(String,Member<Dec>)>> {Err(Failure::Failed("Market data unavailable".into()))}
    fn candles(&self,_:&Venue,_:&Ticker,_:At,_:i64,_:bool)->Fetch<Vec<(At,Dec)>> {Err(Failure::Failed("Market data unavailable".into()))}
    fn coin_price(&self,coin:&str,currency:&str)->Fetch<Quoted> {
        let key=(coin.to_string(),currency.to_string());
        let Some(answer)=self.prices.get(&key) else { self.asked.borrow_mut().1.insert(key); return Err(Failure::Failed("Currency conversion unavailable".into())) };
        let Ok(body)=answer else { return Err(Failure::Failed("Currency conversion unavailable".into())) };
        // The feed's `{id: {cur: p}}` (data-api's `data`, CoinGecko's answer), as the provider's JSON carried it; nil is no price.
        match Quoted::from_json(&body[coin][currency])? { Some(price)=>Ok(price), None=>Err(Failure::Failed(format!("Price not found for {coin} in {currency}"))) }
    }
    fn exchange_rates(&self)->Fetch<Vec<(String,Member<Num>)>> {
        let Some(answer)=&self.rates else { self.asked.borrow_mut().0=true; return Err(Failure::Failed("Currency conversion unavailable".into())) };
        let Some(rates)=answer.as_ref().ok().and_then(Value::as_object) else{return Err(Failure::Failed("Currency conversion unavailable".into()))};
        let mut out=vec![];
        for(currency,rate) in rates {
            let value=&rate["value"];
            if value.is_null(){continue;}
            let n=match Num::from_fx_json(value){Ok(Some(n))=>Ok(n),Ok(None)=>Err(NumError::NotANumber),Err(e)=>Err(e)};
            out.push((currency.clone(),n));
        }
        Ok(out)
    }
}
/// The configured market-data provider: its fingerprint ("none" without one), and its settings when it can be asked (a
/// complete data-api configuration, or CoinGecko with a key).
pub fn provider(c:&Connection)->Result<(String,Option<Settings>),WebError> {
    let identity=crate::engine::provider::fingerprint(c).map_err(|_|unavailable())?.unwrap_or_else(||"none".into());
    Ok((identity,askable(c)?))
}
fn askable(c:&Connection)->Result<Option<Settings>,WebError> {
    let settings=crate::engine::provider::settings(c).map_err(|_|unavailable())?;
    let usable=match &settings.provider { Provider::DataApi(_)=>settings.data_api_complete().is_some(), Provider::CoinGecko{key}=>key.is_some(), Provider::None=>false };
    Ok(usable.then_some(settings))
}
/// Holds an answer for every conversion asked (from, to) that is not held at `now` for this provider: each is computed as
/// Utilities::Currency.exchange_rate computes it, from what the provider answers, and held SUCCESS_TTL or six minutes
/// (`totals::held_for`) when it is a rate, FAILURE_TTL when it is not. No provider: each is held as a failure, and the
/// network is never asked. Called outside App::db and outside any page request: by the figures fill and the tracker.
pub async fn fill(app:&App,identity:&str,source:Option<Settings>,pairs:Vec<(String,String)>)->Result<(),WebError>{
    fill_pairs(app,identity,source,pairs,false).await
}
/// `fill`, or with `renew` the offered display pairs asked again though still held: a failed renewal leaves the held
/// success standing and is asked again after FAILURE_TTL.
async fn fill_pairs(app:&App,identity:&str,source:Option<Settings>,pairs:Vec<(String,String)>,renew:bool)->Result<(),WebError>{
    let _one=app.fx_cache.fetching.lock().await;
    let now=app.now().timestamp();
    let store=app.fx_cache.store.clone();
    let mut pairs:Vec<(String,String)>=pairs.into_iter().filter(|(from,to)|renew || store.get(identity,from,to,now).is_none()).collect();
    // One exchange-rate answer serves every offered display currency: asked for one, all that are not held are held.
    if !renew && pairs.iter().any(|(from,to)|from=="USD" && offered().any(|code|code==to)) {
        for to in offered() {
            let pair=("USD".to_string(),to.to_string());
            if !pairs.contains(&pair) && store.get(identity,"USD",to,now).is_none() { pairs.push(pair); }
        }
    }
    if pairs.is_empty(){return Ok(());}
    // What the provider must be asked: computing each conversion against no answers names them.
    let asking=pairs.clone();
    let (rates,coins)=app.db(move|c|{
        let raw=Raw::default();
        for (from,to) in &asking { let _=figures::totals::conversion(c,&raw,from,to); } // allow-swallow: only what it asked is read
        let asked=raw.asked.into_inner();
        Ok((asked.0,asked.1))
    }).await?;
    let mut raw=Raw::default();
    if let Some(settings)=source {
        let answers=Answers{cache:&app.fx_cache,identity,now};
        if matches!(app.figure_source,crate::web::figure::loading::Source::Script(_)|crate::web::figure::loading::Source::Counted(..)) {
            let credentials=crate::crypto::Credentials{ redaction_values:vec![],key:String::new(),secret:String::new(),passphrase:None,ibkr:None, okx_region: Default::default()};
            let wire=||crate::web::figure::loading::Wire::new(&credentials,app.figure_source.clone());
            let feed=Feed::from_settings(&settings,|config|DataApi::new(config,wire(),wire()),|key|CoinGecko::new(key,wire()));
            if let Some(feed)=feed { ask(&feed,&answers,rates,&coins,&mut raw).await; }
        } else if let Some(feed)=Feed::live(&settings,Default::default()) { ask(&feed,&answers,rates,&coins,&mut raw).await; }
    } else {
        if rates { raw.rates=Some(Err(())); }
        for coin in coins { raw.prices.insert(coin,Err(())); }
    }
    let identity=identity.to_string();
    let inner=app.clone();
    app.db(move|c|{
        let mut retry=inner.fx_cache.renew_after.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for (from,to) in &pairs {
            let held=match figures::totals::conversion(c,&raw,from,to) {
                Ok(Ok(rate))=>HeldRate::of(&rate).map(|rate|(rate,figures::totals::held_for(from,to))),
                Ok(Err(failure))=>Err(failure),
                Err(_)=>Err(Failure::NotComputed("Currency conversion unavailable".into())),
            };
            let standing=store.get(&identity,from,to,now).is_some_and(|h|h.value.is_ok());
            match held {
                Ok((rate,ttl))=>{ store.put(&identity,from,to,Ok(rate),now.saturating_add(ttl),now); retry.remove(&(identity.clone(),to.clone())); }
                Err(_) if renew && standing=>{ retry.insert((identity.clone(),to.clone()),now.saturating_add(FAILURE_TTL)); }
                Err(failure)=>store.put(&identity,from,to,Err(failure),now.saturating_add(FAILURE_TTL),now),
            }
        }
        Ok(())
    }).await
}
/// The display currencies the menu offers, but dollars: their rates from USD are kept held (`keep_offered`).
pub fn offered()->impl Iterator<Item=&'static str> { crate::web::shell::CURRENCIES.iter().map(|(code,_)|*code).filter(|code|*code!="USD") }
/// How long before an offered rate lapses it is asked again, so a currency switch never waits on the network.
pub const RENEW_BEFORE:i64=60*60;
/// Keeps USD→every offered currency held for the configured provider (one exchange-rate answer serves them all): a pair
/// not held is filled, a held success in its last RENEW_BEFORE renewed. Install-wide, from the figures loop. Nothing
/// without a usable provider.
pub async fn keep_offered(app:&App)->Result<(),WebError>{
    let (identity,config)=app.db(provider).await?;
    let Some(config)=config else { return Ok(()) };
    let now=app.now().timestamp();
    let store=&app.fx_cache.store;
    let retry=app.fx_cache.renew_after.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    let (mut missing,mut renew)=(vec![],vec![]);
    for to in offered() {
        match store.get(&identity,"USD",to,now) {
            None=>missing.push(("USD".to_string(),to.to_string())),
            Some(held) if held.value.is_ok() && held.until.saturating_sub(now)<RENEW_BEFORE
                && retry.get(&(identity.clone(),to.to_string())).is_none_or(|at|*at<=now)=>renew.push(("USD".to_string(),to.to_string())),
            Some(_)=>{}
        }
    }
    if !missing.is_empty() { fill_pairs(app,&identity,Some(config.clone()),missing,false).await?; }
    if !renew.is_empty() { fill_pairs(app,&identity,Some(config),renew,true).await?; }
    Ok(())
}
/// Whether the account can be shown in `currency` now: the held rate from USD for the configured provider, filled (with
/// every other offered pair) when it is not held, waiting at most `wait`. USD always can.
pub enum Rate { Usd, NoProvider, Unavailable, Held{identity:String} }
pub async fn rate_now(app:&App,currency:&str,wait:std::time::Duration)->Result<Rate,WebError>{
    if currency=="USD" { return Ok(Rate::Usd); }
    let (identity,config)=app.db(provider).await?;
    let Some(config)=config else { return Ok(Rate::NoProvider) };
    let usable=|app:&App|app.fx_cache.store.get(&identity,"USD",currency,app.now().timestamp())
        .is_some_and(|held|matches!(held.value,Ok(HeldRate::Float(f)) if f>0.0 && f.is_finite()));
    if !usable(app) {
        let pairs=offered().map(|to|("USD".to_string(),to.to_string())).collect();
        // Its own task: past the wait the read below decides, and the fill still finishes (and is held) for the next ask.
        let (owned,id)=(app.clone(),identity.clone());
        let filling=tokio::spawn(async move { fill(&owned,&id,Some(config),pairs).await });
        let _=tokio::time::timeout(wait,filling).await; // allow-swallow: a failure is held; `usable` decides
    }
    Ok(if usable(app) { Rate::Held{identity} } else { Rate::Unavailable })
}
/// Where a CoinGecko feed's successful answers are held (COINGECKO_TTL), for this provider at `now`.
struct Answers<'a> { cache:&'a Cache, identity:&'a str, now:i64 }
/// The feed's answers one fill needs: the exchange-rate table (MarketData.get_exchange_rates) and each (coin, currency)
/// price (MarketData.get_price), each asked once; on CoinGecko a successful answer is held and read for 60 s.
async fn ask<T:crate::venue::http::Transport>(feed:&Feed<T>,held:&Answers<'_>,rates:bool,coins:&std::collections::BTreeSet<(String,String)>,raw:&mut Raw) {
    let coingecko=matches!(feed,Feed::CoinGecko(_));
    let asked=|key:String,answer:Result<Value,crate::jobs::data_api::ApiError>|{
        if let (true,Ok(value))=(coingecko,&answer) { held.cache.keep(key,value.clone(),held.now); }
        answer.map_err(|_|())
    };
    if rates {
        let key=format!("{} exchange_rates",held.identity);
        raw.rates=Some(match held.cache.answer(&key,held.now).filter(|_|coingecko) { Some(v)=>Ok(v), None=>asked(key,feed.exchange_rates().await) });
    }
    for (coin,currency) in coins {
        let key=format!("{} {coin} {currency}",held.identity);
        let answer=match held.cache.answer(&key,held.now).filter(|_|coingecko) { Some(v)=>Ok(v), None=>asked(key,feed.prices(std::slice::from_ref(coin),currency).await) };
        raw.prices.insert((coin.clone(),currency.clone()),answer);
    }
}
impl Prepared {
    /// The currency the tracker draws its money in: the display currency when its rate is held, else the figures' own
    /// dollars (2.x's `Denomination.for`). One rule for every region of the page, so no part withholds what another shows.
    pub fn shown(&self,c:&Connection,owner:i64,now:i64)->Result<Denomination,WebError>{
        Ok(self.denomination(c,owner,now)?.unwrap_or_else(|| Denomination{currency:"USD".into(),rate:Dec::one()}))
    }
    /// The same source and requested currency must still apply inside the guarded transaction.
    pub fn denomination(&self,c:&Connection,owner:i64,now:i64)->Result<Option<Denomination>,WebError>{
        let current:String=c.query_row("SELECT display_currency FROM users WHERE id=?1",[owner],|r|r.get(0))?;
        let identity=crate::engine::provider::fingerprint(c).map_err(|_|unavailable())?;
        if now>=self.until{return Ok(None);}
        if figures::totals::normalized_currency(&current)!=self.requested || identity!=self.identity{return Ok(None);}
        self.rate.as_ref().map(|rate| {
            let rate=Dec::strict(rate).map_err(|_|unavailable())?;
            if !rate.is_positive(){return Err(unavailable());}
            Ok(Denomination{currency:self.requested.clone(),rate})
        }).transpose()
    }
}

pub async fn prepare(app:&App,owner:i64)->Result<Prepared,WebError>{
    let (requested,identity,config)=app.db(move|c|{
        let requested:String=c.query_row("SELECT display_currency FROM users WHERE id=?1",[owner],|r|r.get(0))?;
        Ok((figures::totals::normalized_currency(&requested),crate::engine::provider::fingerprint(c).map_err(|_|unavailable())?,askable(c)?))
    }).await?;
    let usd=||Prepared{identity:identity.clone(),requested:requested.clone(),rate:Some("1.0".into()),until:i64::MAX};
    if requested=="USD" {return Ok(usd());}
    let(Some(identity_key),Some(config))=(identity.clone(),config)else{return Ok(Prepared{identity,requested,rate:None,until:i64::MIN});};
    let store=app.fx_cache.store.clone();
    let held=match store.get(&identity_key,"USD",&requested,app.now().timestamp()) {
        Some(held)=>held,
        None=>{
            fill(app,&identity_key,Some(config),vec![("USD".into(),requested.clone())]).await?;
            store.get(&identity_key,"USD",&requested,app.now().timestamp()).ok_or_else(unavailable)?
        }
    };
    let rate=match held.value {
        Ok(HeldRate::Float(f))=>Some(f),
        Ok(HeldRate::Decimal(_))|Err(_)=>None,
    };
    // `Denomination.for`: the rate is `result.data.to_d`, a Float read as a decimal.
    let rate=rate.and_then(|f|figures::budget::within(||Dec::from_f64(f).map(|d|d.to_s_f())).ok());
    Ok(Prepared{identity,requested,rate,until:held.until})
}

/// The display currency's rate for a page, read from the held conversions only: a request never asks the network. A
/// conversion not held for this provider, or held past its time, is wanted from the figures queue (`Service::want_fx`),
/// which fills it outside any request; until then the page states "Currency conversion unavailable".
pub fn held(app:&App,c:&Connection,owner:i64)->Result<Prepared,WebError>{
    let (prepared,wanted)=held_in(&app.fx_cache.store,c,owner,app.now().timestamp())?;
    if let Some(currency)=wanted { app.figure_service.want_fx("USD",&currency); }
    Ok(prepared)
}
/// `held`, read from `store` alone: the conversion to want when it is not held (Some(currency)).
pub fn held_in(store:&FxStore,c:&Connection,owner:i64,now:i64)->Result<(Prepared,Option<String>),WebError>{
    let requested:String=c.query_row("SELECT display_currency FROM users WHERE id=?1",[owner],|r|r.get(0))?;
    let requested=figures::totals::normalized_currency(&requested);
    let identity=crate::engine::provider::fingerprint(c).map_err(|_|unavailable())?;
    if requested=="USD" {return Ok((Prepared{identity,requested,rate:Some("1.0".into()),until:i64::MAX},None));}
    let configured=askable(c)?.is_some();
    let (Some(identity_key),true)=(identity.clone(),configured) else {return Ok((Prepared{identity,requested,rate:None,until:i64::MIN},None))};
    let Some(held)=store.get(&identity_key,"USD",&requested,now) else {
        return Ok((Prepared{identity,requested:requested.clone(),rate:None,until:i64::MIN},Some(requested)));
    };
    let rate=match held.value {
        Ok(HeldRate::Float(f))=>Some(f),
        Ok(HeldRate::Decimal(_))|Err(_)=>None,
    };
    // `Denomination.for`: the rate is `result.data.to_d`, a Float read as a decimal.
    let rate=rate.and_then(|f|figures::budget::within(||Dec::from_f64(f).map(|d|d.to_s_f())).ok());
    Ok((Prepared{identity,requested,rate,until:held.until},None))
}
/// The currency the account's figures are shown in now, from the held conversions only (dollars without its rate).
pub fn shown_now(store:&FxStore,c:&Connection,owner:i64,now:i64)->Result<Denomination,WebError>{
    held_in(store,c,owner,now)?.0.shown(c,owner,now)
}
