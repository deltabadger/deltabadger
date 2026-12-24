//! The stored account record, never an order fill. Shared by row writes and the ledger table.
use super::{Ctx, WebError};
use crate::{codec, figures::{dec::Dec, num::NumError, totals::Denomination}, web::{format, i18n::{self, escape}, figure::NO_VALUE}};
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;

pub const TYPES: [&str;17] = ["buy","sell","swap_in","swap_out","deposit","withdrawal","staking_reward","lending_interest","airdrop","mining","fee","other_income","lost","withholding_tax","return_of_capital","adjustment","unsupported_activity"];
pub fn invalid() -> WebError { WebError::Config("invalid tracker record".into()) }
pub fn number<T>(r: Result<T,NumError>) -> Result<T,WebError> { r.map_err(|_|invalid()) }
pub struct Row {
    pub id:i64, pub owner:i64, pub exchange:i64, pub kind:i64, pub base:String, pub amount:Dec,
    pub quote:Option<String>, pub quoted:Option<Dec>, pub fee:Option<Dec>, pub fee_currency:Option<String>,
    pub at:chrono::DateTime<chrono::Utc>, pub group:Option<String>, pub manual:Value, pub manual_null:bool, pub linked:Option<i64>, pub inverse:Option<i64>,
    pub asset:Option<i64>, pub bot:Option<i64>, pub venue:String, pub raw:Value,
}
impl Row {
    pub fn load(c:&Connection, owner:i64,id:i64)->Result<Option<Self>,WebError> {
        let mut s=c.prepare("SELECT t.id,t.exchange_id,t.entry_type,t.base_currency,t.base_amount,t.quote_currency,t.quote_amount,t.fee_amount,t.fee_currency,t.transacted_at,t.group_id,t.manual_values,t.linked_transaction_id,(SELECT id FROM account_transactions WHERE linked_transaction_id=t.id),t.base_asset_id,(SELECT bot_id FROM transactions WHERE id=t.transaction_id),COALESCE(e.type,''),t.raw_data FROM account_transactions t LEFT JOIN exchanges e ON e.id=t.exchange_id WHERE t.user_id=?1 AND t.id=?2")?;
        let mut rows=s.query((owner,id))?;
        let Some(r)=rows.next()? else {return Ok(None)};
        let manual:Option<String>=r.get(11)?;
        let manual_null=manual.is_none();
        let manual=match manual {Some(s)=>serde_json::from_str(&s).map_err(|_|invalid())?,None=>serde_json::json!({})};
        let raw=r.get::<_,Option<String>>(17)?.and_then(|s|serde_json::from_str(&s).ok()).unwrap_or(Value::Null);
        Ok(Some(Self {id:r.get(0)?,owner,exchange:r.get(1)?,kind:r.get(2)?,base:r.get(3)?,amount:number(Dec::from_sql(r.get_ref(4)?))?.ok_or_else(invalid)?,
            quote:r.get(5)?,quoted:number(Dec::from_sql(r.get_ref(6)?))?,fee:number(Dec::from_sql(r.get_ref(7)?))?,fee_currency:r.get(8)?,
            at:codec::parse_time(&r.get::<_,String>(9)?).map_err(|_|invalid())?,group:r.get(10)?,manual,manual_null,linked:r.get(12)?,inverse:r.get(13)?,asset:r.get(14)?,bot:r.get(15)?,venue:r.get(16)?,raw}))
    }
    pub fn linked(&self)->bool { self.linked.is_some() || self.inverse.is_some() }
    /// `labels`: the owner's map (Codex r2: a leg the map resolved is cash by its label, so a venue's coin spelled `PLN` is
    /// no złoty); None reads each leg by its spelling.
    pub fn counterpart(&self,c:&Connection,labels:Option<&crate::tracker::spellings::Spellings>)->Result<Option<(Dec,String)>,WebError> {
        use crate::tracker::resolver::Side;
        let cash=|id:i64,side:Side,spelling:&str| labels.and_then(|l|l.label(id,side)).map_or(crate::tracker::cash(spelling),|l|l.is_cash());
        if self.quoted.is_some() && self.quote.as_deref().is_some_and(|q|cash(self.id,Side::Quote,q)) {
            return Ok(self.quoted.clone().zip(self.quote.clone()));
        }
        let legs=self.legs(c,labels)?;
        let opposite=legs.iter().rfind(|l|l.id!=self.id && l.cash && ((matches!(self.kind,0|2) && matches!(l.kind,1|3)) || (matches!(self.kind,1|3) && matches!(l.kind,0|2))));
        Ok(if legs.len()==2 {opposite.and_then(|l|l.amount.clone().map(|d|(d,l.currency.clone())))}else{None})
    }
    /// The legs of this row's group in its own account (#710: another account's legs of one group id never price it).
    fn legs(&self,c:&Connection,labels:Option<&crate::tracker::spellings::Spellings>)->Result<Vec<Leg>,WebError>{
        use crate::tracker::resolver::Side;
        let Some(group)=self.group.as_deref().filter(|s|!s.trim().is_empty()) else{return Ok(vec![])};
        let any=crate::venue_ids::Scope::install(c)?;
        let mut s=c.prepare(&format!("SELECT id,entry_type,base_currency,base_amount,quote_amount IS NOT NULL FROM account_transactions a WHERE user_id=?1 AND exchange_id=?2 AND group_id=?3 \
                                      AND {m} IS (SELECT {m2} FROM account_transactions x WHERE x.id=?4)",m=any.member_sql("a"),m2=any.member_sql("x")))?;
        let mut q=s.query((self.owner,self.exchange,group,self.id))?;
        let mut legs=vec![];
        while let Some(r)=q.next()? {
            let (id,kind,currency,quoted):(i64,i64,String,bool)=(r.get(0)?,r.get(1)?,r.get(2)?,r.get(4)?);
            let cash=labels.and_then(|l|l.label(id,Side::Base)).map_or(crate::tracker::cash(&currency),|l|l.is_cash());
            legs.push(Leg{id,kind,cash,quoted,amount:number(Dec::from_sql(r.get_ref(3)?))?,currency});
        }
        Ok(legs)
    }
    /// `cash_leg_context`, as the walk values a grouped coin leg: an unquoted buy beside cash paid out, or an unquoted sale
    /// beside cash received, takes its value from that cash (any number of legs), unless the group both receives cash
    /// and buys a coin (then no leg is valued so). Two legs are the counterpart's.
    fn priced_by_trade(&self,c:&Connection,labels:Option<&crate::tracker::spellings::Spellings>)->Result<bool,WebError>{
        if self.quoted.is_some() || !matches!(self.kind,0..=3) {return Ok(false)}
        let legs=self.legs(c,labels)?;
        if legs.len()<2 {return Ok(false)}
        let (cash_in,cash_out)=(legs.iter().any(|l|l.cash && matches!(l.kind,0|2)),legs.iter().any(|l|l.cash && matches!(l.kind,1|3)));
        let ins=legs.iter().any(|l|!l.cash && !l.quoted && matches!(l.kind,0|2));
        Ok(!(cash_in && ins) && if matches!(self.kind,0|2) {cash_out} else {cash_in})
    }
}
struct Leg { id:i64, kind:i64, cash:bool, quoted:bool, amount:Option<Dec>, currency:String }
impl Row {
}

