//! Complete cold-ledger pages; any unfinished record/history/warm region is refused.
use super::{Ctx,WebError};
use crate::{figures::{dec::Dec,totals::Denomination},tracker::figures::page::Cold,web::{i18n::{self,Arg},format::{float_round,float_to_s},colors}};
use rusqlite::Connection;
pub fn supported(c:&Connection,owner:i64)->Result<bool,WebError>{
    // #710 slice 5: no balances of an account without a key.
    Ok(c.query_row(&format!("SELECT EXISTS(SELECT 1 FROM api_keys WHERE user_id=?1)
    AND NOT EXISTS(SELECT 1 FROM api_keys k LEFT JOIN exchanges e ON e.id=k.exchange_id WHERE k.user_id=?1 AND (e.type IS NULL OR e.type!='Exchanges::Alpaca' OR COALESCE(k.status,-1)!=1 OR COALESCE(k.key_type,-1) NOT IN(0,2) OR COALESCE(k.last_sync_error,'')!=''))
    AND {}
    AND NOT EXISTS(SELECT 1 FROM account_transactions WHERE user_id=?1)
    AND NOT EXISTS(SELECT 1 FROM portfolio_snapshots WHERE user_id=?1)
    AND NOT EXISTS(SELECT 1 FROM exchange_account_snapshots WHERE user_id=?1)
    AND NOT EXISTS(SELECT 1 FROM app_configs WHERE key=?2)
    AND EXISTS(SELECT 1 FROM exchange_account_balances WHERE user_id=?1)
    AND NOT EXISTS(SELECT 1 FROM exchange_account_balances WHERE user_id=?1 AND account_id NOT IN(SELECT {} FROM api_keys k WHERE k.user_id=?1))",
    one_account(c)?,key_account(c)?),rusqlite::params![owner,crate::tracker::cache::key(owner)],|r|r.get(0))?)
}
/// SQL: key row `k`'s account (an install without the account tables: its exchange, one account each).
fn key_account(c:&Connection)->rusqlite::Result<String>{
    Ok(if crate::identity::numbered(c)? {format!("COALESCE({}, -k.exchange_id)",crate::identity::key_account_sql("k"))} else {"-k.exchange_id".into()})
}
/// SQL: user ?1's keys are on one account (#710 7a §3: the first-sync and cold pages stand for one, not one exchange).
pub(super) fn one_account(c:&Connection)->rusqlite::Result<String>{
    Ok(format!("(SELECT COUNT(DISTINCT {}) FROM api_keys k WHERE k.user_id=?1)=1",key_account(c)?))
}
pub struct Presentation {pub value:String,pub card:String,pub sync:String,pub classes:Vec<&'static str>}
pub struct Arc {pub color:String,pub dash:String,pub offset:String,pub label:String}
fn invalid()->WebError{super::row::invalid()}
fn dec(raw:&str)->Result<Dec,WebError>{Dec::parse(raw).map_err(|_|invalid())}
fn money(d:&Dec,denomination:&Denomination)->Result<String,WebError>{super::row::formatted(&(d*&denomination.rate).map_err(|_|invalid())?,denomination)}
/// `holdings_ring_arcs` over (value, colour, label) slices in the order the rows are listed.
pub fn ring_of(slices:&[(Dec,Option<String>,String)],other:&str)->Result<Vec<Arc>,WebError>{
    let total=slices.iter().try_fold(Dec::zero(),|sum,h|&sum+&h.0).map_err(|_|invalid())?;
    if !total.is_positive(){return Ok(vec![])}
    let mut large=vec![];let mut small=vec![];
    for h in slices.iter().filter(|h|h.0.is_positive()){
        let slice=h.clone();
        if h.0.div(&total).map_err(|_|invalid())?<dec("0.02")?{small.push(slice)}else{large.push(slice)}
    }
    if small.len()==1{large.extend(small);}else if !small.is_empty(){large.push((small.iter().try_fold(Dec::zero(),|sum,h|&sum+&h.0).map_err(|_|invalid())?,Some(colors::NEUTRAL.into()),other.into()));}
    let circumference=2.0*std::f64::consts::PI*100.0;let mut walked=0.0;let mut arcs=vec![];
    let spans=large.iter().map(|(value,_,_)|Ok((value.div(&total).map_err(|_|invalid())?.to_s_f().parse::<f64>().map_err(|_|invalid())?*circumference).max(11.5))).collect::<Result<Vec<_>,WebError>>()?;
    let scale=circumference/spans.iter().sum::<f64>();
    for ((_,color,label),span) in large.into_iter().zip(spans) {
        let span=span*scale;let length=(span-11.5).max(0.0);
        let color=colors::ensure_contrast(color.as_deref().filter(|s|!s.trim().is_empty()).unwrap_or(colors::NEUTRAL)).ok_or_else(invalid)?;
        arcs.push(Arc{color,dash:format!("{} {}",float_to_s(float_round(length,2)),float_to_s(float_round(circumference-length,2))),offset:float_to_s(-float_round(walked+5.75,2)),label:i18n::escape(&label)});walked+=span;
    }Ok(arcs)
}
fn card(ctx:&Ctx,data:&Cold,d:&Denomination)->Result<(String,Vec<&'static str>),WebError>{
    let rows=data.holdings.iter().map(super::populated::CardRow::cold).collect::<Vec<_>>();
    let empty=if rows.is_empty(){Some(ctx.t(if data.only_cash{"tracker.portfolio.only_cash"}else{"tracker.portfolio.no_balances"}))}else{None};
    super::populated::card(ctx,rows,None,empty,vec![],d)
}
/// `tracker_synced_ago` in the bar's label, amber when the prices are older than the balances.
pub fn synced_label(ctx:&Ctx,synced:Option<chrono::DateTime<chrono::Utc>>,stale:bool)->String{
    let Some(at)=synced else{return String::new()};
    let seconds=ctx.app.now().signed_duration_since(at).num_seconds().unsigned_abs();
    let calendar=if seconds>=2_419_200 {
        let now=ctx.app.now();let (years,months,weeks,days)=crate::web::format::calendar_distance(at.min(now),at.max(now));
        [("years",years),("months",months),("weeks",weeks),("days",days)].into_iter().find(|(_,n)|*n>0).map(|(unit,n)|(unit,n as u64))
    }else{None};
    let (unit,n)=if let Some(part)=calendar{part}else if seconds>=604800{("weeks",seconds/604800)}else if seconds>=86400{("days",seconds/86400)}else if seconds>=3600{("hours",seconds/3600)}else if seconds>=60{("minutes",seconds/60)}else{("seconds",seconds)};
    let word=i18n::text(ctx.locale,&format!("datetime.dotiw.{unit}"),&[("count",Arg::Count(n as i64))]);
    let ago=if n==0{i18n::text(ctx.locale,"datetime.dotiw.less_than_x",&[("distance",Arg::Text(&i18n::text(ctx.locale,"datetime.dotiw.seconds",&[("count",Arg::Count(1))])))])}else{word};
    let text=i18n::t(ctx.locale,"tracker.synced_ago",&[("ago",Arg::Text(&ago))]);
    format!("        <span class=\"label tracker-sync {}\">\n          <i class=\"tracker-sync__dot\"></i>{text}\n        </span>\n",if stale{"tracker-sync--stale"}else{""})
}
/// Beside the sync label while the page re-shows its last figures (the ledger is updating): the amber stale label.
pub fn updating_label(ctx:&Ctx)->String{
    format!("        <span class=\"label tracker-sync tracker-sync--stale\">\n          <i class=\"tracker-sync__dot\"></i>{}\n        </span>\n",ctx.t("tracker.updating"))
}
pub fn prepare(c:&Connection,ctx:&Ctx,owner:i64,fx:&super::fx::Prepared)->Result<Presentation,WebError>{
    let scope=super::scope::read(c,ctx,owner)?.map_err(|_|invalid())?;
    let settings:Option<String>=c.query_row("SELECT tracker_settings FROM users WHERE id=?1",[owner],|r|r.get(0))?;
    let data=crate::figures::budget::within(||crate::tracker::figures::page::cold(c,owner,&scope,crate::web::bots::show_cash(settings.as_deref()))).map_err(|e|match e{crate::figures::FiguresError::Sqlite(e)=>WebError::from(e),_=>invalid()})?;
    let d=fx.denomination(c,owner,ctx.app.now().timestamp())?;
    let reason=data.reason.or(if d.is_none(){Some("Currency conversion unavailable")}else{None});
    let (value,(card,classes))=if let Some(reason)=reason{
        let value=format!("<span class=\"no-value\" title=\"{reason}\">—</span>");
        // Unpriced holdings are listed, each with no number (PLAN-venue-prices S1); any other reason withholds the card.
        let card=match &d {
            Some(d) if reason==crate::tracker::figures::page::UNPRICED=>card(ctx,&data,d)?,
            _=>(format!("<div class=\"widget tracker-holdings\"><p class=\"tracker-holdings__empty\">{reason}</p></div>"),vec![]),
        };(value,card)
    }else{let d=d.ok_or_else(invalid)?;(money(data.value.as_ref().ok_or_else(invalid)?,&d)?,card(ctx,&data,&d)?)};
    let sync=synced_label(ctx,data.synced,data.stale);
    let card=format!("{}{card}",super::prices_notice::banner(c,ctx,owner,&scope,&[])?);
    Ok(Presentation{value,card,sync,classes})
}