/// Where a row's price comes from, in USD or the venue's own unit; display conversion is the caller's.
/// `Fills` in the unit its fills were traded in; `Trade`: valued by the cash its group paid or received (the walk's
/// allocation over three or more legs), a figure this page does not compute.
pub enum Source { Cash, Exchange((Dec,String)), Trade, Stated(Dec), Fills(Dec,String), Ours(Dec), Waiting, None }
/// The price precedence: cash, then a zero amount (unpriced), the venue's counterpart, the owner's stated price, an
/// Alpaca CFEE's own price in dollars where it was timed (D-TAX-CFEE-MATCHED-FILL), else its fills' price in dollars
/// (D-TAX-CFEE-PREVIOUS-DAY; the walk values both so too), our stored daily USD price
/// for the row's UTC date. D-PRICE-WAITING: no stored price yet, and the row's UTC day is not
/// over (`today` from the app clock), for a key we have priced before → `Waiting`, not open to a stated price yet.
/// The owner's label map, which says what coin each row's base leg is (plan r10 L1). It reads the owner's whole history,
/// so a page builds it once for all its rows.
// ponytail: one owner-wide load per ledger page or row update; cache it beside the ledger cache if pages get slow.
pub fn labels(c:&Connection,owner:i64)->Result<Option<crate::tracker::spellings::Spellings>,WebError>{
    // A history the walk cannot read (a row 2.x did not write) leaves the page by spelling, as before the map.
    match crate::tracker::rows::load_all_mapped(c,owner) {Ok((_,s))=>Ok(Some(s)),Err(crate::figures::FiguresError::Sqlite(e))=>Err(e.into()),Err(_)=>Ok(None)}
}
pub fn source(c:&Connection,row:&Row,today:chrono::NaiveDate,labels:Option<&crate::tracker::spellings::Spellings>)->Result<Source,WebError>{ resolve(c,row,today,labels,true) }
/// D-KNOWN-PRICE-READ-ONLY: `source` without the owner's stated price, in the same order (a price stated on cash, a zero
/// amount or a venue-priced row stays ignored): what the app knows of the row's price by itself.
pub fn known(c:&Connection,row:&Row,today:chrono::NaiveDate,labels:Option<&crate::tracker::spellings::Spellings>)->Result<Source,WebError>{ resolve(c,row,today,labels,false) }
/// Why a typed (non-blank) price is refused, for every writer; a blank one (clearing) never is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal { VenueValued, PricePending, PriceKnown, Unresolved }
/// The venue priced the row (checked first, so a quoted zero-amount row keeps its refusal); our own price can still come
/// today (D-PRICE-WAITING); or the app already has a price for it, cash, its fills' or our daily close
/// (D-KNOWN-PRICE-READ-ONLY: only a missing price can be typed).
/// `labels`: the owner's map; none (a history the walk cannot read) leaves which coin the row is unknown, so whether the app
/// has its price is too: `Unresolved`, refused until the history reads.
pub fn typed_price_refusal(c:&Connection,row:&Row,today:chrono::NaiveDate,labels:Option<&crate::tracker::spellings::Spellings>)->Result<Option<Refusal>,WebError>{
    if row.counterpart(c,labels)?.is_some(){return Ok(Some(Refusal::VenueValued))}
    if labels.is_none(){return Ok(Some(Refusal::Unresolved))}
    Ok(match known(c,row,today,labels)? {
        Source::Waiting=>Some(Refusal::PricePending),
        Source::Cash|Source::Trade|Source::Fills(..)|Source::Ours(_)=>Some(Refusal::PriceKnown),
        Source::Exchange(_)|Source::Stated(_)|Source::None=>None,
    })
}
fn resolve(c:&Connection,row:&Row,today:chrono::NaiveDate,labels:Option<&crate::tracker::spellings::Spellings>,stated:bool)->Result<Source,WebError>{
    // Cash by the leg's label where the map has one (a PLN recorded for PLEARN is the coin), else by its spelling.
    let base=labels.and_then(|l|l.label(row.id,crate::tracker::resolver::Side::Base));
    if base.map_or(crate::tracker::cash(&row.base),|l|l.is_cash()){
        // The walk values unquoted stablecoins (not fiat) at a price typed on them before this build: shown as it counts.
        let fiat=base.map_or(crate::tracker::fiat(&row.base),|l|l.is_fiat());
        let quoted=row.quote.is_some() && row.quoted.is_some();
        if let Some(price)=row.manual.get("price").filter(|v|stated && !fiat && !quoted && !super::blank(v)){return Ok(Source::Stated(number(Dec::to_d(price))?))}
        return Ok(Source::Cash)
    }
    if row.amount.is_zero(){return Ok(Source::None)}
    if let Some(counterpart)=row.counterpart(c,labels)?{return Ok(Source::Exchange(counterpart))}
    if row.priced_by_trade(c,labels)?{return Ok(Source::Trade)}
    if let Some(stated)=row.manual.get("price").filter(|v|stated && !super::blank(v)){return Ok(Source::Stated(number(Dec::to_d(stated))?))}
    if row.kind==10 && crate::tracker::rows::charged(&row.raw).is_some() {
        if let Some(usd)=crate::tracker::rows::raw_price(&row.base,&row.raw){return Ok(Source::Fills(usd,"USD".into()))}
        // Charged as another coin than its booking day's (D-TAX-CFEE-MATCHED-FILL): that day's close is not its coin's.
        if crate::tracker::rows::charged(&row.raw).is_some_and(|at|crate::tracker::rows::charged_as_another_coin(&row.base,&crate::tracker::rows::name_id(&row.venue),row.exchange,at,row.at.date_naive())){return Ok(Source::None)}
    } else if row.kind==10 {
        let fills=crate::tracker::rows::cfee_price(c,row.owner,row.id).map_err(|e|match e{crate::figures::FiguresError::Sqlite(e)=>WebError::from(e),_=>invalid()})?;
        if let Some((price,unit))=fills{return Ok(Source::Fills(price,unit))}
    }
    // `tracker_price_key`: the key the figures stored this row's price under; none for a name still both a security and a coin.
    let day=row.at.date_naive();
    // A coin's price is stored by the coin (asset_prices); a leg no coin is known for has none of ours.
    let label=labels.and_then(|l|l.label(row.id,crate::tracker::resolver::Side::Base));
    let (table,column,key)=match label.map(|l|(l.coin(),l.keyed() && l.class()==crate::tracker::spellings::Class::Unknown)) {
        Some((Some(_),_)) if !c.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='asset_prices')",[],|r|r.get::<_,bool>(0))? =>return Ok(Source::None),
        Some((Some(coin),_))=>("asset_prices","external_id",coin.to_string()),
        Some((None,true))=>return Ok(Source::None),
        _=>{let Some(key)=crate::tracker::prices::row_price_key(c,row.owner,row.exchange,&row.venue,&row.base,row.asset,day)? else{return Ok(Source::None)};("historical_prices","asset",key)}
    };
    let stored:Option<rusqlite::types::Value>=c.query_row(&format!("SELECT price FROM {table} WHERE {column}=?1 AND currency='USD' AND date=?2 LIMIT 1"),(&key,day.to_string()),|r|r.get(0)).optional()?;
    if let Some(p)=stored.map(|v|number(Dec::from_sql((&v).into()))).transpose()?.flatten().filter(Dec::is_positive){return Ok(Source::Ours(p))}
    if day<today{return Ok(Source::None)}
    let priced:bool=c.query_row(&format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE {column}=?1 AND currency='USD' AND CAST(price AS REAL)>0)"),[&key],|r|r.get(0))?;
    Ok(if priced{Source::Waiting}else{Source::None})
}


fn amount(value:&Dec,currency:&str)->Result<String,WebError> { amount_as(value,crate::tracker::cash(currency)) }
/// `amount` with the cash decision made (plan r10 L13: a leg by its label, so PLEARN's 0.001 is no złoty's 0.00).
pub fn amount_as(value:&Dec,cash:bool)->Result<String,WebError> {
    let absolute=if value.is_negative(){value.neg()}else{value.clone()};
    let cents=absolute>=Dec::one() || cash;
    let precision=if cents{2}else{8};
    let plain=number(value.round(precision))?.to_s_f();
    let (whole,fraction)=plain.split_once('.').unwrap_or((&plain,""));
    let mut out=String::new();
    for (i,ch) in whole.char_indices() {
        if cents && i>0 && ch!='-' && (whole.len()-i)%3==0 && &whole[..i]!="-" {out.push(',');}
        out.push(ch);
    }
    let fraction=format!("{fraction:0<width$}",width=precision as usize);
    let fraction=if cents{fraction.as_str()}else{fraction.trim_end_matches('0')};
    if !fraction.is_empty(){out.push('.');out.push_str(fraction);}
    Ok(out)
}
fn figure(value:&Dec,currency:&str)->Result<String,WebError>{Ok(format!("{} <small>{}</small>",amount(value,currency)?,escape(currency)))}
fn in_display(c:&Connection,amount:&Dec,currency:&str,day:chrono::NaiveDate,d:&Denomination)->Result<Option<Dec>,WebError>{
    let currency=if crate::tracker::stable(currency){"USD"}else{currency};
    if currency==d.currency{return Ok(Some(amount.clone()))}
    let rate=|currency:&str|->Result<Option<Dec>,WebError>{
        if currency=="EUR" {return Ok(Some(Dec::one()))}
        let from=day.checked_sub_days(chrono::Days::new(7)).ok_or_else(invalid)?;
        let text:Option<rusqlite::types::Value>=c.query_row("SELECT rate FROM fx_rates WHERE currency=?1 AND date BETWEEN ?2 AND ?3 ORDER BY date DESC LIMIT 1",(currency,from.to_string(),day.to_string()),|r|r.get(0)).optional()?;
        text.map(|v|number(Dec::from_sql((&v).into()))).transpose().map(Option::flatten)
    };
    match (rate(currency)?,rate(&d.currency)?) {(Some(from),Some(to))=>Ok(Some(number(amount * &number(to.div(&from))?)?)),_=>Ok(None)}
}
fn unit(d:&Denomination)->&str {match d.currency.as_str(){"USD"=>"$","EUR"=>"€","GBP"=>"£","CHF"=>"Fr.","PLN"=>"zł",other=>other}}
/// NumberToCurrencyConverter: an amount that rounds to nothing is written without its minus.
fn nonzero(rounded:&str)->bool{rounded.chars().any(|c|c.is_ascii_digit()&&c!='0')}
pub(super) fn formatted(value:&Dec,d:&Denomination)->Result<String,WebError>{
    let negative=value.is_negative(); let abs=if negative{value.neg()}else{value.clone()};
    let a=amount(&abs,&d.currency)?;let sign=if negative&&nonzero(&a){"-"}else{""};let u=escape(unit(d));
    // `data-money` (3.0): an amount in the display currency, which pulses while a currency switch brings its new value.
    Ok(if matches!(d.currency.as_str(),"CHF"|"PLN"){format!("<span data-money>{sign}{a} <small>{u}</small></span>")}else{format!("<span data-money>{sign}<small>{u}</small>{a}</span>")})
}
/// `Denomination#format_plain`: the same figure with its unit spelled out, for a sentence or an attribute.
pub(super) fn plain(value:&Dec,d:&Denomination)->Result<String,WebError>{
    let negative=value.is_negative(); let abs=if negative{value.neg()}else{value.clone()};
    let a=amount(&abs,&d.currency)?;let sign=if negative&&nonzero(&a){"-"}else{""};let u=unit(d);
    Ok(if matches!(d.currency.as_str(),"CHF"|"PLN"){format!("{sign}{a} {u}")}else{format!("{sign}{u}{a}")})
}
/// `tracker_amount`: a quantity in the unit named beside it.
pub(super) fn amount_text(value:&Dec,currency:&str)->Result<String,WebError>{amount(value,currency)}
fn logo(c:&Connection,row:&Row)->Result<String,WebError>{
    // Recorded asset, then the owner's balances, then the ranked crypto catalogue.
    let id=match row.asset {Some(id)=>Some(id),None=>c.query_row("SELECT a.id FROM exchange_account_balances b JOIN assets a ON a.id=b.asset_id WHERE b.user_id=?1 AND a.symbol=?2 ORDER BY b.id LIMIT 1",(row.owner,&row.base),|r|r.get(0)).optional()?.or(c.query_row("SELECT id FROM assets WHERE symbol=?1 AND category IN ('Cryptocurrency','Fiat','Currency') ORDER BY category='Cryptocurrency' DESC,id LIMIT 1",[&row.base],|r|r.get(0)).optional()?)};
    let Some(id)=id else{return Ok(String::new())};
    let (image,color,symbol,category):(Option<String>,Option<String>,String,Option<String>)=c.query_row("SELECT image_url,color,symbol,category FROM assets WHERE id=?1",[id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
    asset_logo(image,color,symbol,category)
}
/// Fiat.flag: a currency's flag image (Fiat::FLAGS), by symbol in any case.
pub(crate) fn fiat_flag(symbol:&str)->Option<String>{
    [("USD","us"),("EUR","eu"),("GBP","gb"),("JPY","jp"),("CHF","ch"),("CAD","ca"),("AUD","au"),("PLN","pl"),("ARS","ar"),("BRL","br"),("TRY","tr"),("MXN","mx"),("ZAR","za"),("UAH","ua"),("CZK","cz"),("RUB","ru"),("IDR","id")].iter().find(|(s,_)|*s==symbol.to_uppercase()).map(|(_,flag)|crate::web::assets::path(&format!("flags/{flag}.svg")).to_string())
}
pub(crate) fn asset_logo(image:Option<String>,color:Option<String>,symbol:String,category:Option<String>)->Result<String,WebError>{
    let flag=if category.as_deref().is_none_or(|c|c.is_empty() || matches!(c,"Currency"|"Fiat")) {
        fiat_flag(&symbol)
    }else{None};
    Ok(match flag.or(image).filter(|s|!s.trim().is_empty()) {Some(src)=>format!("  <img class=\"asset-logo\" src=\"{}\" alt=\"\" loading=\"lazy\">\n",escape(&src)),None=>format!("  <span class=\"asset-logo\" style=\"background: {}\"></span>\n",escape(&crate::web::colors::pill_color(color.as_deref()).ok_or_else(invalid)?))})
}

/// How a row draws its venue's mark: whole (a row sent on its own, as a stream) or as a use of its table's `sprite`
/// (a table repeats one mark per row: ~2 KB each, most of the tracker page).
#[derive(Clone, Copy)]
pub enum Icon { Inline, Sprite }
pub fn icon(name_id:&str,how:Icon)->String {
    let svg=crate::web::bot::exchange_svg(name_id);
    match how { Icon::Sprite if !svg.is_empty()=>format!("<svg><use href=\"#exchange-{name_id}\"></use></svg>"), _=>svg.to_string() }
}
/// One hidden symbol per venue the table names: the mark's own paths and viewBox, without its `fill="none"`, so the
/// cell's fill reaches them.
pub fn sprite<'a>(venues:impl IntoIterator<Item=&'a str>)->String {
    let mut seen=std::collections::BTreeSet::new();
    let symbols:String=venues.into_iter().filter(|v|seen.insert(*v)).filter_map(|v| {
        let svg=crate::web::bot::exchange_svg(v);
        let open=svg.find('>')?;
        let view=svg[..open].split("viewBox=\"").nth(1)?.split('"').next()?;
        Some(format!("<symbol id=\"exchange-{v}\" viewBox=\"{view}\">{}</symbol>",&svg[open+1..svg.rfind("</svg>")?]))
    }).collect();
    if symbols.is_empty(){String::new()}else{format!("<svg class=\"tracker-icons\" aria-hidden=\"true\">{symbols}</svg>")}
}

pub fn render(c:&Connection,ctx:&Ctx,row:&Row,d:&Denomination,labels:Option<&crate::tracker::spellings::Spellings>,how:Icon)->Result<String,WebError>{
    let user=ctx.user().ok_or_else(invalid)?;
    let absolute=if row.amount.is_negative(){row.amount.neg()}else{row.amount.clone()};
    let counterpart=row.counterpart(c,labels)?;
    let today=ctx.app.now().date_naive();
    let resolved=source(c,row,today,labels)?;
    // D-KNOWN-PRICE-READ-ONLY: what a stated price stands over; where the app has (or awaits) one, the stated figure can
    // only be cleared.
    let clear_only=matches!(resolved,Source::Stated(_)) && matches!(known(c,row,today,labels)?,Source::Cash|Source::Fills(..)|Source::Ours(_)|Source::Waiting);
    // Fills in another unit than dollars: in the display currency where a rate converts them, else in their own unit.
    let mut own_unit=None;
    let (price,source,exchange_price)=match resolved {
        Source::Cash=>(in_display(c,&Dec::one(),&row.base,row.at.date_naive(),d)?,"cash",None),
        Source::Exchange((amount,currency))=>(None,"exchange",Some(figure(&number(amount.div(&absolute))?,&currency)?)),
        Source::Stated(usd)=>(Some(number(&usd * &d.rate)?),"stated",None),
        Source::Fills(usd,unit) if unit=="USD"=>(Some(number(&usd * &d.rate)?),"fills",None),
        Source::Fills(price,unit)=>{let shown=in_display(c,&price,&unit,row.at.date_naive(),d)?;if shown.is_none(){own_unit=Some(figure(&price,&unit)?);}(shown,"fills",None)},
        Source::Trade=>(None,"trade",None),
        Source::Ours(usd)=>(Some(number(&usd * &d.rate)?),"ours",None),
        Source::Waiting=>(None,"waiting",None),
        Source::None=>(None,"none",None),
    };
    // A venue-priced zero amount has no unit price to show, nor one to type.
    let source=if source=="none" && row.amount.is_zero() && counterpart.is_some() {"trade"} else {source};
    let value=if source=="exchange"{match &counterpart{Some((n,currency))=>in_display(c,n,currency,row.at.date_naive(),d)?,None=>None}}else{price.as_ref().map(|p|number(p * &row.amount)).transpose()?};
    let value=value.map(|v|number(v.round(2))).transpose()?;
    let kind=TYPES.get(usize::try_from(row.kind).map_err(|_|invalid())?).ok_or_else(invalid)?;
    let linked=row.linked();
    let label=if linked{"transfer_badge".into()}else{format!("types.{kind}")};
    let tone=if linked{"quiet"}else{match row.kind{0|2=>"up",1|3|12=>"down",4|6|7|8|9|11|14=>"info",5=>"warn",_=>"quiet"}};
    let path=|suffix:&str|escape(&ctx.path(&format!("/tracker/transactions/{}{suffix}",row.id)));
    let mut action=String::new();
    if matches!(row.kind,4|5){
        action=format!("      <form class=\"tracker-row__action\" method=\"post\" action=\"{}\"><input type=\"hidden\" name=\"_method\" value=\"patch\" /><button type=\"submit\">{}</button><input type=\"hidden\" name=\"authenticity_token\" value=\"{}\" />{}</form>\n",path("/toggle_transfer"),ctx.t(if linked{"tracker.transfer_unlink"}else{"tracker.transfer_link"}),escape(&ctx.csrf_token()),unit_field(d));
    }
    let unit_small=format!("<small>{}</small>",escape(unit(d)));
    let suffix=matches!(d.currency.as_str(),"CHF"|"PLN");
    // A price the app knows, with its source as the tooltip: a typed one as the input showed it (every digit); one the app
    // has (its fills, our daily close, converted to the display currency) as the table shows money: grouped, to the cent from
    // one unit, to 8 places below one (a conversion carries every digit of the rate, which no venue priced).
    let shown=|title:&str|->Result<String,WebError>{
        let value=price.as_ref().ok_or_else(invalid)?;
        // A price too small for 8 places keeps every digit: never a 0 for a price that is not.
        let rounded=if matches!(source,"ours"|"fills"){Some(amount_as(value,false)?)}else{None};
        let value=match rounded { Some(r) if value.is_zero() || r.chars().any(|c| ('1'..='9').contains(&c)) => r, _ => value.to_s_f() };
        Ok(format!("      <span class=\"tracker-row__price__known\" title=\"{title}\">{}{value}{}</span>\n",if suffix{""}else{&unit_small},if suffix{format!(" {unit_small}")}else{String::new()}))
    };
    let price_cell=if let Some(exchange)=exchange_price{format!("      {exchange}\n")}else if source=="cash"{format!("      {}\n",price.as_ref().map(|p|formatted(p,d)).transpose()?.unwrap_or(NO_VALUE.into()))}
    else if let Some(own)=&own_unit{format!("      <span class=\"tracker-row__price__known\" title=\"{}\">{own}</span>\n",ctx.t("tracker.price_source.fills"))}
    else if matches!(source,"ours"|"fills"){shown(&ctx.t(&format!("tracker.price_source.{source}")))?}
    else if source=="trade"{format!("      <span class=\"tracker-row__price__known\" title=\"{}\">{NO_VALUE}</span>\n",ctx.t("tracker.price_source.trade"))}
    else if clear_only{
        format!("{}      <form class=\"tracker-row__price__clear\" action=\"{}\" accept-charset=\"UTF-8\" method=\"post\"><input type=\"hidden\" name=\"_method\" value=\"patch\" /><input type=\"hidden\" name=\"authenticity_token\" value=\"{}\" />{}<input type=\"hidden\" name=\"price\" value=\"\" /><button type=\"submit\" class=\"rbutton rbutton--small\">{}</button></form>\n",
            shown(&ctx.t("tracker.price_source.stated_known"))?,path("/price"),escape(&ctx.csrf_token()),unit_field(d),ctx.t("tracker.price_clear"))
    }else{
        let title=ctx.t(&format!("tracker.price_source.{source}"));
        let value=if source=="stated"{format!(" value=\"{}\"",price.as_ref().map(Dec::to_s_f).ok_or_else(invalid)?)}else{String::new()};
        let placeholder=match source{"waiting"=>ctx.t("tracker.price_waiting"),_=>"—".into()};
        let disabled=if source=="waiting"{" disabled"}else{""};
        let info=if matches!(source,"none"|"waiting"){format!("          <span class=\"tracker-row__info\" role=\"button\" tabindex=\"0\" aria-label=\"{title}\"\n                data-controller=\"tooltip\" data-tooltip-fixed-value=\"true\"\n                data-action=\"click->tooltip#toggle keydown.enter->tooltip#toggle keydown.space->tooltip#toggle:prevent focus->tooltip#showTooltip blur->tooltip#hideTooltip mouseenter->tooltip#showTooltip mouseleave->tooltip#hideTooltip\">\n            {}\n            <div class=\"tooltip tooltip--hint\">{title}</div>\n          </span>\n",include_str!("../../../templates/svg/_24x24_info.html"))}else{String::new()};
        format!("      <form data-controller=\"form--submit\" action=\"{}\" accept-charset=\"UTF-8\" method=\"post\"><input type=\"hidden\" name=\"_method\" value=\"patch\" /><input type=\"hidden\" name=\"authenticity_token\" value=\"{}\" />{}\n        {}\n        <input type=\"number\" name=\"price\" id=\"price\"{value} step=\"any\" min=\"0\"{disabled} placeholder=\"{placeholder}\" title=\"{title}\" class=\"tracker-row__price__input\" data-action=\"change-&gt;form--submit#submit\" />\n        {}\n{info}</form>",path("/price"),escape(&ctx.csrf_token()),unit_field(d),if suffix{""}else{&unit_small},if suffix{&unit_small}else{""})
    };
    let amount_cell=if user.hide_balances{String::new()}else{format!("<td>{}</td>",amount_as(&row.amount,labels.and_then(|l|l.label(row.id,crate::tracker::resolver::Side::Base)).map_or(crate::tracker::cash(&row.base),|l|l.is_cash()))?)};
    let money=if user.hide_balances{String::new()}else{format!("    <td class=\"tracker-row__value\">{}</td>\n    <td class=\"tracker-row__fee\">{}</td>\n",value.as_ref().map(|v|amount(v,&d.currency)).transpose()?.unwrap_or(NO_VALUE.into()),row.fee.as_ref().map(|f|figure(f,row.fee_currency.as_deref().unwrap_or(""))).transpose()?.unwrap_or(NO_VALUE.into()))};
    let bot=row.bot.map(|id|format!("<a href=\"{}\">#{id}</a>",escape(&ctx.path(&format!("/bots/{id}"))))).unwrap_or(NO_VALUE.into());
    let venue=venue(&row.venue);
    Ok(format!("<tr id=\"account_transaction_{}\" class=\"tracker-row\" data-order-filter-target=\"row\" data-order-type=\"all {kind}{}\">\n  <td class=\"text-left tracker-row__when table__when\">\n    {} <small>{}</small>\n  </td>\n  <td class=\"tracker-exchange-icon\">{}</td>\n  <td class=\"text-left\">\n      <span class=\"pill pill--{tone}\">{}</span>\n{action}  </td>\n  <td class=\"text-left\"><span class=\"tracker-row__asset\">{}{}</span></td>\n  {amount_cell}\n  <td class=\"tracker-row__price tracker-row__price--{source}\">\n{price_cell}  </td>\n{money}  <td>\n      {bot}\n  </td>\n</tr>\n",row.id,if linked{" transfer"}else{""},format::table_date(row.at,&user.time_zone),format::table_clock(row.at,&user.time_zone,ctx.locale),icon(&venue,how),i18n::t(ctx.locale,&format!("tracker.{label}"),&[]),logo(c,row)?,escape(&row.base)))
}

pub(super) fn venue(class: &str) -> String {
    // ActiveSupport underscore, including acronym boundaries (BinanceUs -> binance_us).
    let word = class.rsplit("::").next().unwrap_or(class);
    let letters: Vec<char> = word.chars().collect();
    let mut out = String::new();
    for (i,ch) in letters.iter().enumerate() {
        if ch.is_uppercase() && i > 0 && (letters[i-1].is_lowercase() || letters[i-1].is_ascii_digit() || letters.get(i+1).is_some_and(|c| c.is_lowercase())) { out.push('_'); }
        out.extend(ch.to_lowercase());
    }
    out.replace('-',"_")
}

/// The history-gap line (Rust only): the venue's button to the import steps, then what was found
/// (D-GAP-STATES-EVIDENCE) across the header's other columns (`gap::gap_summary`; no money).
pub fn gap_row(ctx:&Ctx,gap:&crate::tracker::gaps::StoredGap,hidden:bool,how:Icon)->String {
    let (id,query)=gap_anchor(gap);
    format!("<tr id=\"history_gap_{id}\" class=\"tracker-row\" data-order-filter-target=\"row\" data-order-type=\"all\">\n  <td class=\"text-left tracker-row__when table__when\">\n    <a class=\"rbutton rbutton--small\" data-turbo-frame=\"modal\" href=\"{}\">{}</a>\n  </td>\n  <td class=\"tracker-exchange-icon\">{}</td>\n  <td class=\"text-left\" colspan=\"{}\">{}</td>\n</tr>\n",
        escape(&ctx.path(&format!("/tracker/history_gap?{query}"))),ctx.t("tracker.history_gap.button"),icon(&crate::tracker::rows::name_id(&gap.kind),how),if hidden{4}else{7},super::gap::gap_summary(ctx,gap))
}

/// #710 slice 5: a line's row id suffix and the modal's scope. A number 1's keep its exchange's (the markup as it always
/// was); an account 2+'s name the account, so "All" with two accounts of one exchange has two distinct lines.
pub fn gap_anchor(gap:&crate::tracker::gaps::StoredGap)->(String,String) {
    if gap.account.number==1 {(gap.exchange_id.to_string(),format!("exchange_id={}",gap.exchange_id))} else {(format!("a{}",gap.account.id),format!("account_id={}",gap.account.id))}
}

/// The unit a row form's figures are shown in (3.0, D-ROW-FORM-UNIT): a write answers in it, or refreshes the page when the
/// rows would now be drawn in another (`transaction::redrawn`), and a typed price is read in it.
pub fn unit_field(d:&Denomination)->String{format!("<input type=\"hidden\" name=\"currency\" value=\"{}\" />",escape(&d.currency))}

#[cfg(test)]
mod rounding_tests {
    use super::*;
    /// As 2.x's Denomination#format writes them (probed with the unchanged app): an amount that rounds to nothing
    /// carries no minus.
    #[test]
    fn an_amount_rounding_to_nothing_has_no_minus() {
        let usd = Denomination { currency: "USD".into(), rate: Dec::one() };
        for (value, written) in [("-0.37", "-<small>$</small>0.37"), ("-0.374", "-<small>$</small>0.37"), ("-12.5", "-<small>$</small>12.50"), ("-0.004", "<small>$</small>0.00")] {
            assert_eq!(formatted(&Dec::parse(value).unwrap(), &usd).unwrap(), format!("<span data-money>{written}</span>"), "{value}");
        }
        assert_eq!(plain(&Dec::parse("-0.004").unwrap(), &usd).unwrap(), "$0.00");
    }

    /// The table draws each venue's mark once: its symbol holds the mark's own paths and viewBox, and a row's cell uses it.
    #[test]
    fn a_venue_mark_is_one_symbol_the_rows_use() {
        for venue in ["alpaca", "binance", "kraken", "kucoin", "mexc", "ibkr"] {
            let inline = crate::web::bot::exchange_svg(venue);
            let (root, inner) = (&inline[..inline.find('>').unwrap() + 1], &inline[inline.find('>').unwrap() + 1..inline.rfind("</svg>").unwrap()]);
            assert!(root.contains("viewBox=\"0 0 24 24\""), "{venue}");
            assert_eq!(icon(venue, Icon::Inline), inline);
            assert_eq!(icon(venue, Icon::Sprite), format!("<svg><use href=\"#exchange-{venue}\"></use></svg>"));
            assert_eq!(sprite(["kraken", venue, venue]).matches(&format!("<symbol id=\"exchange-{venue}\" viewBox=\"0 0 24 24\">{inner}</symbol>")).count(), 1, "{venue}");
        }
        assert_eq!(sprite(["kraken", "kraken", "alpaca"]).matches("<symbol ").count(), 2);
        assert_eq!((icon("", Icon::Sprite), sprite([""; 0])), (String::new(), String::new()));
        assert!(!sprite(["kraken"]).contains("fill=\"none\""), "a cell's fill reaches the paths");
    }
}
